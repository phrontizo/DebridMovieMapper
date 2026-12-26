# `ui`

The web UI, served under `/ui` on the WebDAV listener.
`main.rs` sends every path that `is_ui_path` accepts (`/ui`, or anything under `/ui/`) to one `UiService`; the WebDAV tree at `/` is unchanged.
`mod.rs` holds `UiService`, `http.rs` the browser guards and the response, form and cookie helpers, `html.rs` the frame every page shares, and `pages/` the pages.
`static/app.css`, `static/app.js` and `static/tmdb.svg` (TMDB's logo, for the About page) are compiled in with `include_str!`.
Each request reads the configuration once, as it comes in (`ConfigHandle::get` on `AppState::config`), and the `Host` check, the setup pages and every signed-in page use that one reading, which a signed-in page finds in `Ctx::config`.
The values a page shows, such as the removal delay behind a leaving date, therefore come from one reading even when a save lands while the page is drawn, and a change shows on the next page served.
The one exception is a title page's answer of what could be fetched, which is kept for up to ten minutes (`KEEP_ANSWER`) under the quality prefs it was worked out with.
The check behind that answer ranks the releases (`AcquisitionEngine::rank_candidates_under`) and labels the best one under the reading of the request that ran it (`a_check_ranks_and_labels_under_the_configuration_the_request_came_in_with`).

## How a request is handled

`UiService::handle` takes each request through these steps, in order.

1. A `Host` header that fails `http::host_is_allowed` answers 421, on every route.
   The allowlist is IP literals, `localhost` and `*.localhost`, single-label names, names under `.local`, `.lan`, `.internal` and `.home.arpa`, and the names in `UI_ALLOWED_HOSTS` (`config.watchlist.ui_allowed_hosts`).
   A page on an attacker's domain whose name is rebound to this server sends a matching `Origin`, so only its `Host` gives it away.
   A request with no `Host` header is not from a browser and is let through.
2. A POST that `http::is_cross_origin` flags answers 403 before any route runs, sign-in and sign-out included.
   It is flagged when `Sec-Fetch-Site` is `cross-site`, or when an `Origin` is present and its host and port differ from `Host` (the scheme's default port is evened out).
   A POST with neither header is let through.
3. `GET /ui/static/app.css`, `GET /ui/static/app.js` and `GET /ui/static/tmdb.svg` need no session.
   Every page links the stylesheet and the script with a fingerprint of the content this build serves as `v`, such as `/ui/static/app.css?v=0123456789abcdef`, so a new build's page asks for an address no browser has kept.
   The fingerprint is the standard library's default hash of the file as 16 hex digits (`http::fingerprint`), worked out once for each file.
   The two routes answer for the path whatever the query says, with the current content.
   A request whose `v` is the current fingerprint carries `Cache-Control: public, max-age=31536000, immutable`.
   One with another `v`, or none, carries `Cache-Control: no-cache`, so the browser checks an address from an older page, or one typed by hand, again each time, and it never pins an old file.
   `tmdb.svg` carries `Cache-Control: public, max-age=3600`.
4. Every path under `/ui/api/jellyfin/webhook/` goes to the Jellyfin webhook (below), for any method, which needs no session and never leads to setup.
5. The setup pages, `/ui/setup` and anything under `/ui/setup/` (`pages::setup::is_setup_path`), need no session while first-start setup is not finished, and redirect to `/ui/watchlist` (`pages::HOME`) once it is.
   Until it is finished, every other path, sign-in and sign-out included, redirects to `/ui/setup` for any method.
   Whether it is finished is read with `Store::try_setup_finished_at`, and when that read fails every path from here on, the webhook included, answers 500 with a plain page, "The library could not be read. Try again.", and leads nowhere.
6. `GET /ui/signin`, `POST /ui/signin` and `POST /ui/signout` need no session.
7. Every other route needs a session.
   Without one, a GET is redirected to `/ui/signin?next=<path and query>`, and any other method answers 401.
8. `GET /ui` and `GET /ui/` redirect to the signed-in user's own watchlist, `/ui/watchlist` (`pages::HOME`), `GET /ui/library` and `GET /ui/posters/...` go to the library page and the poster route (below), `/ui/users` and every path under it go to the users page, `/ui/finished` goes to the finished titles page, `/ui/settings` and every path under it go to the Settings page, and `GET /ui/about` goes to the About page.
   `GET /ui/watchlist` goes to the watchlist page, and `POST /ui/list/add`, `/ui/list/remove` and `/ui/list/keep` go to the list routes (below).
   `GET /ui/title/{m|s}/{id}` and `GET /ui/title/{m|s}/{id}/availability` go to a title's page (below), and `GET` and `POST /ui/title/{m|s}/{id}/change` and `GET /ui/title/s/{id}/started` to the change of a title on one's own list (below).
   `/ui/copy/{id}`, `/ui/copy/{id}/change`, `/ui/copy/{id}/undo`, `/ui/copy/{id}/bad`, `/ui/copy/{id}/keep` and `/ui/copy/{id}/unkeep` go to a copy's page (below).
   `GET /ui/collection/{id}` and `POST /ui/collection/{id}/add` go to a collection's page (below).
   Any other path answers 404, with the navigation for the signed-in user and the words "There is no page at this address. Go to your watchlist.", whose second sentence links to the watchlist (`pages::home_link`).
   The same page drawn with no signed-in user, as the webhook's address read with a GET and an unknown setup form are, ends "Go to the start page." instead, linking to `/ui`, which sends a person to sign-in or to setup, or, if they are signed in, to their watchlist (`pages::not_found`).
   The refusals of the users page, the Settings page and the finished titles page to someone who is not an admin, and the Settings page's answer when its record cannot be read, end with the same link.

Both guards log the values they compared at warn level, never a cookie or a form field.
A path that contains `webhook`, in any case, may carry the webhook's secret, even one an admin mistyped or re-cased that does not reach the webhook.
Both log such a path as `(a webhook path, not logged)` (`logged_path`), and log every other path as it is.
A path that names the webhook without being a UI path (`//ui/...`, or a re-cased `/UI/...`) never reaches WebDAV, which logs each request's path: `route` in `main.rs` answers it 404 (`main.md`).

## Headers on every response

Every response carries these five headers, redirects and error pages included:

- `Content-Security-Policy: default-src 'none'; style-src 'self'; script-src 'self'; connect-src 'self'; img-src 'self'; form-action 'self'; frame-ancestors 'none'`
- `X-Frame-Options: DENY`
- `X-Content-Type-Options: nosniff`
- `Referrer-Policy: same-origin`
- `Cache-Control: no-store`, except on the static files, which keep their own.

The page builders (`http::page`, `http::redirect`, `http::asset`) set them, and `handle` sets them again on whatever the route returned, so no route can leave them out.
The policy allows no inline style or script, so every style rule is in `app.css` and every behaviour in `app.js`.
`connect-src 'self'` lets `app.js` fetch what is available for a title from the service, and from nowhere else.
The refusal to be framed covers a gap in the cross-origin check: a page that frames the UI and tricks the user into a click there sends a POST that really is same-origin.

## Sessions

A session is the `dmm_session` cookie, set as `HttpOnly; SameSite=Strict; Path=/ui; Max-Age=2592000`.
`; Secure` is added when the request carries `X-Forwarded-Proto: https` (the first value of a list), as a TLS proxy in front sends.
Its value is the 64-hex-character token that keys a `sessions` row, and the token appears nowhere else: not in a log line, a redirect or a page.
A cookie value that is not 64 hex characters is not looked up.
A row that has expired, whose user no longer exists, or whose `credentials_version` is not the user's, counts as no session, and the row is removed.
Sign-in stores the version of the user record it checked the password against, and a password set or cleared, or a Jellyfin link removed or moved to another account, raises the user's version (`users.md`), so a session opened before such a change, or stored after it by a sign-in that checked the old password, is no session.
A first Jellyfin link and a refresh of the Jellyfin user name raise nothing.
A row stored by an earlier build has no version and reads as 0, which is every user's version until their credentials first change.
The session's user is read with `Store::try_get_user`; when that read fails, the request answers 500 with the same plain page and the row is kept, so a fault in reading the users signs nobody out.
`POST /ui/signout` removes the row the cookie names, clears the cookie with `Max-Age=0`, and redirects to `/ui/signin`; it does the same with no session.

## Sign-in

`GET /ui/signin` shows the form, or redirects a signed-in user to `next` or their own watchlist, `/ui/watchlist`.
A `next` in the query that `http::safe_back` accepts is carried in a hidden field, and any other is dropped.
`POST /ui/signin` reads the form and calls `auth::sign_in` (see `auth.md`).
Success sets the cookie and redirects to `next` when `safe_back` accepts it, and to the user's own watchlist, `/ui/watchlist`, otherwise.
`safe_back` accepts a path that starts with `/ui/` and holds no `//`, no backslash, no colon and nothing but visible ASCII.
A browser reads `//host` and `/\host` as another site, so those are what the rule keeps out.
It also refuses a path with a dot segment before its query, `.` or `..` written plainly or with `%2e` for a dot in either case, since a browser follows it and `/ui/../x` would lead out of the UI to any path on this host.

A failed attempt shows the form again with the name typed, never the password, and one of these lines:

| Outcome | Status | Message |
|---|---|---|
| Unknown name, wrong password, or a sign-in Jellyfin refused | 401 | "Wrong name or password." |
| Five failures for the user, under either of their names, inside 15 minutes | 429, with `Retry-After` | "Too many attempts. Try again in a minute." |
| Only Jellyfin can check the password, and it cannot be reached | 503 | "Jellyfin could not be reached, so your password could not be checked." |
| The store could not save the session | 500 | "Signing in did not finish. Try again." |

An unknown name and a wrong password give the same page and status.
During a Jellyfin outage, the 503 does tell a linked name apart from an unknown one.
Timing does too, at any time: a linked name whose password is not the local one costs a round trip to Jellyfin, and an unknown name does not.
The hint "A user linked to Jellyfin can use their Jellyfin password." is shown only when Jellyfin is configured.
With no users, the form is shown and nobody can sign in.

## First-start setup

`pages/setup.rs` serves setup, whose rules and commit are in `setup.rs` (see `setup.md`).
Anyone who can reach the page can run setup until it is confirmed, as the design accepts (rule 26 of the settings design); the `Host` check and the same-origin check on POST run first, as on every `/ui` path.
Until the confirmation the pages write the draft, under `setup::SETUP_DRAFT`, the settings record from the connections and settings screens (below), and the title records of watched shows (below), and nothing else.
They never call `users::add_user` or the Jellyfin sync, and they create no session.
A UI service started again over the same store shows the step the draft is on.

`GET /ui/setup` shows the screen the draft is on.
`GET /ui/setup/connections` shows the connections screen once the draft is past the admin step, and `GET /ui/setup/settings` the settings screen once the draft has reached the confirmation; before then, and for any other setup path, a GET redirects to `/ui/setup`.
The screens are, in order (rule 24), the admin, the connections, the other users, the titles already in the library, the finished titles, the settings, and the confirmation.
The connections, finished titles and settings screens are no `SetupStep` (`setup.md`): until `connections_done` is set every step after the admin's shows the connections screen, and at `Confirm` the finished titles screen comes first while it is due, then the settings screen until `settings_done` is set.
Setup has no Trakt step, also on a database that still holds the lists a Trakt setup stored, and `/ui/setup/trakt` answers a POST with 404 (`the_setup_pages_name_no_trakt_step`).
The finished titles screen is shown only when it has a title to offer, and the list of steps at the top of every setup page names it either way.
That list is plain numbered text in a row, with the current step in the strong weight and each finished one ticked; no step is a link, and none has the shape of a filter.
On each screen the one filled button is the one that takes setup forward, such as "Next: users" or "Finish setup", and "Back", "Add user" and the library step's "Put everything with no list on mine" are plain.
On every screen that has "Back", it comes after the step's own button in the markup, on a line of its own (`div.actions`), so that the keyboard meets the step's button first; the users step's "Back" stood before its "Next" until finding 44 of the follow-up.
Every table of setup, the users step's as well as the library step's, sits in a box of its own (`.scroll`), so it could never make the page scroll sideways.
Under 48 rem the users step's table and the library step's table are a box for each user or title (`stack`, under "Page frame" below), so nothing on them hides past the edge of the screen.
Each cell of a user's box names its column ("Role", "Own password", "Jellyfin account").
Every setup request reads what setup plans from first (`setup::gather`: `Store::setup_snapshot` and the torrent records, see `setup.md`): the shows in the library, whose title records a watch reading fetches, come from it, and the library step, the finished titles screen and the confirmation plan from it again.
When that read fails, every setup page answers 503 with "The library could not be read, and nothing has been changed." and a link to try again, and no POST writes anything.
That covers the library and confirm steps, which plan from the read, and the admin and users steps too, which use nothing from it now: every setup request loads it the same way (`Setup::load`), and a step that needs none of it still answers 503 when it fails.
Each POST but the confirmation redirects to `/ui/setup` when it is done, and a POST for a step the draft has not reached redirects there without changing anything.
No step after the admin's is reached until the connections screen is accepted (`Setup::reached`).

| Route | What it does |
|---|---|
| `POST /ui/setup/admin` | The first user: an admin with a name, a password of at least `MIN_PASSWORD_CHARS` characters and an optional Jellyfin link. Sent again, it replaces the first user and keeps its id. Goes on to the connections screen, or to the users step once the connections are accepted. |
| `POST /ui/setup/connections` | Saves the provider and release search, the TMDB key and Jellyfin, and goes on once the service has a provider and a TMDB key it can use (below). Open once the draft is past the admin step. |
| `POST /ui/setup/users/add` | Another user, with a role, a password, a link, or both. The draft holds at most 50 users. |
| `POST /ui/setup/users/remove` | Removes a user other than the first (`SetupDraft::remove_user`). |
| `POST /ui/setup/users/done` | Goes on to the library step (`SetupStep::next`). |
| `POST /ui/setup/library` | Stores the admin's choice for each title the table showed, then goes on to the finished titles screen, or to the settings screen when that one has nothing to offer, or stays on the table after the bulk button. Refused while the first read of the library is not done. |
| `POST /ui/setup/finished` | Sets the row of each ticked title the finished titles screen offers to no list, then goes on to the settings screen, or to the confirmation once the settings are accepted. |
| `POST /ui/setup/settings` | Saves the quality, library, upgrade and clean-up, and advanced values, and goes on to the confirmation (below). |
| `POST /ui/setup/confirm` | Finishes setup (`setup::confirm`), when the settings were accepted, the finished titles screen was sent or has nothing to offer, the Jellyfin server the draft's links were made on is still the one in use, and the form's `revision` is the draft's. |
| `POST /ui/setup/back` | Goes one step back (`SetupStep::previous`), and stops at the admin step. From the connections screen it goes to the admin step. |

The library form and the finished titles form are read up to `MAX_SETUP_FORM_BYTES`, since each sends a field for every title it shows; the others keep `MAX_FORM_BYTES`.
Every user id and title a form names is checked against the draft and the library, and an unknown one is dropped.

Each users form checks its user with `users::validate_new` against the users already in the draft, and shows the form again with the name typed, never the password, and the reason.
The users step labels its password field as the users page does: "Password (optional with a Jellyfin account)" while Jellyfin lists its accounts, and "Password" while it is not configured or cannot be read (`pages::password_label`).
While Jellyfin is not configured, the step opens with "Add everyone who will use the library. Each user needs a password of their own." and its table has no "Jellyfin account" column, as the users page has none then; otherwise it says "Each user needs a password of their own, a Jellyfin account, or both." (fix round 1, P-M4).
A `UserError` reads as one of the sentences of `pages::user_error_message`, which the users page shares: "A name needs 1 to 40 characters.", "That name is already in use.", "A password needs at least 8 characters.", "A user needs a password or a Jellyfin account.", "That Jellyfin account is linked to another user.", "The last admin cannot be removed or demoted.", "At least one admin must keep a password of their own.", "That user no longer exists.", "That user's record could not be read, so nothing was changed." for a change on the users page to a user whose row cannot be read, "Jellyfin could not be read, so the link was not made. Try again." for a link on the users page, "That user was changed while the link was being made, so it was not made. Try again.", or "The change could not be saved. Try again." for a store failure, whose own text is logged at warn and never shown.
The pages call what a user is linked to "a Jellyfin account".
A password is hashed before the draft is written, with `auth::hash_password_limited`, which shares sign-in's limit of four hashes or checks at a time.
A Jellyfin link is chosen from the users `JellyfinClient::users` lists, and no Jellyfin password is asked for.
The id a form posts must be on a list read for that request, and the stored user name is the list's, never a form field.
`pages::chosen_link` makes that check, and `pages::jellyfin_field` draws the choice; the users page uses both too.
When Jellyfin is not configured, or its list cannot be read, the forms offer no link and say why, and a user then needs a password.

The library step's table shows each title with its year and type ("film" or "show"), what is known about it under the heading "What DMM knows" ("Sam is partway through", "Nobody has started it", or "Jo has finished it" for a title everyone who started it has finished, naming those users, whose lists it is suggested for), a tick per draft user, "Keep forever", and "No list: leaves" for a title on no list, in the caution colour that marks leaving everywhere.
Each row posts `row=<m|s>.<id>`, each tick `on=<m|s>.<id>.<user id>` and each "Keep forever" `keep=<m|s>.<id>`.
Each tick sits in a label that fills its cell (`label.cell`) and is named for its title, as the row's first cell names it with its year and kind, and its list, "Evergreen · 2012 · film: on Sam's list" or "Evergreen · 2012 · film: keep forever", since a box for each title shows no column head to say either and two titles of one name would otherwise share a name (`row_name`).
The label also holds the words "On Sam's list" or "Keep forever" in `span.stacked`, which shows only where the table is a box for each title and which a screen reader skips (`aria-hidden`), since the name already says them.
In a title's box the cell "What DMM knows" shows that name above it, as a user's cells do.
A row that comes to its suggestion is dropped from the draft, so it keeps following the suggestion; any other row is stored.
A row ticked for a user the draft no longer has, from a table drawn before that user was removed, is left as it was, so it cannot come to no list that way.
"Put everything with no list on mine" puts each row on no list on the admin's list.
It applies to the rows the table showed, after the ticks sent with them.
The table has no other bulk button: the finished titles screen replaced "Let the finished titles leave", and a form that still sends that button's `leave_finished` action stores the ticks it carries and stays on the table, as any action but `next` does.
Every send of the table clears the draft's `finished_submitted`, and the button that goes on (`action=next`) moves the draft to `Confirm`, so the finished titles screen is due again each time the table goes on.
The button names the screen it goes on to (`next_at_confirm`): "Next: finished titles" when the finished titles screen has a title to offer for the draft as the table was drawn, by the test that screen uses (`setup::finished_rows`), "Next: settings" while the settings are not accepted, and "Next: confirm" otherwise.
The table and that test come from the one watch reading and the one read of the store (`setup::library_and_finished_rows`).
The label is a forecast from the page as it was drawn, and the next screen can differ when the table is sent with other ticks than it was drawn with, when another tab changes the draft meanwhile, or when the watch reading is taken again and reads otherwise.
Adding a user, removing one and sending the admin step again clear it too, since each changes the users the screen judges by.

The finished titles screen shows the table of the admin's finished titles page (below), drawn from the draft by `setup::finished_rows`: the listers are the lists the library table chose for each title, "keep forever" is its row's mark, every lister counts as made at setup, and the watch state is the reading the library step uses.
The titles are not linked, since no title page opens before setup is finished.
Every row is ticked, and below the table a line says that each ticked title goes on no list and when it leaves (`leaves_after`, as the library step says it), and that anyone can put it back from its page until then.
"Next: settings", or "Next: confirm" once the settings are accepted, posts the ticks to `POST /ui/setup/finished`, which reads the screen's titles again, sets the row of each ticked one to no list, drops a ticked title the screen no longer offers, marks the draft's `finished_submitted` and goes on; with nothing ticked the rows stay as they were.
With nothing to offer the screen is skipped, and `GET /ui/setup` at `Confirm` shows the settings screen or the confirmation.
`POST /ui/setup/confirm` before the screen was sent, while it has a title to offer, redirects to `/ui/setup`, which shows the screen, and writes nothing.
The screen's "Back" goes to the library step, as the settings screen's and the confirmation's do.

### The connections screen

The connections screen and the settings screen (below) are drawn and saved in `pages/setup/connections.rs`, with their tests; the routes and the other screens stay in `pages/setup.rs`.
The connections screen draws the provider and release search, TMDB and Jellyfin groups of the Settings page (below) in one form, each with `group_fields` and `Place::Setup`, under the heading "Connections".
It says what the connections are for, and `SETUP_OPEN`: "Until setup is finished, anyone who can reach this page can enter or change these connections."
It says what the connections are for, in `CONNECTIONS_INTRO`, which names the two that going on tests: "DMM reads the library from Real-Debrid or TorBox and names each title through TMDB, so setup needs a token for the one and a key for the other. Jellyfin is optional. If the environment set the debrid service's token or the TMDB key, its field says Set. Leave it empty to test the one that is set."
A secret field is drawn empty and says "Set" or "Not set", and a stored connection no client could be built from carries the page's note above its group (`unusable`).
Its fields look as the Settings page's do, since `group_fields` puts them in the same `div.setting-fields` (under "Settings" below): a field 20 rem wide at most, the "Set" badge framed, a caution note in the caution colour, and a refused field outlined in the problem colour; `SETUP_OPEN` and the notes above a group are in the caution colour too.
On setup's screens a group's fields are 44 rem wide at most, the width of a section of the Settings page, so a hint's lines are about as long as there: 704 pixels against the 670 a section's padding leaves.
Drawing the screen sends no request, at any step and also when a refused form is drawn again inside the save that holds the draft lock.
Its button names the screen it goes on to: "Next: users" or "Next: existing library" for the step the draft is on.
At `Confirm`, with the finished titles screen already sent, it is "Next: settings" or "Next: confirm".
While that screen is due, the label comes from a watch reading already held and still reusable, looked at without waiting for its lock, and from the store (`held_offer`), and reads as `next_at_confirm` gives it.
With no such reading it is "Save and continue setup", which forecasts nothing.
The label is a forecast from the page as drawn: a save that switches the debrid account takes the draft back to the library step, and one that changes the Jellyfin server takes a draft with a link back to the users step.

`POST /ui/setup/connections` saves each group as the Settings page saves it, by `Saver::Setup` (`connection_outcome`), over the record as it is stored when that group's turn comes; a group refused saves nothing of its own, and a group that was not refused is saved.
Three things differ from the page (decision 1 of Task 10).
No user exists, so rule 17 reads no user and refuses nothing.
A log line that names the admin on the page says "Setup".
And a move is made at once, with no confirmation: another account's token goes through `account_move::start`, which before setup is finished notes nothing to bring over, and another Jellyfin server through `jellyfin_move::move_to_server`, which takes the Jellyfin gate for writing, saves the record with the server's id, links nobody and notes no watch mark, since no user is stored.
A server older than Jellyfin 10.9 is not refused here, since no watch state is stored to write to it.
A switch that finds its gate busy past `account_move::SWITCH_BOUND` saves nothing, and the screen is drawn again (503) with "The library was busy for 45 seconds, so the new token was not saved. Send the form once more." or "The Jellyfin sync was busy for 45 seconds, so the new Jellyfin server was not saved. Send the form once more." above its group.

The whole save runs in a task of its own that holds the setup draft lock, so a request dropped at any moment leaves a switch and the draft's change for it both made or both not made.
After a switch to another debrid account (`Connections::account_changes` moved), the draft drops its answers about the old library (`SetupDraft::library_changed`), and the first read of the library starts again (`AppState::account_changed`).
After a change to another Jellyfin server, or a clear, the draft's links go (`SetupDraft::jellyfin_changed`), the held watch reading is dropped, and the draft's `links_taken` is set: the users step then says "The Jellyfin connection changed, so every link to a Jellyfin account was taken away, and a user with no password of their own was taken out of setup. To link a user again, remove them and add them back with their Jellyfin account, and with their password if they had one. To link the admin again, use Back to reach the admin step and send it again with their Jellyfin account and password." each time it is shown, whatever the screen did meanwhile, until `POST /ui/setup/users/done` clears it.
The users step has no control that links a user already in the draft, so the sentence says how each is linked again.

A stop or a panic in the middle of the save is covered as well (finding 2 of Task 10's review).
Before a group's save that may switch the account (a provider and token other than the stored ones) or take the links away (a clear of a Jellyfin connection), and before a move is made, the save marks the change in the draft (`SetupDraft::changing`) and stores the draft as it is.
The mark goes with the store that follows: with the draft's own change when the change was made, or with the draft exactly as it was, its revision included, when the library or the sync stayed busy.
A draft found with the mark still set belongs to a save that was cut short, and only two places can tell that no save is in flight: the start of the process (`setup::finish_interrupted_change`, `main.md`), and a setup POST once it holds the draft lock, since the save's task holds that lock from start to end.
Both finish the draft change the cut-short save would have made, and only that one (`SetupDraft::finish_interrupted`): the account's, the server's, or both, whether or not the switch itself was made, then clear the mark and store the draft.
A GET takes no lock and writes nothing, so it cannot tell a save in flight from one cut short: for a draft with the mark set it shows the screen the draft will be on once the change is finished.
A change of account takes a draft that had passed the library step back to it, and a change of server takes a draft that holds a link and had passed the users step back to that step.
Neither change takes a draft forward, and a change of server moves nothing on a draft with no link, so any other draft shows the step it is on.

When nothing was refused, the provider token and the TMDB key that no save in the request tested are tested once each, with no lock held, as typed ones are (`test_stored`, decision 2 of Task 10), and a failure shows the page's sentence beside the field, or above the group for a service that could not be reached.
Going on then needs a provider and a TMDB key the service can use (`Connections::ready`); one missing says "Choose a debrid service and type its token: setup cannot go on without one." or "Type a TMDB key: setup cannot go on without one." beside its field.
A refused form is drawn again with the values sent, never a secret, the messages beside their fields, and "Setup cannot go on yet. The message beside each marked field, or above its group, says why. A connection that was not refused is saved." above the form, with 400, 409 or 503 as the page answers.
Going on marks `connections_done`.
The request wakes the scan (`AppState::scan_nudge`) when its save made the service ready or switched the account, whether or not it goes on, and not otherwise: a request refused for one group can save another that makes the service ready, and the next request would find it ready already (`a_save_that_makes_the_service_ready_wakes_the_scan_though_the_screen_is_refused`).
The test of a stored token and key on going on runs after acceptance too, since the library step sends the admin back here when the provider cannot be read.
`test_stored` answers a `TestRefusal`, which can only be a refused or unreachable test, so no other error passes for a test that passed.

No response of setup holds a provider token, a TMDB key, a Jellyfin key, a proxy address or a release search address, typed or stored, nor an account or server id.
Changing only a field that decides where a request goes sends no stored secret there: a new Jellyfin address needs the key typed again (`JellyfinForm::apply`), a new proxy needs a stored release search address that is not https typed again, another provider needs its token typed, and a new release search address is checked for form only and searches with no stored token.

### The library step before the first read

Until the first read of the library is done (`AppState::first_scan`, `tasks.md`), the library step draws no table and has no way to go on: `POST /ui/setup/library` redirects to `/ui/setup` and changes nothing (rule 25).
It says "The library is being read for the first time: 342 of 1,210 checked." (or, before the listing is counted, "The library is being read for the first time.") and "This page looks again every few seconds, and shows the titles once the read is done."
The count is of the torrents tried, so one TMDB could not name counts too: the number shows how far the read has got, and says nothing of how many titles were named.
While the last listing failed it says instead "The debrid service could not be read, so the library is not known yet. DMM tries again at every scan, and this page looks again every few seconds." with a link, "Check the connections.", to `/ui/setup/connections`.
The page asks again by itself through a `Refresh: 5` header, which a browser follows as it follows a meta refresh, with no script.

### The settings screen

The settings screen draws the quality, library, upgrade and clean-up, and advanced groups with `group_fields` in one form with one save, "Next: confirm".
It says "DMM runs with these settings. Each was filled in from the environment where the environment set a value. After setup, the Settings page can change any of them."
Then `settings_defaults` says rule 27 of the two switches as the screen draws them, from the values their fields are drawn from: the record's on a first draw, and the values sent when a refused form is drawn again (`a_refused_settings_screen_says_the_sentence_of_the_switches_it_draws_again`).
The upgrade engine counts as on unless `upgrades_from_form` reads its interval as off (0 or an off word), and the removal of duplicates while its box is ticked.
With both on, it says `SETTINGS_DEFAULTS`, "The upgrade engine and the removal of duplicates are on. Going on means you have read what each of them deletes, which the sentences below say."; with one on, "The upgrade engine is on." or "The removal of duplicates is on.", then "Going on means you have read what it deletes, which the sentence below says."; and with neither on, nothing, as after an environment that seeded `UPGRADE_INTERVAL_SECS=0` and `DEDUP_REMOVE_DUPLICATES=false` (`going_on_from_the_settings_screen_stands_for_the_ticks_of_the_two_defaults_that_are_on`).
Each switch that deletes carries the page's sentence (rule 27).
Neither draws a tick, since going on stands for it.
The screen ends with the moved variables the environment sets (`AppState::env_moved`), by name and never with a value, under "These environment variables are set, and DMM no longer needs them: the database keeps their settings now, and the Settings page changes them. They can be taken out of the environment." (rule 28); with none set there is no list.

`POST /ui/setup/settings` reads the four groups with the page's form functions and saves them to the record in one `AppState::change_settings`.
A value outside its limits refuses the form with 400, the messages beside their fields and "Nothing on this screen was saved. The message beside each marked field says why.", and saves nothing.
A save marks `settings_done`.
The setup gate holds back the upgrade pass, the removals and every fetch until the confirmation, whatever the switches say (`the_setup_gate_holds_whatever_the_settings_screen_turns_on`).
The selection repoint is not behind the gate; it deletes nothing.

### The confirmation

The confirmation page says how many titles go on a list, how many leave and on what date (UTC, as "6 December 2026"), and how many episodes of the listed shows will be fetched (`setup::summarise`), as "DMM will start fetching 10 episodes of 1 show.", or "Nothing new will be fetched."; it names no film, since every title setup lists is in the library.
It says "The users, their lists and what they have watched are written only when you finish setup. Afterwards, sign in with the admin's name and password." and "Before you finish, you can look at the connections or the settings again.", which links to `/ui/setup/connections` and `/ui/setup/settings`; either screen, sent again from there, leads back to the confirmation.
Its form carries the draft's `revision`, which changes on every save of the draft.
`POST /ui/setup/confirm` holds the Jellyfin gate for reading (`AppState::jellyfin_gate`) from its watch reading to its store write, so a change to another Jellyfin server waits for it.
Under the gate it checks that the server the draft's links were made on (`SetupDraft::jellyfin_server`) is still the server in use: none while the settings record holds no Jellyfin connection, else the one the record names, or the one the held client reads while the record names none (`server_in_use`).
A draft with no link, or one that names no server, passes.
When the server in use is another, or none, the links go (`SetupDraft::jellyfin_changed`), the draft goes back to the users step, nothing is written, and the answer is 409: "The Jellyfin server changed after the users were linked, so setup was not finished and nothing was written. The links were taken away: link the users again."
When it cannot be told, because the settings could not be read, or because the record names no server and Jellyfin did not answer, nothing changes, the draft included, and the answer is 503: "The settings or Jellyfin could not be read, so setup was not finished and nothing was changed. Try again in a moment."
A link made on the admin or users step records the server in use, which is then recorded in the settings when the held client read it (`present_server`).
A confirmation whose `revision` is not the draft's, because the choices changed after the summary was drawn (from another tab, say), writes nothing and answers 409 with the summary as it is now and "The choices have changed since this page was shown. Check the summary again."
After a confirmation that wrote, the page nudges the reconcile job and the episode monitor (`AppState::reconcile_nudge`), drops the held watch reading and redirects to My watchlist (`pages::HOME`), which asks for sign-in, so the first sign-in after setup lands where every later one does (finding 16 of the follow-up).
A watchlist with nothing on it says "Nothing is on your list yet. Search for a film or show to add it.", with "Search" a link to the search page.

### The watch reading and the draft lock

The library step, the finished titles screen and the confirmation use one watch reading (`setup::read_watch`), held in the `UiService` with the time it was read and the linked users it was read for.
It is read again when it is five minutes old (`WATCH_MAX_AGE`) or when those have changed.
A failed reading is not held.
While it fails, all three answer 503 with "Jellyfin could not be read", a link to try again and a way back, and `POST /ui/setup/confirm`, `POST /ui/setup/finished` and `POST /ui/setup/library` write nothing.
When a reading is taken, the pages fetch the title record of every show in the library that some user in it has watched a regular episode of (`setup::watched_shows`), with `titles::refresh_titles`, the scan loop's refresh.
A fresh record costs no request, a TMDB failure ends the pass after one title's retries, and a reload within five minutes uses the held reading and fetches nothing.
A second lock in the `UiService` serialises the setup forms, so two sent together cannot lose one another's change to the draft; the connections screen's save hands it to the task it runs in.
Each form checks `try_setup_finished_at` again once it holds that lock, so a form that waited behind a confirmation redirects to My watchlist and saves no draft.
A mark that cannot be read then is not taken for an unfinished setup: the form answers 500 with "The library could not be read. Try again.", as every path does when the first read of the mark fails, and writes nothing (`a_setup_post_that_cannot_read_the_mark_under_the_draft_lock_writes_nothing`).

Log lines name counts and errors, never the draft, a password or a hash.
A draft that does not decode is logged by the line and column where it stopped decoding, and setup starts again.

## Users

`pages/users.rs` serves the admin's users page.
Every route answers 403 to a signed-in user who is not an admin, judged from the user record read for that request, so an admin who is demoted loses the page at once.
Without a session, step 7 applies: a GET is redirected to sign-in and a POST answers 401.
The `{id}` in a path is a user id, 16 lowercase hex characters, and any other id answers 404 before any lookup.

| Route | What it does |
|---|---|
| `GET /ui/users` | The table of users, the form that adds one, and who receives titles added to the library directly. |
| `POST /ui/users/add` | Adds a user with a name, a role, and a password, a Jellyfin account or both (`users::add_user`). |
| `GET /ui/users/{id}/remove` | Says what removing the user does, with the button that does it. |
| `POST /ui/users/{id}/remove` | Removes the user (`users::remove_user`). |
| `POST /ui/users/{id}/password` | Sets a password, or clears it when the form sends `clear` (`users::set_password`). |
| `POST /ui/users/{id}/role` | Makes the user an admin or a user (`users::set_role`); a `role` other than `admin` or `user` answers 400. |
| `POST /ui/users/{id}/link` | Links the user to a Jellyfin account (`users::link_jellyfin_with_reading`), or unlinks them on an empty choice (`users::link_jellyfin`). The account the user already has takes no reading, and only refreshes the stored Jellyfin name (`users::refresh_jellyfin_name`). |
| `POST /ui/users/direct-add` | Stores who receives titles added to the library directly. |

The page changes a user only through those `users::` functions and never writes a user record itself.
A POST that succeeds redirects to `/ui/users` with what it did, and the page then says so in one notice under its heading, drawn with `html::Notice` (finding 32): in the good colour when what the admin asked for was done, and plain when nothing changed.
The redirect carries `did=<what>&user=<id>`, a removal's too.
The page draws the notice only when `user` has the shape of a user's id and the store agrees with the notice as the page is drawn, and it names the user by that lookup, never by words from the request (fix round 1 of task 7, N-I1).
It reads the store through calls that report a failure (`Store::try_get_user`, and for "Give them to" `Store::try_all_users` and `Store::try_ui_setting`), and draws nothing when one fails, when the store disagrees, or for a `did` the page does not know.
An address made by hand, a reload or the back button therefore cannot report a change the table does not show.

| `did` | Notice | Drawn while |
|---|---|---|
| `user-added` | "Jo is added." (good) | the user exists |
| `user-removed` | "The user is removed, with their watchlist." (good) | no user has the id |
| `role` | "Jo is now an admin." or "Jo is now a user.", by the role the user has (good) | the user exists |
| `role-same` | "Jo's role was not changed." (plain) | the user exists |
| `password` | "Jo's password is set." (good) | the user has a password |
| `password-cleared` | "Jo's password is cleared, so they sign in with their Jellyfin password." (good) | the user has none |
| `direct` | "Titles added at the debrid service now go on Jo's list." (good) | the user is the one who receives them |
| `direct-same` | "Nothing was changed: titles added at the debrid service still go on Jo's list." (plain) | the user is the one who receives them |
| `unlinked` | "Jo is no longer linked to a Jellyfin account." (good) | the user has no link |
| `link-same` | "Jo's Jellyfin account was not changed." (plain) | the user exists |

The add and the removal have codes of their own, so a way back that points at the users page cannot pick up a list page's `added` or `removed` and say a user was added.
"Change" beside a role decides between a change and none from the role `users::set_role` gives back, the one it replaced, read under the lock it sets the role under; when that read fails, nothing is set, and the page says why with no notice.
Every change of the page to a user, the role, the password, the link, the removal and "Give them to", tells a user who is not there from one whose row is there and cannot be read (`users::find`, `Store::try_get_user`).
A user who is not there is refused with 400 and "That user no longer exists."
One whose row cannot be read is refused with 500 and "That user's record could not be read, so nothing was changed.", nothing is written, and the failure is logged at warn with the user's id and no other field of the row.
"Save" beside "Give them to" decides from who received the titles before, read through `Store::try_all_users` and `Store::try_ui_setting`; when that read fails, the change is still made and the redirect carries no notice.
A link made says what `link_notice` says (below).
One that a rule refuses shows the page again with status 400, the rule's sentence from `pages::user_error_message` and the name typed into the add form, and changes nothing.
Removing or demoting the only admin with a password says "The last admin cannot be removed or demoted." when no other admin exists, and "At least one admin must keep a password of their own." when other admins exist without one.
"Jellyfin could not be read, so the link was not made. Try again." answers 503 instead, and a store failure 500 with "The change could not be saved. Try again.", the store's own text going to the log at warn.
Password fields are `type="password"` with `autocomplete="new-password"`, and a password is never put back into a form, a redirect or a log line.
The add form's password field is labelled "Password (optional with a Jellyfin account)" while Jellyfin lists its accounts, and "Password" while it is not configured, where the form says each user needs a password, or cannot be read, where it says a user then needs one (`pages::password_label`, finding 37 of the follow-up and fix round 1, P-M2).

The table shows each user's name, role, whether a local password is set ("Has one" or "None", so the status is not taken for the "Set password" button beside it), the linked Jellyfin account and the size of their watchlist, next to the forms that change them.
Under 48 rem it is a box for each user (`stack`, under "Page frame" below), headed by the user's name, with each cell under the name of its column, which it carries in `data-label`: the forms under "Role", "Own password" and "Jellyfin account", stacked, then the size of the watchlist under "Watchlist", and "Remove" last.
Every button on the page is plain, the rows' and "Add user" among them.
The label "Give them to" stays level with its select, though the row stretches its controls to one height.
Setup's users step shows the password the same way.
The Jellyfin column and the link forms appear only when Jellyfin is configured.
The link forms offer the accounts `JellyfinClient::users` returns, read for the request.
A link form's select is as wide as its longest name, up to 12 rem, and the name of the account a user is linked to, drawn above it, breaks anywhere (`overflow-wrap: anywhere` on the cell), so a long Jellyfin name cannot widen the table past the width at which it is a table (under "Page frame" below).
"Link", and "Add user" where a Jellyfin account can be chosen, wait on Jellyfin and say so while they wait (under "Forms that wait" below).
When that list cannot be read, the page says so and offers no link form.
A link to an account the list no longer has stays chosen in its form, so sending the form unchanged does not unlink.

A link goes through `users::link_jellyfin_with_reading` (`users.md`), which takes the account's reading as part of the link and starts tracking at the link.
The reading is the truth: an entry with no `counts_from`, not kept forever, whose title the history shows finished comes off the user's list at the link, and nothing in the history puts a title on it.
A user whose watch state was read from another server than the one the settings record names has their stored marks noted at the link as still to be written to this one (rule 44), so its reading clears none of them and `jellyfin_move::write_outstanding` writes them; a user linked again on the same server gets no writing (`a_link_on_another_server_gets_the_writing_and_a_link_again_on_the_same_gets_none`).
The link and the add of a linked user hold `AppState::jellyfin_gate` for reading from the read of Jellyfin's users to the last write, so no move to another server comes between the account chosen and the reading stored.
A user changed by another request while the link read Jellyfin is refused with "That user was changed while the link was being made, so it was not made. Try again." and status 400.
Sending the form with no account for a user who has none changes nothing and redirects to `/ui/users` with `did=link-same`.
Sending it with the account the user already has takes no reading, ends no session and redirects the same way, so a second press of "Link" takes nothing off.
When the name the list read for the request gives that account differs from the stored one, the stored name follows it (`users::refresh_jellyfin_name`); a name another user has is refused with the rule's sentence, and an unreadable list changes nothing.
A link's redirect carries `linked=<id>&finished=<n>&leaving=<m>`, and the page then says "{Name} is linked to Jellyfin.", followed, when `n` is not 0, by how many titles on their list were already finished and have come off it, and by how many of those are on no other list and leave the library on the date the removal delay gives from the page's time (`link_notice`).
With one title the sentences read "1 title on their list was already finished and has come off it. It is on no other list and leaves the library on 3 Dec."; with several, "3 titles on their list were already finished and have come off it. 2 of them are on no other list and leave the library on 3 Dec." ("1 of them is ... and leaves" for one), and the last sentence is left out when none leaves.
A user added with a link has their watch state read once, with `jellyfin_sync::sync_user`, straight after `users::add_user`; a new user has no entries to protect.
When that read fails, the user stays, the redirect carries `unread=<id>`, and the page says their watch state is read at the next sync.
Like every notice of the page, each of these two is drawn only when the store agrees with it: for a user who exists and has a Jellyfin link, so a URL made by hand cannot report a link that is not there.
The link's notice says that what the admin did was done, so it is edged in the good colour; the notice of a read that failed is plain (`html::Notice`).

Setting or clearing a password raises the user's credentials version, which ends every session opened before it, so a session opened with a leaked password does not survive the reset.
Removing a user's Jellyfin link, or moving it to another account, does the same, since a session opened with the old Jellyfin password must not outlast the link; a first link ends none.
When the change is the signed-in user's own, the session that sent the form is rewritten with the new version, so they stay signed in.
The rows of the user's other sessions are then removed (`Store::remove_sessions_of`) as tidying.
When the own session cannot be kept or the other rows cannot be removed, the failure is logged at warn and the page goes on as after a success, since the old sessions no longer sign in.
An admin who demotes themselves is sent to their own watchlist, `/ui/watchlist?did=demoted`, since the users page is no longer theirs, and the watchlist says "You are now a user." in the good colour, which it says only to a viewer who is not an admin.

The remove page of a user who is not there answers 404 with "That user no longer exists."; that of a user whose row is there and cannot be read answers 500 with "That user's record could not be read.", logged at warn by the user's id alone, and offers no button (fix round 1, P-M8).
The remove page says how many titles in the library are on no other list and will start leaving, as "3 titles are on no other list and will start leaving."
A title on no other list that the library does not hold yet is counted apart, as "2 more are not in the library yet and will no longer be fetched." (or "1 more is not in the library yet and will no longer be fetched."), and the sentence is left out when there are none.
The numbers come from `Store::titles_leaving_if_removed`, which shares its selection with `Store::remove_user`, so they are the sizes of the two sets the removal would return at that moment.
When no title in the library would leave, the page says "No title will start leaving." as a sentence of its own.
The log line of a removal gives both counts.
When the lists cannot be read, it answers 503 with a link to try again, and shows neither a count nor the button.
The button, "Remove Jo", is the page's one filled button, in the problem colour, since it deletes.
It also says when the user is the one who receives titles added to the library directly, and who receives them once the user is removed, as "Jo receives the titles added at the debrid service. Once Jo is removed, Alex receives them."
Removing a user removes their sessions with them, so they are signed out.
An admin who removes themselves, when the rules allow it, gets a response that clears the session cookie and redirects to `/ui/signin`, which says nothing of it: a page shown to anyone cannot check a claim its address makes, and the confirmation page said before the press that they would be signed out.

The page names who receives titles added to the library directly as `watchlist::designated_among` resolves it: the user the `DIRECT_ADD_USER` setting names while that user exists, else the admin created first.
Its section, "Titles added at the debrid service", says "When someone adds a title at the debrid service and it is on no list, DMM puts it on one user's list. These titles go on Alex's list.", or "There is no admin, so these titles go on no list." in place of the last sentence.
`POST /ui/users/direct-add` stores its `user` field under that setting with `Store::set_ui_setting` when it names an existing user whose record can be read; any other value shows "That user no longer exists." and changes nothing, and a user whose row cannot be read is refused with 500 as above.

When Jellyfin is configured, the page ends with a "Jellyfin webhook" section.
It shows the full URL of the webhook, built from the scheme and `Host` of the request (`Ctx::origin`, from `http::request_origin`: https when `X-Forwarded-Proto` says so), `/ui/api/jellyfin/webhook/` and the stored secret.
It says to add a Generic destination with that URL and to tick the notification types Playback Stop and User Data Saved, as the README does.
Under it, one sentence says the address must be one Jellyfin can reach DMM by, with a host name DMM accepts: an IP address, a single-label name, or a name listed in `UI_ALLOWED_HOSTS`.
First-start setup stores the secret, so only a read that fails, a row that does not decode or a row that is empty or missing leaves none.
The store logs a read that fails and a row that does not decode at error, with the setting's key, `webhook_secret`, and nothing of the row (`Store::ui_setting`), and nothing in the UI writes the secret again.
The section then says why it shows no URL, what the admin can do, and what is left when a reload does not help: "The webhook has no address, because the secret that first-start setup stored for it could not be read. Reload this page to read it again. If a reload does not help, the secret is missing or damaged, and no page here can make a new one; a damaged one leaves an error in the log. Without the webhook, DMM learns what was watched at each read of Jellyfin."
Only an admin sees the page, and like every UI page it carries `Cache-Control: no-store`, so the browser does not keep the secret.
`.users .webhook` in `app.css` lets the long URL wrap on a narrow screen.

## Finished titles

`pages/finished.rs` serves the admin's finished titles page, which offers to take titles off the lists when everyone who lists them has finished them.
An entry made at setup for a title its user had already finished counts only later plays, so without this page such a title would stay on the list until it is watched again.
Both routes answer 403 ("Admins only") to a signed-in user who is not an admin, judged from the user record read for the request, as the users page does, and without a session a GET is redirected to sign-in and a POST answers 401.

| Route | What it does |
|---|---|
| `GET /ui/finished` | The titles `watchlist::offered_as_finished` offers (`watchlist.md`), in a table, every row ticked. |
| `POST /ui/finished` | Takes every entry of each ticked title that the rule still offers off the lists, as finished. |

The page reads the lists through `model::load_library`, which also names each title as the library page does, and the watch state with `Store::try_all_watch`.
It also reads the users and the title records, and a read of the users that does not hold the signed-in admin counts as a failed read, since a read that fails as a whole reads as no users.
The users the rule checks for one partway through a title are those the read returned and every user id with watch state for the title, so a user whose row the read skipped, because it does not decode, still keeps a title they are partway through off the page.
When the lists or the watch state cannot be read, either route answers 503 with "The library could not be read. Try again." and writes nothing.

Above the table are the heading "Finished titles" and a paragraph: "Each title here is on the list of someone who has finished it, and nobody else is partway through it. A title someone keeps forever, or a show that is still running, is never listed."
Each row has a tick box (field `title`, value `m.<id>` or `s.<id>`) in a label that fills its cell (`label.cell`), the title linked to its page with its year, "Film" or "Show", and the names of the users who list it; the rows are sorted by title.
Below the table is the button "Take these off the lists", with the line "Each title ticked comes off every list, and one the library holds leaves it on 6 Dec, when the removal delay ends. Until then anyone can put it back from its page." (`short_date` of now plus `REMOVAL_DELAY_SECS`).
The page can offer a listed title the library does not hold yet, and taking it off the lists stops its fetch, so the page speaks of leaving only for a title the library holds.
With nothing to offer, the page says "There are no finished titles to take off the lists." and shows no table and no button.

The POST reads the lists and the watch state again and applies the rule to each ticked title, skipping one that no longer passes, such as a title someone has marked "Keep forever" since the page was drawn.
For the titles that pass it writes one `Store::apply_list_changes` of a `ListChange::RemoveFinished` for every entry, which the store applies only while the entry is unchanged and not kept forever, so an entry changed between the read and the write is left alone too.
Each leaves a `LeftReason::Finished` record, and a title that no user lists then has a leaving time.
When it took any entry off, it then wakes the reconcile job and the episode monitor (`AppState::reconcile_nudge`).
Either way it redirects to `/ui/finished?taken=<n>&skipped=<m>`.
The page then says, of the admin who sent it, "You took 1 title off the lists. If the library holds it, it leaves on 6 Dec." or "You took 3 titles off the lists. Those the library holds leave it on 6 Dec.", or "You took no title off the lists.", with the date from the page's time.
When some ticked titles were skipped, a second sentence gives the cause that always holds, then the common ways it comes about: "1 title was left on the lists: when you pressed the button it no longer met this page's conditions. Since you opened the page, someone may have started it, added it or kept it forever, or a new episode may have aired." or, for more, "2 titles were left on the lists: when you pressed the button they no longer met this page's conditions. Since you opened the page, someone may have started them, added them or kept them forever, or a new episode may have aired."
The notice stands above the page's introduction, which states the conditions, and a page with nothing left to offer has no introduction, so the sentence speaks of "this page's conditions" rather than of conditions above or below it.
It is edged in the good colour when it took titles off and left none on the lists, and is plain otherwise.
"Take these off the lists" is a plain button, since the page is no confirmation.
The count of taken titles is of the titles that passed the rule, so a title whose entry changed in the moment between the read and the write is counted as taken although the store left it.
The count of skipped titles is of the ticked titles that failed the rule and that a list still holds, so a title every lister took off since the page was drawn is counted neither way, and the log line gives it as a count of its own.
The form is read up to `MAX_SETUP_FORM_BYTES`, since it sends a field for every title the page offers.
A store failure answers 500 with "The change could not be saved. Try again.", the store's own text going to the log at warn.
The log line of a POST gives the counts only.

First-start setup shows the same table as its finished titles screen (see "First-start setup" above).

## Settings

`pages/settings.rs` serves the admin's Settings page, which edits every group of the settings record (`settings.md`): first the three connections, the provider with its token and the release search, the TMDB key and Jellyfin, then quality, the points of the kinds of release, the library, upgrades and clean-up, and the advanced values.
The connections' saves, the confirmation of a move and `PendingMoves` are in `pages/settings/connections.rs`, and the points with their confirming screen in `pages/settings/points.rs`, each with its tests; the field tables and the drawing of the page stay in `pages/settings.rs`.
Every route answers 403 ("Admins only") to a signed-in user who is not an admin, judged from the user record read for the request, as the users page does, and without a session a GET is redirected to sign-in and a POST answers 401.

| Route | What it does |
|---|---|
| `GET /ui/settings` | The eight groups, each a form with its own Save, showing the stored record and no secret. |
| `POST /ui/settings/debrid` | Tests and saves the provider, its token, the release search address and its proxy, and the time between release searches. |
| `POST /ui/settings/tmdb` | Tests and saves the TMDB key. |
| `POST /ui/settings/jellyfin` | Tests and saves Jellyfin's address, key and library folder, or clears the connection. |
| `POST /ui/settings/quality` | Saves the audio and subtitle languages, the group headed "Languages". |
| `POST /ui/settings/points` | Saves the points of each kind, each "Never" and the step, or answers with the screen that asks first (below). |
| `POST /ui/settings/library` | Saves the removal delay, the searches per run and the episode file names. |
| `POST /ui/settings/upgrades` | Saves the upgrade interval, the titles per pass, the idle time and the switch that removes duplicates. |
| `POST /ui/settings/advanced` | Saves the four intervals, the two fetch timeouts, the releases tried per fetch and the size of the first read. |
| `POST /ui/settings/confirm` | Confirms a move to another account or server that a connection's save asked about; a move to another account then starts, and a move to another server is made. |
| `POST /ui/settings/move-seen` | Dismisses the line of a finished move to another account. |

Any other path under `/ui/settings` answers 404.
The page shows the stored record, read once per request (`settings::load`), since the record holds each value as it was typed.
When the record cannot be read, or the database holds none, the page answers 503 with "The settings could not be read. Try again."
Each field that is typed or chosen shows its default beside its label, taken from `Settings::default()`, apart from the titles per upgrade pass, whose label says that a blank is no limit.
The episode file names are a choice among the values the record stores (`settings::EPISODE_NAMES_CHOICES`); a stored value outside them, which only a hand-edited record holds, is offered too and stays chosen.
The provider is a choice of Real-Debrid and TorBox (`settings::PROVIDER_CHOICES`), labelled "Debrid service" in a group headed "Debrid service and release search", with "Choose a debrid service" chosen while the record names none.
A number is a text field with `inputmode="numeric"`, the upgrade interval a plain text field, since it also takes `off`, each switch and each clear box a checkbox sent as `on`, and each secret a password field.

A save of one of the four groups that are neither a connection nor the points reads its group with the group's form function (`settings::quality_from_form` and the three beside it), so a field takes what its environment variable took and refuses what that variable's parser would have clamped or replaced (rule 7).
A blank field takes its default, and a checkbox the form does not send is off.
The save then goes through `AppState::change_settings` (`app_state.md`), which loads the record as it is stored at that moment and assigns this group only, so two admins who save different groups keep each other's changes, and so does a save that follows a scan tick's identity write.
It runs in a task the request cannot cut short, so a POST the browser drops while the record is written leaves the page and the running service the same (`a_group_save_dropped_during_its_commit_leaves_the_page_and_the_service_the_same`).
Each of the four groups' forms carries, in a hidden field (`quality_drawn`, `library_drawn`, `upgrades_drawn` or `advanced_drawn`, `drawn_field`), a fingerprint of the group as it was drawn: a hash of the group's stored form (`fingerprint`), which holds no secret.
The quality group is hashed without the record's two switches for HEVC and HDR and its highest resolution, which its form does not show and which follow the points, so a save of the points leaves a quality form good (`the_old_switches_are_gone`).
Under the saves lock the fingerprint is worked out again from the record as it is then, and a form whose fingerprint differs was drawn before another save of its group, from another tab or by another admin (`drawn_stale`).
Such a form saves nothing, since it would put back every field of the group the other save changed, the removal delay and the languages among them (rule 10): the page answers 409 with "After this form was drawn, these settings were changed in another tab or by another admin, or DMM was updated, so nothing was saved. The settings are shown as they are now: look at them again and save once more." above the group as it is now (`STALE_FORM`, `a_form_drawn_before_another_save_of_its_group_saves_nothing`).
A build before 23 December 2026 counted one switch more in the upgrades group, `allow_resolution_downgrade`, so for that group a fingerprint worked out with the switch, on or off, matches too (`drawn_with_the_old_switch`).
A page left open over the update therefore still saves, and what it sends for the switch is ignored (`a_form_drawn_while_there_was_a_switch_for_copies_above_the_limit_saves`).
Every earlier build counted the highest resolution in the quality group, and that one the switches for HEVC and HDR too.
A quality form such a build drew is refused once, since a change it holds of any of them would be lost, and the sentence therefore names the update as a cause too (`a_quality_form_drawn_before_an_update_is_told_of_the_update`).
A form that carries no fingerprint, or an empty one, built by hand or left open from a build before the fingerprint, is refused in the same way, with 409 and nothing saved (`carries_no_fingerprint`).
Since nothing shows that the group changed, the sentence above it is its own, `UNMARKED_FORM`: "This form carried no mark of when it was drawn, as a form left open from an earlier version of this page does, so nothing was saved. The settings are shown as they are now: look at them again and save once more."
The group drawn under it carries its fingerprint, so the page's own form sent again goes through, and the log line of each refusal says which of the two it was (`a_form_with_no_fingerprint_saves_nothing`).
A value the form function refuses is answered with 400 before the fingerprint is asked about, and the group is drawn again with the fingerprint the form sent, if any.
Setup's settings screen carries the four fingerprints in its one form and is checked the same way: one that is missing or empty refuses the whole screen with 409 under `UNMARKED_FORM`, and otherwise one that differs refuses it with 409 under `STALE_FORM`; either draws the screen as the record holds it now (`a_settings_screen_drawn_before_another_save_saves_nothing`, `a_settings_screen_with_no_fingerprint_saves_nothing`).
The connections' forms carry no fingerprint, and their check is their own (below).
A save that goes through redirects to `/ui/settings?saved=<group>`, and the page then says the group is saved and when its values apply (rules 19 to 21):

| Group | The notice |
|---|---|
| debrid | "The debrid service and release search settings are saved and in use from now." |
| tmdb | "The TMDB key is saved and in use from now." |
| jellyfin | "The Jellyfin settings are saved and in use from now." |
| quality | "The language settings are saved. They apply from the next run of each job." |
| points | "The points are saved. They apply to what DMM fetches from now, and to the copies in the library in a day." |
| library | "The library settings are saved. They apply from the next run of each job, and new episode file names once nothing in the library has been read for the idle time." |
| upgrades | "The upgrade and clean-up settings are saved. They apply from the next run of each job, and the interval from the next wait." |
| advanced | "The advanced settings are saved. They apply from the next run of each job, the intervals from the next wait, and the first read's size from the next file opened." |

A form that changes nothing saves and tests nothing, and redirects to `/ui/settings?unchanged=<group>`, which says "Nothing in the TMDB settings was changed, so nothing was saved." with the group's name.
A connection's form judges that by its own rules (below); a group of values judges it under the settings lock, by comparing the record it read with the one the form would make, so its save writes nothing and wakes no job (`a_save_of_values_that_changes_nothing_says_so_and_writes_nothing`).
Setup's settings screen saves its four groups as one and has no such answer.
Clearing Jellyfin redirects to `/ui/settings?cleared=jellyfin`, which says "The Jellyfin connection is cleared, and DMM no longer uses Jellyfin." only while the record the page draws holds no Jellyfin connection, so an address made by hand cannot say so while Jellyfin is set up (fix round 2 of task 7).
Any other query says nothing.
A save's notice and the cleared one are edged in the good colour, and the notice that nothing changed and the one of a confirmation that is gone are plain.
Each group's Save is a plain button, so the page has no filled button.
A save that goes through is logged at info with the user's id and the group, and no value.

A refused save answers 400 and draws the page again, and nothing is saved: the record, the clients and the running configuration stay as they were.
Above the refused group's fields, "Nothing in this group was saved. The message beside each marked field says why." is shown with `role="alert"`, or a connection's own sentence (below).
The group shows the values its form sent, apart from its secrets, whose fields are drawn empty, and each message sits under its field in a `p.problem` whose id is `<field>-error`.
That field carries `aria-invalid="true"` and an `aria-describedby` that names the message, and its sentence (`<field>-hint`) when it has one.
The other groups show the stored values.
When the record cannot be read at the save, the database holds none, the store refuses the write, a client cannot be built, or, for a Jellyfin save, the users cannot be read, the page answers 500 with "The settings could not be saved, and nothing was changed. Try again.", and the error goes to the log at warn.

Two switches delete (rule 9): the upgrade engine, which is on while the upgrade interval is not 0, and removing duplicates.
Each carries a sentence that says what it deletes:

- Beside the upgrade interval: "Every interval, the upgrade engine looks for better releases of the titles in the library. When it finds one, it puts it in place and deletes the copy it replaces, and a copy added at the debrid service can be replaced too. It also gathers a show's single episodes into a whole season and deletes the single episodes. It changes a copy only once that copy has not been read for the idle time below."
- Beside "Remove duplicates": "When the library holds a title more than once, this deletes the extra copies: it keeps the best copy of a film, and for a show the copies that between them hold every episode. A copy added at the debrid service can be deleted too. Off, the copies it would delete are only listed in the log, though a second copy of the very same release is deleted either way."

While a switch is off in the stored record, a tick follows it: "I have read what the upgrade engine deletes." or "I have read what removing duplicates deletes."
A page drawn after a refusal reads the record again, so it also draws the tick of each switch the refusal names, which another save may have turned on in between (`ticks_to_draw`).
A save that turns a switch on, off in the stored record and on in the form, is refused without that switch's tick, with "Tick the box to say you have read what this deletes." beside the tick.
The upgrades save asks this inside the function `change_settings` applies (`settings::unticked`), so whether the switch was off is asked of the record the save changes.
A save that leaves a switch on, or turns it off, needs no tick.

The fields that can bring a removal forward carry a sentence and no tick (rule 10):

- The audio language: "A change also applies to the copies the library already has, a day after you make it. Until then no copy is replaced or removed as a duplicate, so you can put it back. After that, the upgrade engine replaces the copies whose sound is not in the new language. It replaces at most 20 copies a run, whatever the reason. Each copy still being checked is checked against the new language at once, and one that fails is deleted."
- The subtitle language: "A change also applies to the copies the library already has, a day after you make it. Until then no copy is replaced or removed as a duplicate, so you can put it back. After that, the upgrade engine replaces the copies without subtitles in the new language when it finds a release that has them, with as many points and no worse a source. It replaces at most 20 copies a run, whatever the reason. Each copy still being checked is checked against the new language at once, and one that fails is deleted."
- The removal delay: "A title on no list leaves the library this long after its last entry came off. Shortening it brings forward the removal of every title already leaving."

Before those sentences, each language field says what it takes, in the words the form function refuses with (`settings::audio_language_takes`, `settings::subtitle_language_takes`): "Type original for the title's languages, or a language code such as en or eng." and "Type none or off for no subtitle check, or a language code such as en or eng."
While a language field holds a code the start-up warning would be about (`no`, `na`, or three letters the probe does not know), whether stored or typed, a note beside it in `p.caution` gives the warning's advice (`settings::audio_language_note`), and the field's `aria-describedby` names it; the value is still taken.

The episode file names carry rule 11's sentence: "Changing it renames every episode file, and a media server then reads the library again. The files are renamed once nothing in the library has been read for the idle time under upgrades and clean-up."
Before it, the field says what each naming does, in the words the record stores (`config::EPISODE_FILE_NAMES_WORDS`): "canonical names each episode file from the episode it holds, such as Show (2010) - S01E02.mkv, and original keeps the file's own name, except an episode file someone corrected to an episode its name does not give, which gets the canonical name."

The dead-fetch timeout says that when the time passes the copy is deleted, and another release is fetched in its place unless the title is leaving the library or first-start setup is not finished (`acquire.md`).
The stall timeout carries rule 10's sentence as the other fields that can delete do, says what it times, what happens when the time passes, that a copy added at the debrid service can be deleted too, as the sentence of removing duplicates says, and the cases in which no release is fetched and in which the copy stays (`acquire.md`): "A change can bring a deletion forward. The stall timeout is how long a copy may go with nothing of it arriving at the debrid service. A copy that is still arriving, however slowly, is left alone. When the time passes, the copy is deleted and another release is fetched in its place. A copy added at the debrid service can be deleted too. Shortening it brings forward the deletion of every copy of which nothing is arriving. No other release is fetched for a title that is leaving the library, or before first-start setup is finished. A copy stays when its title's details are incomplete, and a copy that was ready to watch stays until first-start setup is finished."

`group_fields(group, values, errors, ticks, set, place)` draws one group's fields with no form and no Save around them, so that setup can put them in a form of its own.
It puts them in one `div.setting-fields`, the class every rule of a field in `app.css` hangs off, so the Settings page and setup's connections and settings screens draw a field alike (finding 22 of the audit).
The values come through a lookup by field name, which `stored_values` gives for a record, the messages from `errors`, a tick only for each switch in `ticks`, and whether each secret is stored from `set`, which `secrets_set` gives for a record.
A secret's field shows no value whatever `values` gives, so neither a stored nor a typed secret reaches the page.
`place` is `Place::Page` or `Place::Setup`; in setup the three fields whose sentences speak of a confirmation or of signing in say what setup does instead (`hint_in`): the token that another account's token is saved at once and the library is then read from that account, Jellyfin's address that another server is saved at once and every link to a Jellyfin account is taken away, and the clear box that the links are taken away.
Setup's settings screen shows no points, so above its groups it says which resolutions are on "Never" and where that is changed: "DMM does not fetch 2160p or 1440p until you take them off Never under the points on the Settings page, after setup."
It names the ones the record has so, and the sentence is left out when there is none (`resolutions_never_fetched`, `the_settings_screen_names_the_resolutions_on_never`).
`.setting-fields` in `app.css` spaces the fields, keeps a text box or a select to 20 rem, indents a tick under its switch, frames whether a secret is set, and gives a refused control an edge and an outline in the problem colour.
A switch's or a tick's box stands level with the first line of its words, also when they wrap, and the words of a refused one are in the problem colour.
Since the stylesheet draws the box (finding 35 of the follow-up), a refused box takes the refused control's edge and outline too, as a refused text box does, 5.89 to 1 against the page in light and 6.95 in dark; the words were the one mark while the box was the browser's own and had no edge to mark.
That outline gives way to the focus ring when the control has the keyboard's focus (`:not(:focus-visible)`), so a refused field the keyboard reaches shows the two-pixel ring in the accent that every control shows, its edge still in the problem colour (finding 9).
`.caution` gives a note of caution its colour and size wherever it stands: beside a field, above a group and on setup's connections screen.
`.settings` draws each group of the Settings page as a box and spaces the list on a confirmation page.
`sending_each_form_back_as_the_page_drew_it_changes_nothing` reads each form's controls out of the page, sends them back, and finds the stored record unchanged, so the page, the record and the form functions name every field alike; each connection's form then says nothing changed and tests nothing.

### The points

The rule numbers here are those of `docs/superpowers/specs/2026-12-21-points-design.md`, and the code is `pages/settings/points.rs`.
The group "Points" stands after "Languages" and holds six tables, "Resolution", "Source", "Codec", "Picture", "Sound" and "Channels" (`points::tables`), with the step under them as a field like any other.
A row is a kind, with the points a new database starts with beside its name, its number and its tick "Never" (`the_group_shows_the_stored_points`).
A kind's number asks for no number pad, since a phone's may have no minus.
A sentence about a kind, and what is wrong with its number or its tick, stands on a line of its own under the kind's row, and the field's `aria-describedby` names it.
The resolutions have one sentence between them, under the last of them, which every one of their fields names: "A resolution on Never is not fetched, and the upgrade engine replaces the copies DMM has of it." (rule 26).
The kinds of sound and the channels have one too, before the table of the sound: "DMM counts one sound track of a file: of those in a language you want, the one with the most points for its sound and its channels together. A file with none in such a language counts by one that states no language, or else by any." (rule 38).
The `aria-describedby` of these two tables names it and none of their fields does, since a screen reader would repeat it at each of the 30.
Setup's settings screen draws no points, so first-start setup leaves them as the environment seeded them.

A change that reaches copies in the library is not saved at once: the page answers with a screen that says what the change does and asks (rule 29).
Its counts of titles and duplicates are what the scan's own planners give, on the same records, readings, picks and kept files (`affected`, `the_counts_are_the_planners`):

| Count | What it is |
|---|---|
| copies ruled out | The files of films and episodes of a kind the new points rule out and the old ones did not, and how many of them the upgrade engine may replace. |
| copies that lose or gain points | The files whose total falls or rises (`points::revalued`), without those counted as ruled out (`a_ruled_out_copy_is_not_said_to_lose_points_too`). |
| titles played from another copy | The films and episodes whose slot `selection::plan_slots` moves under the new points, the films it makes one for, which play from another copy until then, and those played from a duplicate counted next. |
| duplicates | The torrents `tasks::plan_dedup` removes under the new points, less those `tasks::needed_torrents` keeps. It is 0 while the removal of duplicates is off. |
| files not read yet | The files a slot can name (`selection::files_a_slot_can_name`) that wait to be read for their picture (rule 19), or for their sound where the new points make a difference there (rule 40), and how many more titles and duplicates there can be once each has turned out to be what its names say. |

Each file is judged once under the stored points and once under the new ones, since the points say which of its sound tracks counts (`Judged::under`, `a_change_of_the_sound_is_counted_by_the_track_it_picks`).

The titles and duplicates are all that the new points do, and not only what they do beyond the stored ones (ruling 63 of the points plan).
While a day of hold runs the stored points have not been acted on, so a second change within it still tells what will move and go (`what_an_earlier_change_still_waits_to_do_is_said`).
A torrent that holds an episode in several files counts by the one it serves it from (`selection::episode_file`), and a slot that would move from one of them to another counts among the titles (`an_episode_a_pack_holds_twice_counts_by_the_file_its_slot_names`).
A slot made for an episode that two copies hold and no slot names is not counted: the tree lists such an episode once for each copy until then, so it is played from no other copy for it (`Planned::first_slots`, `an_episode_that_gets_its_first_slot_is_not_played_from_another`).

A file that is not read yet is in the first two rows by its names, and it moves no title and is no duplicate, since the planners leave it where it is until it is read (`a_file_nobody_has_read_is_counted_by_its_name_and_moves_nothing`).
The planners are therefore asked a second time with each such file taken as read, of the kinds its names give and with languages that pass (`languages::Judged::once_read`), and the sentence on these files says what that adds (ruling 64, `the_unread_files_say_what_they_can_add`).
That is a number at most, since a file can turn out to be something else.
Files that wait for their sound alone are told apart in that sentence, since what they count as otherwise was read (`Preview::for_the_sound`, `one_copy_and_one_title_read_as_one`).
Where the new points put a kind of the sound, the channels, the codec or the picture on "Never", it goes on that DMM can find such copies as it reads the files (`Preview::can_be_ruled_out`).
For a resolution, a codec or a picture those are the files not read at all, since one that waits for its sound alone has said all three.
A file that waits for no more than whether its DD+ is Atmos has said all else, so it is among them only when DD+ or DD+ Atmos is put on "Never", and the sentence tells it apart too (`Preview::for_atmos`, `a_file_not_read_for_atmos_can_turn_out_to_be_that_and_nothing_else`).
Of an episode a torrent holds in several files each is asked about by what is unread of that file (`each_file_of_an_episode_is_asked_about_by_what_is_unread_of_it`).
A file whose name gives a kind on "Never" is not counted there, since the first line has it already, and beside such files the sentence says "more copies" (`a_file_its_name_rules_out_is_said_once`).
It then says what DMM does with them (`can_be_found`).
Where the scan would play each film or episode of the file from another copy, it says "and plays its title from another copy the library has", also with the upgrade engine off, and promises no replacement (`a_copy_that_can_turn_out_ruled_out_gives_way_to_another_the_library_has`).
`OtherCopies` asks that of the scan's own planner (`selection::plan_slots`), over the copies that hold the film or episode, with the file taken to be of the kind (`languages::Judged::take_as`).
So a copy that is lost, ruled out itself or in the wrong language is no other copy.
For the rest it goes by what the upgrade engine may replace, as the first line does: "and replaces those when it finds a release you allow", "and replaces up to 2 of those …", or "and leaves those as they are", as for a title that is leaving (`a_copy_that_can_turn_out_ruled_out_is_promised_only_what_the_engine_may_do`).
Its words are for one or for several by how many can turn out so, and not by how many are unread (`one_copy_and_one_title_read_as_one`).

What the upgrade engine may replace is its own answer (`upgrade::RuledOutCopies`, `upgrade.md`), without the copies that are duplicates, which go or stay but are not fetched anew (ruling 66, `a_ruled_out_copy_is_promised_only_what_the_engine_may_do`).
Only settled copies whose files are read count, and the cached listings stand for the debrid account, so the page asks the provider nothing.
A torrent whose files the debrid service has lost is left out of them, as the scan leaves it out (`a_lost_copy_moves_no_title_and_makes_no_duplicate`).
The planners are asked as they will run once the day of hold after this change is over: what an admin decided and what the files count as is read as of a day later, and neither a hold that is running nor a library in use turns a count into 0.
They run on a thread of their own, since they go through the whole library several times.

A save asks in any of these cases, and is saved at once in every other (`a_change_that_touches_no_copy_saves_at_once`, `a_change_that_adds_nothing_is_no_question`):

- A copy is ruled out, or loses or gains points.
- The new points move a title or remove a duplicate that the stored ones do not, now or once every file is read.
- A day of hold runs, that after this build's first start among them, and the new points move or remove anything, now or then.
- A file is still to be read for its sound, and the new points tell the kinds of the sound or of the channels apart for the first time (`Points::starts_to_weigh_the_sound`).
- A file can turn out to be of a kind the new points put on "Never" once it is read for that kind (`Preview::can_be_ruled_out`, `a_sound_no_name_gives_is_asked_about_until_the_files_are_read_for_it`, `a_codec_or_a_picture_no_name_gives_is_asked_about_until_the_files_are_read`).
  Names seldom say mono, so the counts alone would let such a change through unseen.
  A file whose name gives a kind on "Never" already asks nothing (`an_unread_file_ruled_out_before_asks_nothing`).
- The upgrade engine is on, the library holds a settled copy, and releases can beat copies that kept their points: the step falls, a kind's number rises, or a "Never" is taken off (`Points::lets_more_win`, ruling 65, `a_change_that_lets_other_releases_win_asks`).

With the upgrade engine off the screen promises no replacement (`with_the_engine_or_dedup_off_nothing_is_promised`), and when a table cannot be read it says that DMM could not count the copies and still offers "Save" (`a_table_that_cannot_be_read_still_lets_it_save`).
The screen keeps nothing on the server.
Its form sends the same fields to the same address, with the fingerprint of the points they change, `confirmed=1`, and `counted_under`, the quality and the upgrades groups as they were when it was drawn.
So the second save knows what another admin changed meanwhile (`a_save_made_meanwhile_is_neither_undone_nor_hidden`):

- Other points refuse it, with 409 and `STALE_FORM`, as any group's form drawn before another save is refused.
- Another language or switch has the change counted again under both, on the library as it is then. The screen comes back only when a title, a duplicate or a copy the engine may replace is counted now that was not under the settings it was drawn with, or when the upgrade engine was turned on in between. A copy that merely joined the library asks nothing (`a_copy_that_came_meanwhile_does_not_ask_again`).
- A form with `confirmed=1` and no `counted_under` is asked about like any other.

The save is made under the saves lock, and only over the points and the two groups it was judged by; when one of them changed in between, it is judged again (`a_save_that_lands_between_the_count_and_the_lock_is_judged_again`).
Points that are stored already are not saved a second time: a confirmed form sent twice leads to the same notice, and any other says that nothing was changed (`confirming_saves_what_was_shown`).

### The connections

The provider token, the TMDB key, the Jellyfin key, the release search address and its proxy are never shown, on any response (rule 8).
Each is a password field drawn empty, also after a refused save, with "Set" or "Not set" beside its label (`secret_is_set`), and a blank field keeps the stored value.
The release search address, its proxy and the Jellyfin connection as a whole each have a clear box; the token and the TMDB key have none.
Jellyfin's address and library folder are shown, since rule 8 does not list them.
Two refusals keep a stored secret from going where the admin did not send it, both before any request.
A Jellyfin address that changes with the key left blank is refused beside the key (rule 16), and a new proxy, while the stored release search address is not an https one and the save keeps it, is refused beside the address (rule 15), since the new proxy would see that address in full (`a_new_jellyfin_address_with_the_key_left_blank_sends_the_key_nowhere`, `a_new_proxy_with_a_plain_http_release_search_address_kept_is_refused`).
The key's and the proxy's sentences say so: "Leave it empty to keep the key that is set, unless the address changes: a new address needs the key typed again." and "When the release search address set is not an https address, a new proxy needs that address typed again, since the proxy would see it in full."
While the record holds a token, a release search or a Jellyfin connection and its holder holds no client, which is what a start leaves when a stored value builds none (`connections.md`), a sentence above the group says so: "The token that is set cannot be used, so nothing in the library can be read or fetched until one that works is saved.", "The release search that is set cannot be used, so no release can be found until its address or proxy is changed." or "The Jellyfin connection that is set cannot be used. Type its address and key again, or clear it." (`a_stored_connection_that_cannot_be_used_says_so`).
`no_response_or_log_line_holds_a_stored_or_a_typed_secret` looks for every stored and typed secret, and every account and server id, in the plain page, in the pages after a valid save, a refused one and a move to confirm, and in what was logged at any level meanwhile.

A connection's save (`save_connection`, which `connection_outcome` makes for the page and for setup's connections screen alike, `Saver::Admin` on the page) takes these steps in order, and only the last holds the saves lock:

1. It reads the form and the stored record, and refuses what the form shows to be wrong against the record, with no request (`settings::DebridForm::apply`, `settings::JellyfinForm::apply`).
   A form that changes nothing ends here, saying so.
2. It tests the connection, with no lock held (rule 12), so the lock is never held across a test of 15 seconds or a listing of 60, and other saves and a scan tick's identity write go on meanwhile.
3. Through `AppState::change_settings`, it applies the form again to the record as it is stored then, decides whether the new values are the account or the server the record holds or a move, and saves, recording the account's or the server's id in the same save.
   Under the lock, values other than the record's must be the ones the test tested, or another save changed the record meanwhile, and nothing is saved.
   A record that the listing now decides for, where the test did not list the account, saves nothing either.

The provider's form tests the token only when the provider or the token changes, so that a provider that is down does not stop an admin from correcting the release search (`a_blank_secret_keeps_the_stored_one_and_a_clear_removes_an_optional_one`).
Its test first finds what the library holds against the new account: the account's listing where `settings::listing_decides` says it decides, and `account_move::holds_copies` otherwise (`connections.md`); it then reads the account the token belongs to.
Both count a release a stored move still waits for as one of the library's copies, so during a move a token for a third account, or for the old one, asks for a confirmation (`during_a_move_a_token_for_another_account_asks_to_confirm_a_move`).
A token for another account, or for the other provider, is saved with no confirmation only while the library holds no copy and no move waits for a release, and that save changes the account, so it is guarded as a move is (`account_move::save_over_empty_library`, `account_move.md`).
It takes the run gate first, waiting at most 45 seconds for the runs in flight, then asks `holds_copies` again under it, and only then saves under the saves lock.
The save runs in a task of its own, so a request the browser drops leaves it either not made or made in whole.
A copy that arrived while the token was tested makes the change a move, and the page asks the admin to confirm it; where the record names no account, so that only the listing could tell the accounts apart and none was read, the save answers 409 instead and the admin saves again (`a_change_made_while_a_connection_was_tested_saves_nothing`).
A save that goes through switches to the new account as a move does, with nothing to bring over, and the account counts as changed (`a_token_for_another_account_asks_to_confirm_a_move_while_the_library_holds_a_copy`).
A token for the account the record names, or for the account the listing found the library in, needs none of this.
Under the lock `settings::debrid_change` decides: a token for the same account is saved as any other value, with the account's id recorded (`a_token_for_the_same_account_is_saved_as_any_other_value`), and a token for another account, or for the other provider, while the library holds a copy is a move (`a_token_for_another_account_asks_to_confirm_a_move_while_the_library_holds_a_copy`, `the_provider_can_be_chosen_at_any_time_and_the_other_one_is_a_move`).
The TMDB form tests a key when one is typed that is not the stored key.
The Jellyfin form tests the connection when any of its three values changes.
Before it decides, with no server id in the record and a connection set, it reads the present server's id once through the client the holder holds (`Connections::present_server_id`), records it (`AppState::record_identity`), and decides with it, so the same server at a new address is saved; a server that does not answer leaves none, and a new server is then a move (`with_no_server_stored_the_present_server_is_read_first`).
Whether an admin has no local password is read from the store just before the save and passed in, since the function the save applies cannot await; a read that fails (`Store::try_all_users`) answers 500 and logs the store's error.
Under the lock `settings::jellyfin_change` decides: the same server is saved with its id recorded, another server is a move (`another_jellyfin_server_asks_to_confirm_a_move_and_confirming_makes_it`), and clearing, or a move, while an admin has no local password is refused (rule 17, `clearing_or_moving_jellyfin_while_an_admin_has_no_password_is_refused`).
The test of the connection also reads the server's version, and a move to a server older than 10.9 is refused there with nothing to confirm, since the writing of the watch state that follows a move needs 10.9 or later (`a_move_to_a_server_older_than_10_9_is_refused_when_asked_and_when_confirmed`).
A version that cannot be read refuses nothing, and a first connection and the same server at another address are not checked.
A move with no server id to move to is refused as a record changed meanwhile (409); `jellyfin_change` never answers one, and this keeps a later change there from saving a move with no confirmation.
A clear removes the three values and keeps the server's id, so a server set later is still told from this one.
A save that leaves Jellyfin's values as they are never meets rule 17's refusal.

A failed test, a rule and a record changed meanwhile each answer with one sentence, which names its connection and quotes no error, token, key or address (`a_connection_that_fails_its_test_saves_nothing_and_says_why`, `a_service_that_cannot_be_reached_saves_nothing_and_says_so`, `a_provider_that_does_not_answer_saves_nothing_within_the_tests_bound`):

| What happened | Status | Where | What the page says |
|---|---|---|---|
| The provider refused the token | 400 | under the token | "That token cannot be used with TorBox, so nothing was saved. Check that it was copied in full." |
| The provider could not be reached, for the account or its listing | 503 | above the form | "TorBox could not be reached, so the token could not be tested and nothing was saved. Try again later." |
| TMDB refused the key | 400 | under the key | "That key cannot be used with TMDB, so nothing was saved. Check that it was copied in full." |
| TMDB could not be reached | 503 | above the form | "TMDB could not be reached, so the key could not be tested and nothing was saved. Try again later." |
| Jellyfin refused the address or the key | 400 | above the form | "That address and key cannot be used with Jellyfin, so nothing was saved. Check that the address starts with http:// or https:// and that the key was copied in full." |
| Jellyfin could not be reached | 503 | above the form | "Jellyfin could not be reached at that address, so the connection could not be tested and nothing was saved. Check the address, or try again later." |
| Rule 17 | 400 | above the form | `settings::JELLYFIN_CHANGE_REFUSED` |
| A move to a Jellyfin server older than 10.9 | 400 | above the form | "That Jellyfin server runs a version older than 10.9. Moving to it needs 10.9 or later, because DMM then writes what each user has watched to it, so nothing was saved." |
| The record or the library changed while the test ran | 409 | above the form | "These settings, or the library, changed while the new values were being tested, so nothing was saved. Look at them again and save once more." |
| Another account's token over an empty library found the library busy for 45 seconds | 503 | above the form | "The library was busy for 45 seconds, so nothing was saved. Save once more." (`a_save_over_an_empty_library_that_finds_it_busy_saves_nothing`) |

The provider's sentences name Real-Debrid or TorBox, whichever the form chose.
A saved connection is in use at once: the next call through `AppState::provider` goes to the new client, the Jellyfin holder holds the new server's client, and TMDB has the new key (rule 20, `a_saved_connection_is_in_use_at_once`).

A move saves nothing.
The page answers 200 with a page that asks the admin to confirm it: "Move the library to another account?" or "Move to another Jellyfin server?", a sentence saying what the move is, then "When you confirm:" and what it does, rules 30 to 35 for an account and rules 37 and 39 to 43 for a server (rule 38 refuses the move before this page is drawn).
The sentence says what the service knows where the record names the account or the server: "This token belongs to another account than the one the library is in now, so saving it moves the library to the TorBox account it belongs to." or "This address and key lead to another Jellyfin server than the one DMM uses now, so saving them moves DMM to that server."
Where the record names none and the service only infers the move, the sentence says what it found instead: "DMM has no record of which account the library is in, and the TorBox account this token belongs to holds half of the library's copies or fewer, so saving it moves the library to that account." or "DMM has no record of which Jellyfin server it uses now, so it cannot tell whether this address and key lead to the same one, and saving them moves DMM to the server they lead to." (`a_confirmation_says_what_the_service_found_where_it_infers_a_move`).
Each ends "Nothing has been saved yet.", and none shows an id.
A move to another account brings a set over as it brings any other copy, once (rule 43 of the torrent-holds-files design), so the page says nothing of copies of several films (`a_move_of_a_library_that_holds_a_set_counts_no_copy_left_behind`).
Its form sends only an id, `move`, and the page holds neither the token nor the key, nor an account or a server id.
Its button, "Move the library" or "Move to this server", is the page's one filled button, in the accent, since a move deletes nothing.
`PendingMoves`, on the UI service, holds the change under that id in memory: a random 64-hex-character id (`auth::new_token`), bound to the admin who made it, usable once, gone after ten minutes or a restart, never stored or logged, with a `Debug` that shows no secret and no id (`a_move_waits_for_its_admins_confirmation_once_and_for_ten_minutes`).
An admin holds one at a time: a new move replaces the one they held.
Each new move held, and each confirmation sent with an id, first drops every change older than ten minutes, so a typed token or key outlives its ten minutes only until some admin next asks for or confirms a move (`an_expired_move_is_dropped_when_any_confirmation_is_taken`).
`POST /ui/settings/confirm` takes the change the id names; one that is unknown, used, expired or another admin's redirects to `/ui/settings?confirmation=gone`, which says "That confirmation can no longer be used: it was used already, it is more than ten minutes old, it is another admin's, or DMM does not know it, as after a restart. Nothing was changed.", and another admin's stays held for its own.
Confirming a move to another account starts it: `start_account_move` calls `account_move::start` with the provider group's values and the account's id the change holds, and once the switch is made redirects to `/ui/settings?saved=debrid` (`confirming_a_move_to_another_account_starts_it_and_a_confirmation_is_used_once`).
The change also holds the stored provider group the decision was made against (`PendingChange::Account::against`), and a record whose provider group differs from it by the confirmation, as after a save of the release search address, its proxy or its interval from another tab, changes nothing: the page answers 409 with "These settings, or the library, changed while the new values were being tested, so nothing was saved. Look at them again and save once more." (`a_move_confirmed_after_another_save_of_the_provider_group_changes_nothing`).
Otherwise the move would put back the group as the form saw it up to ten minutes earlier, and with it a proxy that a save in between replaced, which would then see a plain-http release search address in full.
Setup makes its move at once, with the same check.
A library that stays busy for 45 seconds answers 503 with "The library was busy for 45 seconds, so it was not moved and nothing was saved. Save the debrid service form again to be asked once more.", since the confirmation is used up (`a_confirmed_move_that_finds_the_library_busy_saves_nothing`); any other failure answers 500 as a save that failed does.
Confirming a move to another Jellyfin server makes it (rules 37 to 39): `start_server_move` first reads the new server's users, id and version through a client built for the values the change holds, with no lock held and within 15 seconds (`connections::TEST_BOUND`), then calls `jellyfin_move::move_to_server` with those values, the server's id and the users (`jellyfin_move.md`).
Up to ten minutes pass between the form and the confirmation, so a server at that address that now gives another id starts no move: the page answers 409 with "The Jellyfin server at that address is no longer the one the form was sent for, so DMM did not move and nothing was saved. Save the Jellyfin form again." (`a_server_that_answers_another_id_at_the_confirmation_starts_no_move`).
A server that is now older than 10.9 answers 400 with the sentence the form gives, and nothing is saved.
It answers 200 with "Moved to another Jellyfin server", the sentence "DMM now uses the new Jellyfin server. What each linked user has watched is written to it over the next syncs, for every item it holds.", and two lists of names in the service: "Linked to the account of the same name on the new server:" and "Not linked, because the new server has no single account of the same name:", the second followed by a link to the users page (`another_jellyfin_server_asks_to_confirm_a_move_and_confirming_makes_it`).
The page shows no id, key or address.
The move ends the sessions of every user whose link it moved or removed, so the session that sent the confirmation takes the confirming admin's new credentials version, and they stay signed in, as the users page keeps an admin who changes their own link.
It does so only when the move itself wrote that admin's record, the session held the version the record had just before, and the stored record still holds the version the move wrote; a session that another change ended meanwhile, such as a password another admin reset while the move waited, stays ended (`keep_session_revives_only_the_session_the_move_itself_ended`).
A new server whose users cannot be read answers 503 with "The new Jellyfin server did not give its users, so DMM did not move to it and nothing was saved. Save the Jellyfin form again to be asked once more."
Rule 38, checked again at the confirmation, answers 400 with `settings::JELLYFIN_CHANGE_REFUSED` (`a_confirmed_move_is_refused_while_an_admin_has_no_password_or_the_server_cannot_be_read`).
A Jellyfin sync that stays busy for 45 seconds answers 503 with "The Jellyfin sync was busy for 45 seconds, so DMM did not move to the new server and nothing was saved. Save the Jellyfin form again to be asked once more." (`a_confirmed_move_that_finds_the_jellyfin_sync_busy_saves_nothing`).
A record that names that server by then saves the values and redirects to `/ui/settings?saved=jellyfin`, and any other failure answers 500 as a save that failed does.
Nothing is written to either server while the move is made.

While a move to another account runs, the page says how far it has got above the groups (rule 36): "The library is moving to the new account: 3 brought over, 1 given up and 1 still waiting." (`account_move::load_state`).
Once nothing waits it says "The library has moved to the new account: 4 brought over and 1 given up. A listed title whose release was given up is searched for as any title the library lacks.", with a "Dismiss" button that posts to `/ui/settings/move-seen`.
Its form (`form.dismiss`) keeps 1.5 rem from the box below it, the space a section keeps from what follows it, so the button does not touch that box (finding 41 of the follow-up).
A move brings a set over as it brings any copy, so the line counts no copies of several films, and a state an earlier build stored with a count of them draws the line without it (`the_move_shows_no_count_of_copies_left_behind`).
The line stays until an admin dismisses it (`account_move::dismiss_finished`), and a move still running is not dismissed; drawing the page writes nothing (`the_page_says_how_far_a_move_has_got_until_a_finished_one_is_dismissed`).
A move state that cannot be read draws no line and is logged at warn.

The page's tests reach no real host: they send the provider's and TMDB's requests to loopback servers through `Connections::send_to` (`connections.md`), and type the addresses of fake Jellyfin servers.

## Jellyfin webhook

`POST /ui/api/jellyfin/webhook/{secret}` takes events from Jellyfin's Webhook plugin (`UiService::webhook`).
It needs no session: the secret in its path protects it, and the route is the only one besides sign-in, setup and the static files that is open.
The Host check and the same-origin check run first, as on every `/ui` path; the plugin sends no `Origin` and no `Referer`, so it passes the second.
It answers 404 to any other method, before first-start setup is finished, without a Jellyfin client, when no secret (or an empty one) is stored under `jellyfin_sync::WEBHOOK_SECRET`, and when the path's secret is not the stored one.
`secrets_match` compares the two in constant time: it compares every byte position up to the longer of the two and folds the difference in length into the result, so the lengths are not compared first.
The body is read with `http::read_body` up to `MAX_FORM_BYTES`, and a longer one answers 413.
It must be JSON with the string fields `UserId` and `ItemId`, as the plugin's Generic destination sends with Send All Properties ticked, and other fields are ignored.
A body that is not such JSON, or whose ids are not Jellyfin ids (`jellyfin_sync::is_jellyfin_id`), answers 400 before Jellyfin is asked anything.
The plugin sends a User Data Saved event for every save Jellyfin makes, with the reason in `SaveReason`, and Jellyfin saves about every ten seconds of each stream with the reason `PlaybackProgress`.
An event whose `SaveReason` is exactly the string `PlaybackProgress` answers 204 without being applied or counted; any other value, or none, is handled as below.
Otherwise the route calls `jellyfin_sync::apply_event` (`jellyfin_sync.md`), which re-reads that user's item (or, on the user's first reading, the whole account), stores its state and runs the list rules after a reading that changed something, and answers 204.
Only an event that `apply_event` applied (`Ok(true)`) moves `AppState::jellyfin_events` on to the request's time, with `fetch_max`, so an event that finishes late never moves it back.
An unknown user or item (`Ok(false)`) and a failure, logged at warn, also answer 204 and leave it as it was, so the Jellyfin job's full read keeps its normal pace while events fail.
No line logged while a webhook request is handled holds its path, its secret or its body.

## Library page and posters

`pages/library.rs` serves `GET /ui/library?show=all|movies|shows|mine|leaving`.
Any other `show` value, or none, shows everything, and the filter link for the active choice carries `aria-current="true"`; `html::filter_row` draws the row, as it does My watchlist's.
The links read "All", "Films", "Shows", "On my list" and "Leaving", and the value `movies` keeps its name in the address.
A page with no title says why in a sentence of its own for its filter, with "Search" a link to `/ui/search` where a search is the next step: "The library is empty. Search for a film or show to add it to your list.", "The library holds no films. Search for a film to add it to your list.", "The library holds no shows. Search for a show to add it to your list.", "Nothing is on your list yet. Search for a film or show to add it." or "Nothing is leaving the library." (`Filter::empty`).
Such a page draws no view switch, since there is no list for "Grid" and "Rows" to switch, as My watchlist does under a filter that holds no title (`a_filter_that_holds_no_title_draws_no_view_switch`).
Every signed-in user sees every title and who lists it.
`model::load_library` reads the lists with `Store::list_snapshot`, so a failed read gives a 503 page ("The library could not be read. Try again.") and no card, never titles shown as on no list.
It reads the library for the signed-in user at the request's time, and reads each table it needs once, whatever the number of titles: the lists, the viewer's watch state (`Store::watch_of_user`), the torrent records, the title records, the fetch misses, the cached listings (`Store::load_all_infos`) and the users.
A library page of a few hundred titles therefore makes seven store reads, and no card makes one of its own.
The Finished titles page, which draws no card, reads the library without the watch state (`model::load_library_without_progress`), and the search page with nothing searched for reads it only for the notice of a list change its address carries, and draws the form with no notice when that read fails.
When the viewer's watch state cannot be read, `load_library` logs the failure at warn and reads the rest (`Library::progress_read` is then false): no card carries a progress line, the line under it or what orders it inside a group, My watchlist draws its titles in one list (below), and a title's page leaves out the viewer's line.
The page lists every title the library holds and every listed title, plus the items the library could not identify.
Those items are the torrents the debrid service lists whose record holds no title (rule 7 of the torrent-holds-files design), one item for each torrent, named as the listing names it; a record whose torrent the listing no longer shows is not an item.
The name is the one `identification::fallback_metadata` cleans from the listing; when cleaning leaves nothing but a generic word or nothing at all, an admin reads the raw name and a member reads "Unnamed item", never a release's or a file's own name (ruling 24 of the re-match design, `identification::names_by_a_cleaned_name`).
The items are sorted by name, then by hash.
An item whose every video file a person corrected to nothing (`model::is_set_aside`, rule 34 of the re-match design) is set aside (`CardStatus::SetAside`): its ribbon reads "Set aside" and its line "Set aside: someone said this is not a film or an episode"; any other item is "Unmatched".
The corrections are read only when there is an item, with `Store::try_all_corrections`, and a failed read is logged at warn and leaves every item "Unmatched".
For an admin an item's card carries its copy's address (`Card::copy`), so its name and poster link to the copy's page; a member's card carries none.
A title's copies are the counting torrents that hold it (`TorrentRecord::copy_of`), each with the quality of its own copy of the title, so the films of one set each show their own quality.
A title with no title record is named as one of its copies was identified, as the setup table does, and "Title not known yet" (`titles::UNKNOWN_TITLE`, which `model` uses) when there is nothing, never by its TMDB number.
The watchlist's left lines, the finished titles table and a title's page name such a title the same way.

`model::status_of` gives each title one status, the first rule that matches.
A title on no list is in a set DMM could not split, then in a set, then leaving, then not in the library.
It is in a set DMM could not split (`CardStatus::InAnUnsplitSet`) when a counting torrent in the account that holds it is one (`keeping::is_unsplit_set`, ruling 23 of the torrent-holds-files plan) and the title is not kept at the moment asked below (`keeping::stays_in_an_unsplit_set`), since the list rule never removes such a torrent.
Its card reads "In a set DMM could not split, so it stays" (`model::UNSPLIT_SET_LINE`), in place of "Leaving" and of another set that keeps it only while a title of that set is kept, and also when the library holds another copy of it, since the set serves it for good.
It is in a set (`CardStatus::InASet`) when a counting torrent in the account holds it and a title that is still kept when the title's own delay runs out, or now for a title with no leaving time (`keeping::stays_with`, rules 24 and 57 of the torrent-holds-files design), since the list rule removes no such torrent then.
This comes before "Leaving".
So a title in its delay whose set holds a listed title, or a title that left its last list later, says it stays and gives no day it will not leave on.
The films of a set that all left their lists together are each "Leaving" on their day, since nothing then keeps the set, and of two that left on different days, the earlier says it stays with the later.
A torrent that holds more than one title is "a set", and a show held as a season pack is one title, so no set keeps it.
A set whose files are placed counts for every title it holds while DMM still checks it (`Pending`), as the tree already serves them all (rule 6): a listed title it holds that has no settled copy and no search on record that found nothing is "Fetching", and a title that came along in it stays with it as with a set that is in.
A title that waits for the designated user is never in a set: it is being added to a list (below).
Its card reads "In a set with Quantum of Solace, so it stays" when the set holds exactly one kept title and the library knows its name, which the card carries (`Card::set_with`), and otherwise gives the set's size: "In a set of 24 films, so it stays", or "In a set of 3 titles, so it stays" when the set holds a show (`model::in_a_set_line`).
When several sets keep the title, a set that holds a title on a list or waiting for the designated user comes first, then the set whose kept titles are kept longest, then the order by hash, so the title it names is kept at least as long as any other that keeps this one.
The torrents in the account are indexed by the titles they hold once for the page (`keeping::TorrentsByTitle`).
A listed title with no available copy is, in this order:
"Cannot be fetched" (`CannotBeFetched`) when the library holds no copy of it and a run found it has no IMDB id (a mark, `FetchMiss::no_imdb_id`, on the movie's slot or any of the show's episodes, finding 34 of the follow-up), or when no slot of the title holds a miss or a mark, no counting copy of it, present or gone, gives an IMDB id, and its stored record says TMDB gives it none (`titles::says_no_imdb_id`, finding 49);
"Not found yet" (`NotFoundYet`) when a search missed (a fetch miss for the movie, or for any of the show's episodes);
"Waiting" (`Waiting`) when the library holds no copy of it, so DMM looks for it at its next run (finding 37 of the follow-up);
and "Fetching" (`Fetching`) when its copy is coming in or is not available.
Any other listed title is kept when a user keeps it forever, and listed otherwise, unless it is a show missing episodes (below).
`load_library` reads the fetch misses once: for each title, whether any slot holds a mark, and when the earliest slot a search missed is tried again (`fetch_pacing::next_try_at`).
It reads the title records it already reads for the cards for the second case of "Cannot be fetched", and writes nothing for it (`a_listed_title_whose_record_tmdb_gave_without_an_imdb_id_cannot_be_fetched`).
For a film, when that try falls on a later day than the page's, by the clock `short_date` writes (`model::on_a_later_day`), "Not found yet" carries it (`NotFoundYet { again }`); on the day itself, when the day cannot be told, or when the try was due before, it carries none.
A show's never carries one: the episode monitor goes on to a show's episodes no search has missed yet, which it can search sooner than any of its misses says, so only a film's one miss is its next search (fix round 1, P-I1).
A title in the library that is on no list, has no leaving time and is in no set is `Listed` with "Being added to a list".
That lasts until the next list maintenance gives the title to a user or starts it leaving.
A title that only came along in a set DMM fetched for another title goes on nobody's list (rule 27); it shows "Being added to a list" only after that other title has run out its delay and before the list rule removes the set, or while the listing does not show the set.
The torrent records and the cached listings are read without a failure signal: when a read fails, it logs an error and returns nothing.
When the records cannot be read, listed titles show as "Waiting" and a title on no list has no card; when the cached listings cannot be read, no torrent counts as in the account, so a listed title with a copy shows as "Fetching" and a title on no list is shown as if no set held it.
The viewer's watch state is read with a failure signal (`Store::watch_of_user`), which a row of theirs that does not decode sets off too, so a state that was not read is never taken for one with nothing watched.
Each copy has a standing (`model::CopyStanding`, from `model::copy_standing`; rules 7 and 8 of `docs/superpowers/specs/2026-12-12-watchlist-fetch-states-design.md`), which `load_library` keeps beside the copy.
A copy is available when it is checked (`Verified`), its torrent is among the cached listings, and the last listing the scan noted showed the torrent whole (`Unfinished::shown`, read from the fetch engine's memory, so the page asks the debrid service nothing).
A copy is on its way while its record is `Pending` or that listing showed its torrent unfinished.
A copy is lost when that listing showed the files of its torrent lost (`Torrent::lost`), whatever its record says.
A checked copy whose torrent is neither among the cached listings nor shown unfinished or lost is gone.
A lost copy counts for nothing in its title's state, as a gone one does (`CopyStanding::counts`): a listed title with no other copy reads "Waiting", "Not found yet" or "Cannot be fetched" as one with no copy does, one on no list reads "Not in the library" or its leaving date, and one with a copy that plays reads as ever (`a_title_whose_only_copy_is_lost_reads_as_one_with_no_copy`).
A title is available when one of its copies is, so a listed title whose only settled copy went back to unfinished at the debrid service is "Fetching" (`a_settled_copy_the_last_listing_shows_unfinished_is_not_available`).
It is a copy to watch again once the debrid service has all of it.
`observe` replaces it if it stays stuck for `STALL_TIMEOUT_SECS`, or at its next pass if the debrid service reports it dead (`acquire.md`).
A copy `observe` leaves in place, because its title has no IMDB id or first-start setup is not finished, keeps its title at "Fetching" for as long as it stays.
After a restart, a torrent whose stuck time was restored from the database counts as unfinished until the scan notes its first listing, which is how it stood when DMM last looked (`a_settled_copy_whose_stuck_time_was_restored_is_not_available`).
A settled copy whose torrent was unfinished but moving when DMM stopped has no stored time, so after a restart it reads as one to watch until the scan notes its first listing, at most one scan interval.
A suspect empty listing is not noted, so the listing before it still decides.

A listed show with an available copy can still miss episodes (rules 10 to 15 of the watchlist-fetch-states design).
`load_library` reads the episode plans once (`Store::all_episode_plans`), and keeps the misses of each show by episode (`store::episode_of_slot`), leaving out a mark of no IMDB id, which counts for the whole show.
`model::episode_states` gives each episode no available copy supplies a state when the show's plan names it or a copy of it is on its way.
The episode monitor plans no episode a lost copy holds while the copy is in the account, so `load_library` adds to the plan those of its episodes that the monitor would fetch without it (`model::episodes_fetched_again`): no special, and none that every lister has watched unless one keeps the show forever (`a_shows_card_names_the_wanted_episodes_only_a_lost_copy_holds`).
The plays are read for that only for a listed show with both a lost copy and one that plays.
The state is the first that fits: "Cannot be fetched" when the plan names it and the show has no IMDB id, by a mark on one of its slots or by its record as for any title; "Not found yet" when the plan names it and its slot holds a miss; "Fetching" when a copy of it is on its way; "Waiting" when the plan names it.
The episodes a copy supplies are its `TitleCopy::provides`, the episodes the scan placed its files on through `vfs::parse_se_all`, which the library's tree serves too, so a card never names as missing an episode the library holds.
A show with no available copy has the title's state, as above, and so does a show with an available copy whose episodes DMM could not read, since that copy may hold the very episodes the plan names (`a_listed_shows_card_names_the_episodes_it_is_missing`).
A show with no stored plan can still miss an episode that is on its way.
`Card::missing` holds the episodes by state, in the order "Cannot be fetched", "Not found yet", "Fetching", "Waiting" (`model::FetchState`), and the card's status is the first one's, in place of "Kept" or of no ribbon.
That "Not found yet" names no day, as no show's does.
`Card::states` gives the states of the missing episodes, or else the title's own state when it has one.
A `Verified` copy that `observe` leaves in place, because its title has no IMDB id, is on its way for as long as it is unfinished, so the episodes only it holds read "Fetching" for that long.
`model::reason_text` writes the sentence for each status, and the first name in a card's `lister_names` is the viewer's when they list the title.
It is the one line of a card that names who lists the title, so a title that is kept, waits, is being fetched, is not found yet or cannot be fetched says whose list it is on too (finding 4 of the audit).
The viewer's list reads "On your list", "On your list and Jo's" with one other, and "On your list and on James's and Jo's" with two or more, so the line parses with any number of others; without the viewer it reads "On Jo's list", "On James's and Jo's lists" or "On Alex's, James's and Jo's lists" (finding 39 of the follow-up).
What follows the names comes from `model::listed_state_words`, which adds the words of "kept forever" to those of the four states `FetchState::words` holds, the one place they are written, and adds what follows them:
"On your list and on James's and Jo's, kept forever";
"On your list, waiting to be fetched";
"On your list and Jo's, being fetched" (the title does not fetch, so the line says "being fetched", and the ribbon says "Fetching", DMM at work);
"On Jo's list, not found yet. DMM looks again on 7 Dec." for a film whose next search falls on a later day, and "On Jo's list, not found yet. DMM keeps looking." for any other film and for every show;
and "On your list, cannot be fetched: its details are incomplete".
With no name to give, the line is those words alone, with a capital: "Cannot be fetched: its details are incomplete".
A show missing episodes says them in place of those words (`model::missing_words`): the episodes of each state in the order of `Card::missing`, up to three by their codes and beyond that by their number, then the state's words, and "DMM keeps looking." at the end when one is not found yet.
The reason an episode cannot be fetched is not in its group: it ends the line as a sentence of its own that names the show, "The show's details are incomplete."
A show never ends with both sentences, since its mark holds back every episode its plan names, so none of them is "not found yet".
So its line reads "On your list, S02E01 not found yet, S02E02 waiting to be fetched. DMM keeps looking.", "On your list, S02E01 cannot be fetched, S02E02 being fetched. The show's details are incomplete." or "On Jo's list, 5 episodes waiting to be fetched", and a title's page says the same under the name.
A title is kept when any of its listers keeps it, so a kept title the viewer lists and does not keep says whose keep it is after the lists, "On your list and Jo's, kept forever by Jo" or "On your list and on James's and Jo's, kept forever by James and Jo", and its line does not read as the viewer's own mark above their "Keep forever" (`model::card_reason`, from `Card::keeper_names`, the other keepers by name, read from the same list snapshot; round 1 of task 9, W-M3).
Where the viewer keeps the title, whoever else does, or does not list it, the words are as above.
On My watchlist, where every title is the viewer's, a card's line never says "your list" (`model::own_list_line`, finding 39 of the follow-up).
It names only the others who list the title: "Also on Jo's list", "Also on James's and Jo's lists".
A title with a state says the state first, with a capital, then the others after a comma, "Kept forever, also on Jo's list".
A show missing episodes says them first in the same way: "S02E01 not found yet, S02E02 being fetched. DMM keeps looking. Also on Jo's list." and "S02E01 cannot be fetched. The show's details are incomplete. Also on Jo's list."
After words that end in a full stop, or that hold a colon, after which "also" would read as said of what follows it, the others are a sentence of their own: "Not found yet. DMM looks again on 7 Dec. Also on Jo's list." and "Cannot be fetched: its details are incomplete. Also on Jo's list." (round 1 of task 9, W-I1).
A kept title the viewer does not keep says whose keep it is after the others: "Also on Jo's list, where it is kept forever" with one other, "Also on James's and Jo's lists, kept forever by Jo", and "… kept forever by both" when the two others both keep it.
A plain listed title nobody else lists has no such line.
`Card::on_own_list` makes a card so: it takes the viewer, who leads `lister_names`, out of them, and gives the card that line, an empty reason when there is none, which `html::title_list` then does not draw.
The card tells "Waiting" from "Fetching" by whether the library holds a copy (`TitleFacts::in_library`), with no read of its own.
A copy whose torrent has left the account (`CopyStanding::Gone`) counts for nothing there, so a title whose only copies have left reads as one with no copy, and its page does not list them under "What the library holds" (rule 8 of the fetch-states design).
The title's page counts its copies through the same standing (`title::held_copies`), so such a page checks what could be fetched as for a title with no copy, and reads the stored details once, with the library (`Library::in_details`).
A copy `observe` has just settled reads as gone until identification stores its details: for the rest of that tick, or longer while the lookup of its file list fails or TMDB is failing, its card reads "Waiting" and its title's page leaves the copy out.
Nothing acts on that state: the standing is read by the pages alone.
For a show's missing episodes, a copy on its way whose files name no episode supplies the episode it was fetched for, through `tasks::supplied_episodes`, the code the monitor and the title's page use; a special (season 0) on a copy on its way is left out with `is_regular_episode`, as the monitor leaves it out.
The card's best copy is the first in `selection::CopyOrder` (`selection.md`), before any whose torrent has left the account or whose files are lost: for a film the copy the library plays, and for a show the one the planners rank best (`a_card_names_the_copy_the_library_plays`).
Its quality is worded as the record has it.
`Library` reads the order once for its page (`Library::copy_order`), and a title's page lists its copies by it.
`short_date` writes a date such as "3 Dec" in the server's local time.

`html::title_list` draws the cards for this page and the pages that follow, and `html::view_switch` draws the two view buttons.
The buttons are in the page with the `hidden` attribute, and `app.js` shows them, so a browser without the script has no buttons that do nothing.
A card whose poster is not a poster file (`model::is_poster_file`) shows the plain block, whatever built the card.
One container holds both views of a list, and `app.js` switches every such container on the page between the classes `grid` and `rows`, so the one switch changes each group of My watchlist.
The choice is kept in this browser under `dmm-view` in `localStorage`, every access guarded, and the grid is the default.
A card shows the poster with a status ribbon, the name and year, the reason, the quality of the best copy, and the initials of the users who list it; on My watchlist the initials are the others' alone.
The grid shows the reason, small and dimmed as in the rows, since it names who lists the title, and leaves the quality to the rows.
In the rows the small poster starts at the top of the row's text (`align-items: start`), however many lines the text has.
A card with no reason, a plain title on My watchlist that nobody else lists, goes from the lines under its name to its buttons, which keep their own space above them.
The initials repeat the names at a glance: each is a letter in a circle with no `title`, in a line marked `aria-hidden="true"`, so a screen reader reads the names once, in the reason.
A ribbon takes its state's colour, the same everywhere: "Kept" the good colour, "Leaving 3 Dec" the caution colour, "Not found yet" and "Cannot be fetched" the problem colour, since both say that a listed title has no copy and DMM is not getting one, and "Fetching" the accent, while "Waiting", "In a set", "Unmatched", "Set aside" and "Not in the library" state a plain fact and are neutral.
A title in a set DMM could not split carries "In a set" too.
The poster of a title the viewer lists has a one-pixel outline in the accent, two pixels off the poster so that a band of the page lies between them, in the library and the search results; My watchlist, whose page is a `.watchlist`, draws none, since every card there is the viewer's.
It is half as wide as the focus ring, so a poster is not taken for the thing that has the focus, and the name stands 0.75 rem below the poster, so its focus ring keeps at least 0.25 rem, a step of the spacing scale, from the outline.
A card of a title the viewer lists has two more lines, straight under the name: the viewer's progress (`Card::progress`, below), and then, for a show, where the viewer stopped or what is coming (`Card::coming`, from `model::coming_line`).
A card of a title the viewer does not list has neither, so a card never shows anyone else's progress, and neither has any card when the viewer's watch state was not read.
A card's name links to the title's page (`html::title_path`); an unmatched or set-aside item's name links to its copy's page on an admin's card and is plain text on a member's.
The link holds the name and the year, so the year wraps with the name inside the link when the name fills its line (finding 41 of the follow-up).
The poster is the target that opens the title, so the link is inline, as high and as wide as its words, and the focus ring and the pointer follow the name (round 1 of task 10, C-M1): neither the link nor the heading (`.titles .name`) has a least height.
The heading keeps a quarter rem under it, and the progress line under it adds none, so the space under a name is the same whether the name runs to one line or more; an unmatched item's name is set the same way, and the names of one row of the grid start on one line.
Every card whose name is a link has its poster as a link to the same page (`every_card_whose_name_is_a_link_has_its_poster_link_to_the_same_page`), at least 9 rem wide in the grid, 144 by 216 pixels, and 3 rem in the rows, 48 by 72.
The poster links there too, with `tabindex="-1"` and `aria-hidden="true"`, so a keyboard and a screen reader meet one link per card, the name's; an unmatched item's poster on a member's card is no link.
A page can add lines of its own under the reason (`Card::notes`), as the watchlist does.

The progress line comes from `model::progress`, which gives a title's line and the group of My watchlist it is in (`model::Stage`) from the same facts, so the two never disagree; `model::progress_text` is its line alone.
A movie is "Watched", "Partway through" or "Not started".
For a show it is "12 of 32 watched", out of the regular episodes the title record says have aired (`aired_episode_count`), so a season TMDB lists that has not aired yet is not counted.
A record with no aired count counts out of its episode count, every regular episode TMDB lists.
It is "12 watched" when the record has neither count, or a count of zero, and "Not started" when no regular episode is watched; specials are not counted.
A show with no regular episode watched but one stopped partway through, which `TitleWatch::watched` does not count, is under way, as a film stopped partway is, and reads where the viewer stopped, "Partway through S01E01" (`model::stopped_text`, below; round 1 of task 9, W-M2); a special stopped partway does not count.
A show is never counted out of fewer episodes than the user has watched: a watched episode has aired, though a record fetched days ago may not know it yet, so a user who has watched nine episodes of a show whose record says eight have aired reads "9 of 9 watched".
The pages read the stored record without fetching it, so a record from an older build counts as that build did until it is fetched again: when the title's page is opened, or at the next daily refresh, which fetches such a record however young it is (`titles.md`).
The line is the first thing under the name, in the text colour, where the reason, the quality, the line under it and a page's notes are dimmed (`.progress` in `app.css`), and it shows in the grid as in the rows.
It says no percentage and has no bar, and no page adds the lines up across titles.

The line under the progress depends on the card's group (`model::coming_line`, finding 40 of the follow-up).
A show the viewer is partway through, under "Continue watching", running or ended, says where they stopped, from their watch state (`model::stopped_text`): "Partway through S01E07" when the episode they played last has a resume position, and "Last watched S01E06" when they watched it to the end.
The episode played last is the one with the latest `last_played_at`; one with a time counts as played after any with none, and among episodes with no time, or played at one time, it is the one with the highest season and episode.
Specials are left out, as the progress line leaves them out.
A show with nothing finished already says where the viewer stopped in its progress line, so its card has no second line.
Every other show says what is coming, so a show the viewer is up to date with or has not started keeps that line, and a film partway through says so in its progress line alone.
What is coming comes from `model::coming_text`, in the words of the lines under a title's name on its page: for a running show whose record can tell which season is coming (`model::season_coming`), "Season 2 coming on 14 Jan 2027", "Season 2 starts today" or "Season 2 coming soon", and otherwise its next episode and its day (`model::next_episode_text`), "S01E05 airs on 30 Nov 2026" or "S01E05 airs today".
A film, a show TMDB says has ended, and a show whose record names nothing still to come have no such line.
The line reads the same on every page that draws the card with the viewer's progress, My watchlist, the library and the search results; a title's page keeps its own next-episode line (below).
A card for a title carries small forms that change the signed-in user's own list: "Add to my list" for a title they do not list, else "Keep forever" or "Stop keeping", and "Remove".
Their buttons are plain, so a page of cards has no filled button of its own, and they stand 0.5 rem apart, wrapping into a second row on a narrow card.
Each form posts to one of the list routes with hidden `media_type`, `tmdb_id` and `back` fields, and none sends a `user_id`.
An unmatched item has no title to list, and no form.
The way back is the path `title_list` is given, kept only when `http::safe_back` accepts it, with any fragment it held left off; the container carries it as `data-back` too.
Each card of a title has an id made from the title's key by `http::card_id`, the one function that knows its shape: `card-`, the title's media code, `m` or `s`, a hyphen and the TMDB id, as `card-m-27205` (finding 42 of the follow-up).
It is lowercase letters, digits and hyphens and starts with a letter, so it needs no escaping in an address, an attribute or a selector; an unmatched item's card has none.
Each of a card's forms sends that id as the fragment of its way back, `/ui/library?show=mine#card-m-27205`, so the change comes back to the card it was made from.
`title_list` also takes the notice of a change (`html::TitleNotice`) and draws it in the first card of its title, after the card's buttons (below, under "Watchlist page and list routes").
In that card the notice carries the id (`Notice::markup`), and neither the card nor its text has one, so the browser lands on the notice (round 2 of task 10); every other card keeps the id on the card, which is where task 12's "More results" lands, and a notice under a page's heading has none.
The notice's scroll margin is the window's height less 14 rem, `calc(100svh - 14rem)` after `calc(100vh - 14rem)` for a browser that does not know `svh`, so the notice stands 14 rem above the window's bottom with as much of its card above it as fits.
14 rem is the room the tallest notice a card can carry needs in the narrowest card: the household's longest name and "was already kept forever, so nothing changed." in a card 9 rem wide measured 220 pixels in all four projects (`cards.spec.js`), 4 pixels under the room.
A notice after a longer name runs its last lines below the window, while its start, which names the title, stays in view.
In the suite, a desktop's window of 800 pixels shows the whole card above its notice, the iphone's shows all but the top 19 pixels of the poster, and a window 560 pixels high shows the name, the lines, the buttons and the notice.
On a window no higher than 30 rem (`@media (max-height: 30rem)`), such as a phone held sideways, the room is 6 rem, in the same two declarations, since 14 rem left the card's name above the window: at 740 by 340 the notice landed 116 pixels down with the name at -75, and now lands 244 pixels down, 96 above the window's bottom, with the name at 53 to 65 and the buttons above the notice, in all four projects (carried over from task 10's last review).
It is the one scroll margin off the spacing scale, in either room; `the_stylesheet_spaces_by_one_scale` pins both pairs exactly.
The landing also moves the keyboard's starting point to the notice, so the next Tab goes to the next card's name.

`GET /ui/posters/{size}/{file}` needs a session.
`size` is `w185` or `w342`, and `file` is letters, digits, `_` and `-` followed by `.jpg` or `.png`; anything else answers 400 without a request.
The route serves from an in-memory cache of at most 64 MiB, dropping the least recently used images first, and on a miss fetches through `TmdbClient::poster`.
A success carries the content type of the extension and `Cache-Control: private, max-age=31536000, immutable`.
A failed fetch, or an image over the size limit, answers 404, is not cached, and puts nothing about the upstream error in the response.
The image tag carries `loading="lazy"`, the title as `alt`, and a width and height.
A title with no poster, or whose image fails to load, shows a plain block with its name; `app.js` handles the failure, with no inline handler.
An image that failed before the script ran is one that is `complete`, has a `currentSrc` and has no width; a lazy image the page has not asked for yet is not `complete` in Chromium, Firefox or WebKit (the first two give it no `currentSrc`, WebKit gives it one), so it is never hidden.

## Watchlist page and list routes

`pages/watchlist.rs` serves `GET /ui/watchlist?show=fetching|waiting|not-found|cannot-fetch`, whose `show` names a filter and is optional, and the three routes that change a list.

| Route | What it does |
|---|---|
| `POST /ui/list/add` | Puts the title on the list as added in the UI (`EntryOrigin::Ui`). |
| `POST /ui/list/remove` | Takes the title off the list (`ListChange::Remove` with `LeftReason::Removed`). |
| `POST /ui/list/keep` | Marks the entry "keep forever" with `keep=1` and clears the mark with `keep=0` (`ListChange::SetKeep`). |

Each takes `media_type` (`m` or `s`) and `tmdb_id`, read with `Form::title`, an optional `user_id` and an optional `back`.
A title the form gets wrong, or a `keep` other than `0` or `1` on the keep route, answers 400.
`user_id` names whose list changes, and the signed-in user is the default.
A user who is not an admin and names anyone else gets 403, judged from the user record read for the request, so an admin who is demoted loses this at once.
An admin may name any user who exists, and a user id that names nobody answers 404 with "That user no longer exists."
The named user is read as the users page reads one (`users::find`), so a record that is there and cannot be read is no user who is gone: it answers 500 with "That user's record could not be read, so nothing was changed.", and `users::find` logs it at warn by the user's id alone (task 13 of the follow-up fixes).
None of these refusals changes anything.
The page of each refusal links back as one for a form that cannot be read does (`watchlist::way_back`): to `back` when `safe_back` accepts it, "Back to the page you came from.", and otherwise to the watchlist, "Go to your watchlist.", so a refusal under a filter leads back to that filter (`a_refused_list_change_leads_back_to_the_page_it_came_from`).
The buttons on the library and the watchlist send no `user_id`, so they act on the signed-in user's own list.
The controls on a title's page send the `user_id` of the entry they change (below).
A change that succeeds redirects to `back` when `safe_back` accepts it, and to `/ui/watchlist` otherwise.
`safe_back` holds the part of a way back before any `#` to the rules of a path inside the pages, and keeps a fragment after it only when it is a card's id: `http::is_card_id` takes exactly what `card_id` writes, by writing the TMDB id the fragment ends with back for either kind of title and comparing, so a leading zero, a sign, another kind or anything around the id fails (finding 42 of the follow-up).
Any other fragment is dropped and the rest of the way back kept, so `/ui/library#top` leads to `/ui/library`.
Beside the way back its address carries what the change did (finding 33), in `did`, the title, in `title` (`m.<id>` or `s.<id>`, as `http::title_value` writes it), and, for another user's list, whose, in `user`, put on the way back's query by `http::with_fields` in place of any it held, so the notice travels beside the way back and can name only a title, one of a fixed set of things done, and a list.
`with_fields` keeps the fragment at the end, so a change made from a card redirects to an address such as `/ui/library?did=kept&title=s.1396#card-s-1396`, and the browser lands on the card, with the script and without it.
The redirect of a change that says nothing of itself, and the link of a refused one, add `card=1` to a way back to the Search page that keeps a card's fragment (`search::at_card`), since the server never sees the fragment; only that page reads the field, and it then leaves its box unfocused.
"Put back" on My watchlist sends the id of the card its title will have there, `/ui/watchlist#card-m-27205`.
Each page a list can be changed on, the library, My watchlist, the search page, a collection's page and a title's page, then draws one notice (`watchlist::list_notice`, drawn with `html::Notice`), from the library the page has loaded (`model::Library`).
`list_notice` gives the notice with the title it is about (`html::TitleNotice`), and `html::place_notice` decides where a page with cards draws it, from the cards it draws (finding 42 of the follow-up).
When the page draws a card of that title, the notice is drawn in the card, after its buttons, and nowhere else, and the browser lands on the notice by the fragment, near the bottom of the window with the card above it.
When it does not, because the change took the card out of the view, as a removal does on My watchlist or on the library's "On my list", or an add on its "Leaving", the notice stands under the page's heading, and the browser stays at the top, since the fragment names nothing on the page.
A page never draws the notice twice: `place_notice` gives it to the heading or to a card, and `title_list` draws it in the first card of its title only.
The search page with nothing searched for has no cards, so its notice stands under the heading; a title's page has no cards either, so its notice keeps its place under the title's name, and its forms' way back names no card.
The notice names the title as its card does (`Library::name_of`): by its record's name, or else by the name its identified copy was given, and "The title" when neither gives one (fix round 2 of task 7, NB-I1).
A title added at the debrid service, or one a person started watching, is on a list with no record until its details are read, which can take a day or as long as TMDB cannot be reached, and its notice is drawn all the same.
The list is named by a lookup of the user, "your list" when the address names none or the viewer.
The notice is drawn only when the lists the page loaded with `Store::list_snapshot` agree with it (fix round 1 of task 7, N-I1), so a link sent to someone, a reload or the back button cannot say a title is on a list it has left or is kept when it is not.
"Is off" also needs the left record the removal wrote for that user and title, and "is not on" a title the library knows, by a card or a record, so a key made up by hand draws nothing.
A `user` that is not shaped as a user's id (`users::is_user_id`) or names no user, a read that fails, and a `did` or a `title` the pages do not know draw nothing.
The notice is in the good colour when the change was made, and plain when it found nothing to change:

| `did` | Notice | Drawn while the user's entry for the title |
|---|---|---|
| `added` | "Northern Lights is on your list." (good) | is there |
| `back` | "Northern Lights is back on your list.", for a title that had left the list (good) | is there |
| `removed` | "Northern Lights is off your list." (good) | is not there, and the user's left record of the title says it was removed |
| `kept` | "Northern Lights is kept forever." (good) | is there and kept forever |
| `unkept` | "Northern Lights is no longer kept forever." (good) | is there and not kept forever |
| `had` | "Northern Lights was already on your list, so nothing changed." (plain) | is there |
| `absent` | "Northern Lights is not on your list, so nothing changed.", for a removal or a keep of a title not on it (plain) | is not there, and the library knows the title |
| `already-kept` | "Northern Lights was already kept forever, so nothing changed." (plain) | is there and kept forever |
| `not-kept` | "Northern Lights was not kept forever, so nothing changed." (plain) | is there and not kept forever |

An admin's change of Jo's list reads "Jo's list" in place of "your list", and its keeps end "kept forever on Jo's list".
The route decides which it was under `users::user_changes_guard`, the lock the change is made under, from the lists read with `Store::list_snapshot`: an add from the snapshot it already reads there, whose left records tell `back` from `added`, and a removal or a keep from one read just before it.
When a removal's or a keep's read fails, the change is still made and the way back carries no notice; what the route writes, and what a refusal says, are as before.
A store failure answers 500 with "The change could not be saved. Try again.", and the store's own text goes to the log at warn.

Every change goes through `Store::apply_list_changes`, which keeps the leaving table and the left records right (`store.md`).
Removing a title's last entry starts it leaving, and an add stops it leaving and drops the user's left record for it.
Removing or keeping a title that is not on the list changes nothing.

The add fetches the title's details with `titles::ensure_title_within` first, which waits for TMDB no longer than the page's bound, `pages::TMDB_WAIT` (15 seconds, finding 47 of the follow-up), and then returns what a failed read returns: the stored record, such as a search's, from which the add goes on, or nothing.
When that returns nothing, it answers 404 with "That title could not be found, or its details could not be read. Try again." and adds nothing, since `ensure_title_within` cannot tell a title TMDB does not know from a TMDB outage or from a TMDB that did not answer in time.
It then holds `users::user_changes_guard` while it reads the user's watch state and writes the entry.
Under that lock it first looks the user up again, as a collection's button does, since an admin can remove them while TMDB is read: the add then answers 404 with "That user no longer exists." and writes nothing (`watchlist::lock_to_add`, `an_add_for_a_user_removed_meanwhile_writes_nothing`).
The watch state is read with `Store::try_get_watch`; when it cannot be read, the add answers 503 with "The library could not be read. Try again.", logs the failure at warn, and adds nothing.
No TMDB request is made under the lock, and the add cannot fall between a Jellyfin link's judging of the user's entries and its write (`users::link_jellyfin_with_reading` holds the same lock for both): an entry added before the link is judged against the history with the user's others, and an add after it reads the watch state the link wrote.
The entry counts watching from the moment of the add when `watchlist::counts_as_finished` judges the title finished from the record `ensure_title_within` returned.
That is a played movie, a show the record judges done, or a show the user has watched a regular episode of whose record has no status or no episode count.
The next list maintenance therefore leaves a title the user has finished and adds again to watch it again.
A title already on the list changes nothing: the entry keeps its first `added_at`, its mark and its `counts_from`, and the title's fetch misses stay.
A new entry clears the title's fetch misses (`Store::clear_fetch_misses_for`) and wakes the reconcile job and the episode monitor through `AppState::reconcile_nudge`, so the fetch starts without waiting for the next interval.
Once the write has begun, both are done even when the browser goes away (`watchlist::write_adds`).
A collection's button adds several films in one write, with the same entries (`watchlist::add_films`, under "A collection's page" below).

"Stop keeping" sends `SetKeep` and nothing else, and is never refused for a finished title.
The entry is then under the normal rules again.
For a title its user has already finished, the entry comes off as finished, a movie's at the next list maintenance and a show's at the next episode check, and the title starts leaving if nobody else lists it.
Beforehand the title is under "Watched", where a kept card says "Kept forever", or "It stays because it is kept forever." while its line gives another state; afterwards the page shows the title among those that left, with "Put back".
"Remove" asks for no confirmation: the title then shows as leaving with its date, and "Put back" undoes it until the removal delay is over.

The page shows the signed-in user's entries with the view switch and the number of titles, in four groups, each under a heading of its own (`section.group` with an `h2`) and drawn in that order: "Continue watching", "Up to date", "Not started" and "Watched" (`model::Stage::IN_ORDER`).
When a title of the list is in a state that keeps the user from watching it, a row of filters takes the place of the number (rules 16 to 22 of the watchlist-fetch-states design, below).
What a person picks up next comes first, so the shows with an episode coming stand before the titles not started, which in a household are the long backlog (finding 16 of the follow-up).
A group with no entry in it is not drawn, and each group's cards are a title list of their own, in the group's own order (`model::in_group_order`), by what the card carries for it (`Card::group_order`, from the library's one read of each table):

| Group | First | Read from |
|---|---|---|
| Continue watching | the title played most recently | the latest `last_played_at` of the user's items of it (`TitleWatch::last_activity`) |
| Up to date | the show whose next episode or season airs soonest | the day of the record's next episode, while it is today or later, which is the day the card's line names (`model::next_air_day`) |
| Not started | the title put on the list most recently | the user's entry's `added_at` |
| Watched | the title played most recently | as under "Continue watching" |

A title with nothing to order it by comes after those with something, and those and ties are in the library's order, by name without regard to case, then by year.
A card's group comes from the same call as its progress line (`model::progress`), so the two always agree:

| Group | A film | A show |
|---|---|---|
| Continue watching | partway through | some regular episodes watched and fewer than its count ("3 of 10 watched"), some watched when its record has no count ("3 watched"), or none watched and one stopped partway ("Partway through S01E01") |
| Up to date | | every episode of its count watched ("10 of 10 watched"), not ended by TMDB's status |
| Not started | nothing watched | no regular episode watched or stopped partway |
| Watched | watched | every episode of its count watched, ended by TMDB's status |

The count is the aired count, else the episode count, as the progress line counts.
A show TMDB lists as planned, or whose record has no status, is not known to have ended, so it is up to date when every aired episode is watched.
A show whose record has an episode count but no aired count is under "Continue watching" while fewer than that count are watched; once every episode TMDB lists is watched, every aired one is too, so it is up to date or watched.
A title that waits for DMM's next run, is being fetched, has not been found or cannot be fetched is in the group its progress gives, with its ribbon: with nothing of it watched, under "Not started".
A watched title stays on its list while its user keeps it, or while its entry counts plays from a later time (`counts_from`), as one made at setup for a title already finished does.
A title just finished is under "Watched" too, until the next list maintenance takes a film off, or the next episode check a show (`watchlist::show_finished`, over the episodes TMDB's air dates say have aired).
That includes an ended show whose record lists more episodes than have aired, under "Watched" once every aired episode is watched; a check that cannot read every season's air dates takes no show off, so such a show waits for one that can.
On this page a card whose progress line is the words of its group's heading has no progress line, since the heading says it: every card under "Not started", and a film under "Watched".
The library and the search results, which have no such headings, keep the line.
A kept card under "Watched", and no other, adds the note "It stays because it is kept forever.", unless its own line already says "Kept forever": the note is there for a card whose line gives another state, such as one the library has no copy of ready, which waits to be fetched (round 1 of task 9, W-M4).
The note follows the card's group, which counts every play, and not the rules that take a finished entry off once the mark is cleared, which count only the plays since `counts_from`, and for a film the user did not start, since it was added (`watchlist::movie_entry_finished`, `watchlist::show_finished`), so it can show on an entry those rules would keep, such as one added again to watch again.
A card on this page says nothing of when or how the entry was added; the title's page says it under "Who lists it" (below).
Every card here is the user's own, so it names only the others who list its title and draws their initials alone (`Card::on_own_list`, above).
The page takes the user's watch state and the title records from the one read `model::load_library` makes, and reads nothing for each card.
When the user's watch state cannot be read, the page draws no groups: under the count, or the filters, and the view switch it says "Your progress could not be read just now." and draws every entry in one list, in the library's order, by name, with no progress line, no line under it and no note.
A list with no entries says "Nothing is on your list yet. Search for a film or show to add it.", with "Search" a link to `/ui/search`.

The filters are links in `nav.filters`, drawn by `html::filter_row`, which draws the Library page's too, and the address names the chosen one: `GET /ui/watchlist?show=fetching|waiting|not-found|cannot-fetch` (`watchlist::Show`).
Any other `show` value, or none, shows the whole list, and the link for the chosen filter carries `aria-current="true"`.
They stand under the heading and under a notice when there is one, in this order: "All", which leads to `/ui/watchlist`, then "Fetching", "Waiting", "Not found yet" and "Cannot be fetched".
Each says how many titles of the list it holds after its name, as plain text inside the link: "Fetching 2".
A title is under a state's filter when that state is one of `Card::states`, so a show with one episode not found yet and another waiting is counted and drawn under both, and the counts can add up to more than "All".
A state's filter is drawn when a title of the list is in that state, or when the address names it; when the row would hold "All" alone it is not drawn, and the number of titles stands in its place.
Under a filter the page draws the cards it holds as one list with no group heading and leaves out "Left your list in the last 7 days".
When that section would hold a title on the whole list, the filtered page ends with a line that counts them and links to the whole list, where "Put back" is: "1 title left your list in the last 7 days. Show the whole list." or "2 titles left …".
When the filter holds no title, the count joins the filter's own sentence in one paragraph with one link: "Nothing on your list is waiting to be fetched. 1 title left your list in the last 7 days. Show the whole list." (`Show::empty`).
The count comes from `left_records`, which also chooses the section's titles, so the two agree, and it reads nothing the whole list does not read.
The cards keep the order they have on the whole page, the groups in their order and each in its own, and keep the progress line a group's heading would have said, since no heading says it.
When the watch state cannot be read, a filter narrows the one list, under the same sentence.
Each card's buttons come back to the filter, `/ui/watchlist?show=waiting#card-m-27205`, so a change made under a filter returns to it; when the change took the card out of the filter, its notice stands under the heading, above the row.
A chosen filter that holds no title is still drawn, with its count of 0, the page draws no view switch, since there is no list for it to switch, and it says why, then links to the whole list with "Show the whole list.": "Nothing on your list is being fetched.", "Nothing on your list is waiting to be fetched.", "DMM has found everything on your list that it searched for." or "Nothing on your list has incomplete details." (`Show::empty`).
The filters' names are the four states' names, which the ribbon uses too, written once in `FetchState::label`.
The counts and the cards come from the library the page has already read, so drawing a filter asks TMDB and the debrid service nothing.

Below the groups, "Left your list in the last 7 days" lists the user's left records from the last seven days, newest first.
The title's name is in the text colour and the strong weight, and the rest of the line is dimmed, so the name reads as a name before the sentence that follows it.
Each line names the title, says "You removed it on 20 Nov." or "You finished it on 20 Nov.", and ends with what happens to the title now:

| The title now | The line ends | "Put back" |
|---|---|---|
| Another user lists it | "It stays, because it is on Alex's list." | no |
| On no list, with a leaving time | "It is on no list and leaves on 3 Dec." | yes |
| On no list, kept by its set (rule 57, ruling 28 of the plan) | "It is on no list, but stays: it is part of a set with Quantum of Solace, and leaves when the set does.", or, when the set holds several kept titles or the kept one's name is not known, "It is on no list, but stays: it is part of a set of 24 films, and leaves when the set does." (`model::in_a_set_sentence`); dedup and the upgrade engine can remove the set before its kept titles leave their lists, once each has a copy at least as good in another torrent | no |
| On no list, in a set DMM could not split (ruling 23 of the plan) | "It is on no list, but stays: its copy is in a set whose other films DMM could not tell apart, and DMM never removes such a set." (`model::UNSPLIT_SET_SENTENCE`) | no |
| Neither listed nor in the library | "It is no longer in the library." | yes |
| In the library on no list, with no leaving time yet | "It is on no list." | yes |

"Put back" posts to `/ui/list/add` with `back=/ui/watchlist`, so it is an add like any other.
It cancels the leaving time, or fetches again a title that has gone, and a title the user finished counts watching from then.
The page reads the lists once, through `model::load_library`, and a failed read answers 503 with "The library could not be read. Try again." and no entry.
Dates are written with `short_date`.

## A title's page

`pages/title.rs` serves `GET /ui/title/{m|s}/{id}` and `GET /ui/title/{m|s}/{id}/availability`, and hands an admin's `POST …/pick`, `…/never` and `…/allow` to `pages/releases.rs` (below).
The type and the id are read as `Form::title` reads them, and any path under `/ui/title/` other than these and a member's change (`…/change`, `…/started`) answers 404.
The page answers 404 when `titles::ensure_title_for_page` returns nothing and the library neither holds nor lists the title.
`ensure_title_for_page` waits for TMDB no longer than the page's bound, `pages::TMDB_WAIT` (15 seconds, finding 47 of the follow-up), and then returns what a failed read returns, the stored record or nothing.
So a page whose read of TMDB fails or runs out is drawn from the stored record, as a search's stub gives a title opened from the search its name, year, poster and overview, or from the title's card, and a title with neither answers 404, as one TMDB does not know does.
A title the library holds or a list names is shown without a title record, named as the library page names it.
When the lists cannot be read, the page answers 503 with "The library could not be read. Try again."
It shows the poster, the name and year, whether the title is a movie or a show, how far the viewer has got, the library card's reason as its status, in the same words, "On your list and on James's and Jo's" among them, and the overview.
The markup gives the name first, then the poster, then the lines about the title (`div.about`) with the add button last among them, then the overview and the trailer (`div.more`), and a grid of named areas places them, so the screen shows them in the order a keyboard meets them.
The overview keeps the browser's margins of 1 em above and below it: the search page's foot has a class of its own (`div.search-more`), so no rule of it spaces a title's page (finding 50 of the follow-up).
On a wide screen the poster stands at the left of the name, the lines and the overview.
Under 36 rem the name runs across the width, a poster 7 rem wide stands beside the lines and the add button, and the overview and the trailer follow under both, so the name, its lines and the button are on the first screen of a phone, a very long name included (finding 10 of the audit).
The ribbon on the small poster wraps its words inside the poster.
The poster carries the ribbon the title's card carries, with the same words and colour (`html::ribbon_mark`), and "Not in the library" for a title the library neither holds nor lists; the ribbon is hidden from a screen reader there, since the status line under the name says the same, and that line stays in ink.
The line under the name reads "Film", "Show (ended)" (TMDB's ended or cancelled), a running show's line (returning, or in production), or "Show" alone for a show TMDB lists as planned or as a pilot, one with a status the service does not read, and one with no status in its record.
For a film in a TMDB collection the next line, `p.part-of`, reads "Part of The Cairo Trilogy", its name a link to the collection's page, from the record's `collection` (`a_films_page_names_its_collection`).
A record stored before DMM read collections is fetched again when the page opens, as for any newer detail (`titles.md`).
Then a line for the viewer alone gives their progress as a card gives it (`Library::viewer_progress`, from the page's title record and the viewer's watch state that `model::load_library` read): "Not started", "Partway through", "Partway through S01E01", "4 of 10 watched", "4 watched" or "Watched", in the text colour and the strong weight, where the kind line above it and the next-episode line below it are dimmed and regular.
It is there when the viewer lists the title or has watched any of it, which a progress other than "Not started" shows.
It is left out otherwise, and whenever their watch state could not be read.
A running show's line says which season is coming, from the record's next episode and the season of its last episode to air (`kind_lines` and `model::season_coming`), taking the first case that holds:

1. The next episode is in a season after the last episode's. On a later day, by the date in UTC, the line reads "Show (season 2 coming on 14 Jan 2027)", and on the day itself "Show (season 2 starts today)".
   A show with nothing aired yet waits for season 1, so its first episode's day gives "Show (season 1 coming on 1 Feb 2027)".
   Once that day has passed, the season has started, and the line reads "Show (still running)".
2. No episode is known to air today or later, every episode TMDB lists of the last episode's season has aired, and TMDB lists the season after it: "Show (season 2 coming soon)", or "Show (season 1 coming soon)" when nothing has aired and TMDB lists a season 1.
   TMDB often lists only the episodes announced so far, so a season whose listed episodes have all aired, with no later season listed, may still be under way, and its line stays "Show (still running)".
3. Otherwise a season is under way, and the line reads "Show (still running)".

The line reads "Show (still running)" too when the record holds no last season, so it cannot tell which case holds: a record fetched before it held one, or one for which TMDB's answer gave none, such as a last episode without an episode number (`tmdb_client.md`).
A show whose record names a next episode gets a line of its own after the kind line and the viewer's line, when the viewer has one: "S01E05 airs on 30 Nov 2026", or "S01E05 airs today"; once the episode's day has passed, by the date in UTC, the line is gone.
It is left out when the kind line names the day a season starts.
A title whose record has a trailer links to it under the overview, "Trailer on YouTube", opening `https://www.youtube.com/watch?v={key}` in a new tab with `rel="noopener noreferrer"`.
A stored key that is no YouTube id (`tmdb_client::is_youtube_key`) is never put in the link.
A viewer who does not list the title gets "Add to my list" under the status line, the page's one filled button; the buttons of the box below it are plain.

"Who lists it" has one line per user who lists the title, the viewer's first and then the others by name.
The box is headed so on every title, one the library does not hold included (finding 37 of the follow-up).
Each gives the day the entry was added once, and how it got there (`listed_since` and `origin_text`, in `pages/watchlist.rs`): the viewer's line reads "On your list since 21 Nov, added here.", and another user's "On Jo's list since 21 Nov, added when they started watching it. 3 of 10 watched.", which adds that user's progress (`model::progress_text`).
The viewer's line leaves out their progress, which has its line under the kind line.
In place of "added here" a line can end "added when you started watching it", "added when DMM was set up" or "because it was added at the debrid service".
An entry a Trakt setup carried over was made at setup too: the step to schema v10 rewrote its origin as `Setup`, so it ends "added when DMM was set up" (rules 53 and 59 of the torrent-holds-files design).
"Added here" names nobody, because an admin can add an entry to another user's list and the entry does not record who added it.
`origin_text` takes whose entry it is (`Whose`): for another user's entry the page says "added when they started watching it", and every other ending is the same.
Then comes one line per user whose entry left in the last seven days, newest first.
The viewer's reads "You finished it on 20 Nov, so it left your list." or "You removed it on 20 Nov.", and another user's "Alex finished it on 20 Nov, so it left their list." or "Kim removed it on 20 Nov."
When nobody lists the title, a last line says where it stands in the words of the watchlist page (`watchlist::fate_of`), such as "It is on no list and leaves on 3 Dec."
A title the library neither holds nor lists, with no such left line, reads "It is on no list."
A lister's line carries "Keep forever" or "Stop keeping" and "Remove" when the viewer is that lister or an admin.
These are `html::list_form` forms that post the lister's `user_id`, with the page as `back`.
A line's buttons stand 0.5 rem apart, and from its words, as a card's do.
An admin also gets a form that puts the title on the list of another user who does not list it, chosen from a drop-down: "Add to the list of", a select as wide as the longest name, and "Add", in one row (`.box .add-for`), the select and the button one height.
The list routes refuse a user who is not an admin and names someone else, whatever the page shows.

"What the library holds" has one line per copy, in the order the card names its best copy by (`selection::CopyOrder`, `the_copies_stand_in_the_order_dmm_ranks_them`): one for each counting torrent that holds the title, read from the torrent records, with the quality of that torrent's own copy of the title (`TorrentRecord::quality_of`).
A copy the instant repair hides keeps its line, after those of the copies that can play (`a_shows_copies_stand_in_the_order_its_episodes_are_served`).
A placed set DMM is still checking gives a line on the page of each title it holds, ending "being fetched".
A movie copy reads "Film · 4K Remux · fetched for a list", and a show copy "13 episodes, seasons 1 to 2 · 1080p BluRay · added directly".
A show copy's episodes are the ones `tasks::group_owned` counts for its record: its `provides`, else its request's episode.
One episode reads "1 episode, season 3", and a copy with none known reads "Episodes not known".
A show's copy that lost its episodes (`TorrentRecord::lost_its_episodes`: its files are read, none is on an episode, and one is an episode TMDB does not list) is drawn on an admin's page alone, after the other copies.
Its line is the one any copy has, "Episodes not known · 1080p BluRay · added directly", with how far a pick of it has got and whether it was marked as bad, and leads to the copy's page (`a_copy_that_lost_its_episodes_says_its_pick_and_its_mark`).
Under it a `p.lost` says once "None of the episodes in this copy is one TMDB lists, so they are not in the library. Correct it if you know which they are." (rule 13 of the numbering design, ruling 28, `a_copy_that_lost_its_episodes_is_listed_once`).
Several such copies have their lines together, and the `p.lost` stands once, under the last of them, as "None of the episodes in these copies is one TMDB lists, so they are not in the library. Correct them if you know which they are." (`copy::LOST_THEIR_EPISODES`, `several_copies_that_lost_their_episodes_are_said_so_once`).
A member's page says nothing of it.
So a member's page of a show whose every copy lost its episodes draws no "What the library holds" box, unless the member may correct the title, when the box holds only those links (`a_members_page_draws_no_empty_box_for_a_copy_that_lost_its_episodes`).
A copy whose torrent holds more than one title then says "part of a set of 24 films", or "part of a set of 3 titles" when the set holds a show (rule 58 of the torrent-holds-files design, ruling 10 of its plan); the number counts every title the torrent holds.
Once the copy is in (`Verified`, its torrent not shown unfinished), the line ends with how its torrent arrived (rule 58): "fetched for a list" when DMM fetched it for this title (`keeping::holds_as_its_own`), "came with Quantum of Solace" when DMM fetched it for another title, named as that title's card names it, and "added directly" when it was added at the debrid service.
A fetched torrent whose record names no title it holds as the one it was fetched for reads "came with another title".
Whether DMM fetched a torrent is read from its origin alone (ruling 14), so a torrent added directly whose record names an episode, as a move writes one, still reads "added directly".
A copy in a set therefore reads "Film · 1080p BluRay · part of a set of 24 films · came with Quantum of Solace" or "Film · 1080p BluRay · part of a set of 24 films · added directly".
The line names nobody as the one who brought the copy.
A copy with no recorded quality is "Unknown quality".
A `Pending` copy, and a checked one whose torrent the last listing the scan noted showed unfinished (rule 8 of the watchlist-fetch-states design), ends " · being fetched", and " · being fetched (42%)" when the fetch engine's last scan saw it still downloading at 42.9 percent (`AcquisitionEngine::download_progress`, by the copy's hash), in place of how it arrived, so a line does not say "fetched" twice: "1 episode, season 1 · 1080p BluRay · being fetched (42%)" (fix round 1, P-M7; `a_checked_copy_shown_unfinished_is_being_fetched`).
The figure is rounded down and shown only below 100, and it can be a scan interval old: the page asks the provider nothing.
A copy the engine has no figure for, such as one the provider already held or one no scan has seen downloading since the service started, reads " · being fetched".
A copy whose files the debrid service has lost ends with how it arrived, and a `p.lost` under its line says "The debrid service no longer has its files." (`title::lost_words`).
That goes on "DMM fetches another copy if they do not come back." only where `observe` would have one fetched (`a_lost_film_says_so_and_whether_dmm_fetches_another`):
the title is on a list and has an IMDB id, no run marked it as one that cannot be fetched, no other copy of it plays or comes in, and `AcquisitionEngine::replaces_when_lost` answers yes, which it does not while fetches are off or too many torrents are lost at once.
For a show it takes one episode of the copy that no other copy holds and the episode monitor would fetch (`a_lost_pack_is_fetched_again_only_for_episodes_that_are_wanted`).
No line shows a hash or a file name.
On an admin's page each line links to its copy's page, `/ui/copy/{id}` (`copy::copy_path`); a member's lines are plain text, so a member's page carries no copy's address.
Under the lines, a viewer who is not an admin and to whom `correcting::may_correct` answers any film or episode, so who lists the title and has a play of it, gets a row of links (`div.actions`): "This is not Skyfall?" to `…/change`, and on a show's page "One episode is something else?" to `…/started` (rule 36 of the re-match design; below).
A read of the lists or the plays that fails draws neither link, and is logged.

For a title the library does not hold, that box is replaced by "What can be fetched" (finding 38 of the follow-up: the pages say "fetch" for getting a copy, and never "download").
Its line holds the link "Check what can be fetched" to `?check=1`, with `aria-live="polite"` and, in `data-checking`, the words "Checking what can be fetched…" (finding 7 of the audit).
`app.js` puts those words in the line in place of the link and marks the line busy (`aria-busy`), fetches the fragment route, puts the sentence into the line with `textContent`, and then takes the busy mark off.
The markup asks assistive technology to announce the line when it changes (`aria-live="polite"`), and the busy mark asks it to wait until the answer is in rather than announce the words the script puts there as the page is first drawn; what a screen reader then says is beyond what a spec can see.
The fragment is one `<p class="availability">` holding one sentence of plain text, and the script takes only the text between its tags, so nothing fetched is parsed as markup.
A failed fetch, an answer that is not such a fragment, or a redirect such as the one to sign-in after the session has ended puts the link back, after the words of the line's `data-failed`, "DMM could not check. Try again.", in the problem colour (`span.problem`), so that the person knows the check failed and that the link tries again (the small fault the follow-up files under finding 7).
The words are written where the line is drawn, as the waiting words are, since the script holds no sentence of its own.
Without the script, the line keeps the link, and the page then checks while it renders.
The sentences are "Available now, up to 4K Remux" (the quality label of the best candidate), "Nothing available yet", "This title cannot be fetched: its details are incomplete" (for a title with no IMDB id), and "Could not check just now", the same for a movie and a show.
When the best candidate's label is "Unknown quality", the first sentence is "Available now" alone.
A title that waits for DMM's next run (its card's status is `Waiting`), and that has the IMDB id a fetch would search by, a copy's before its record's (`tasks::stored_imdb_id`, `a_title_whose_only_id_is_a_copys_is_looked_for_at_the_next_run`), has a second line under the sentence, "It is on a list, so DMM looks for it at its next run.", which the script leaves as it is.
`.next-run` in `app.css` spaces that line from the sentence and dims it, in the colour the line under a title's name takes.
A title on no list has none, and neither has one a search missed, whose line under the name already says it is not found yet and that DMM looks again, nor one with no IMDB id, which no search can look for and whose check answers "This title cannot be fetched: its details are incomplete".
A listed title whose card's status is `CannotBeFetched` says so once, in its status line under the name, and the page draws no box of what can be fetched for it and checks nothing, since that box would only say it again (finding 34 of the follow-up).
A listed title with no copy that no run has marked yet, whose check here (`?check=1`) or an answer kept from an earlier check finds no IMDB id, is drawn the same way: the ribbon and the status line of "Cannot be fetched", and no box (fix round 1, P-M3).
A listed title no run has tried, whose record says that TMDB gives it no IMDB id (`titles::says_no_imdb_id`: fetched by this build with its external ids, young enough to be served, and with no id in it), is `CannotBeFetched` from the library model itself, so it is drawn so from its first view, with the script or without, its card says the same on every page, and the page checks nothing for it (finding 49 of the follow-up).
The page reads the title's record, within its bound, before it reads the library, so the card it draws from reads the record the page has just stored.
No page writes anything for such a title, and no check does: the fetch pacing's rows are written by DMM's runs alone (fix round 1 of task 13, F-2; `a_listed_title_tmdb_gave_no_imdb_id_reads_cannot_be_fetched_and_the_page_writes_nothing`).
A run's first try of such a title, the reconcile job's of a film or the episode monitor's of a show's aired episode, asks TMDB for its external ids, starts no search and records the first mark, due a day later (`fetch_pacing.md`); from then on the mark decides the title's state, not the record.
A record that says there is no id stays so while it is young, under `TITLE_MAX_AGE_SECS`, seven days from when it was read: the title's page reads a young record again only when it is from an older build or names a next episode that has aired since (`titles::current_for_page`), and the daily maintenance's `titles::refresh_titles` fetches an owned or listed title's record only once it is that old.
So a title whose record was read just before TMDB gave it an IMDB id goes on saying "Cannot be fetched" for up to seven days, unless a run tries it first; once the record is that old it says nothing of the id, the title reads `Waiting`, and the next daily refresh, or a view of the page, reads it again.
That matters most for a show none of whose episodes has aired, which the episode monitor tries no episode of, so no run marks it and its record alone decides (`a_show_with_nothing_aired_reads_from_its_record_and_no_view_writes_a_row`).
A search that starts ends the title's marks (`FetchPacer::settle`), so a title whose copy from that search goes again with no miss recorded, while its record still says there is no id, reads "Cannot be fetched" from its record until the record is that old or a run records a miss.
One case still differs for one view: when the page's read of TMDB fails or runs out and the stored record says nothing of the id, the page draws a `Waiting` title with its box, and when the script's check then finds no IMDB id, the box says so under the "Waiting" ribbon.
Loaded again, the page draws "Cannot be fetched" when its read of TMDB now gives a record with no id, which the card then reads too, or, for the 10 minutes the check's answer is kept, from that answer, while the card says `Waiting` until a run marks the title or its record is read.
A title on no list whose check finds no IMDB id keeps the box and its sentence.

`title::availability` asks what the fetch engine would try first.
It builds the request with `tasks::build_acquire_request`, passing season 1 episode 1 for a show, and calls `AcquisitionEngine::rank_candidates_under` with the request's reading of the configuration.
The hint is the IMDB id a fetch takes (`tasks::stored_imdb_id`): that of a copy whose record counts, turned away or gone from the account included, else the title record's (`both_searches_of_the_page_take_the_imdb_id_of_a_copy`).
A show's translation is found by that id, so under another the check would ask for the wrong episode.
When the records cannot be read, the title record's id is taken (`both_searches_take_the_title_records_id_when_the_copies_cannot_be_read`).
No IMDB id anywhere is `NoImdbId`, an empty ranking is `Nothing`, and a TMDB or scraper failure is `Unknown`.
The check waits for the request's build, which only reads TMDB, its external ids and its details, no longer than `Ctx::tmdb_wait`, `pages::TMDB_WAIT` (15 seconds), as a page waits for its own reads (finding 47 of the follow-up; fix round 1 of task 13, F-1).
When that runs out it answers `Unknown`, as when it cannot read TMDB, with a line at debug that holds no URL, and the one check that may run is free for the next (`a_check_waits_for_tmdb_no_longer_than_the_bound_and_then_frees_the_next_check`); a read dropped so keeps the place it reserved in the client's pacing.
The runs' builds of a request are not bounded, and the scrape keeps its own limits: up to three tries of 30 seconds each, each after the limiter the fetch engine shares, whose wait a `Retry-After` can set at up to 300 seconds (`ratelimit::MAX_RETRY_AFTER_SECS`).
Every check is a scrape through the limiter the fetch engine shares, and any signed-in user can open any title's page, so `AvailabilityChecks` limits them.
It is held once in the `UiService`, as the poster cache is, and handed to the pages in `Ctx`.
An answer is kept for 10 minutes, or for 1 minute when it is `Unknown`, for at most 500 titles; answers past their time are dropped first, then the oldest.
One check runs at a time.
A request that finds one running waits up to 10 seconds (`CHECK_WAIT`), then answers `Unknown` without scraping, and that answer is kept like any other `Unknown`.
A title the library holds is never checked, by either route: `availability` returns `None` for it, judged before and after the wait, and the fragment route answers 404.
The fragment route needs a session and carries the same headers as every other response.
A check logs its failures at debug; TMDB and scraper errors carry no URL.

### The releases of a title

`pages/releases.rs` draws, on an admin's title page only, the box "Releases", the releases an admin turned away for the title, and how far a pick has got.
A member's page carries none of it: no release's name, hash or copy address, and none of its controls, whatever its address asks for; each of the three POSTs answers a member 403 "Only an admin can pick a release or turn one away." (`a_member_is_refused_every_change`).
The box searches nothing when the page opens (`opening_the_page_searches_nothing`).
The box is `section#releases`, and its form is a GET to the page's own address with `releases=1` and the fragment `#releases`, so the page lands on the list, which sits at its end; on a show's page the form also sends the season and the episode, as number boxes filled in with the asked episode, else the first episode of the latest season the library holds, else S01E01; it waits with "Searching…", since the search reads TMDB and the release search.
A page that shows the list sends `releases=2` instead, or `releases=1` again when it was asked with 2, because a browser only scrolls to a fragment of the address it is on and the press would search nothing (`a_list_shown_asks_again_with_another_address`).
With `releases=1` or `releases=2` the page calls `releases::search` once and draws every release it found, best first, the ones a hard filter dropped last (`the_list_is_searched_once_and_drawn_best_first`).
The search goes by the same IMDB id as the check above, taken from the records the page has already read.
On a show the search numbers differently (`Numberings::by_imdb`), when the search's number for the episode asked for differs from TMDB's (`Numbering::asked_as`), a hint above the count says "The search knows this episode as S05E09." (rule 22 of the numbering design, `the_list_says_what_the_search_knows_the_episode_as`); an episode numbered alike says nothing of it (`an_episode_numbered_alike_says_nothing_of_the_search`).
A count above the list says "6 releases found, best first.", "1 release found." or "The search found no release."; a search that cannot run says why in the problem colour (`role="alert"`): "This title cannot be searched: its details are incomplete." for a title TMDB gives no IMDB id (`a_title_with_incomplete_details_cannot_be_searched`), TMDB gave no answer, the search got no answer, or the turned-away releases or the corrections could not be read.
The list as a whole, its reads of TMDB, the search and the season counts, is bounded by `pages::LIST_WAIT` (40 s).
The page reads its title from TMDB within `pages::TMDB_WAIT` (15 s) before the list starts, so the request ends inside the minute after which `app.js` puts a waiting button back.
A search dropped at the bound keeps its place in the scraper's limiter, so a second search, sent once the button is back, waits behind it there.
A list that runs out says "The search took too long. Try again." (`a_search_that_does_not_answer_in_time_says_so`).
Each release is a `li.release`: its name ("A release with no name" when it has none), what it holds and its facts ("Season 1, all 6 episodes · 1080p · BluRay · HEVC · 14 GB", the count of episodes from TMDB's season, else "every episode"), whether it is ready now or how many share it, with its points, its marks (`span.mark`), "How it scored" (`details.scored`), and its buttons.
"How it scored" has a row for its resolution, source, codec, picture, sound and channels with what each earns, and the points last (rules 31 and 42 of the points design, `the_parts_are_the_kinds_and_their_total`, `the_sound_and_the_channels_score_and_are_named`).
The words are `points::part_words`: a codec, a sound or a channel count the release does not state reads "Codec not stated", "Sound not stated" or "Channels not stated" and a picture "SDR (not stated)", a resolution or a source DMM does not know reads "Resolution not known" or "Source not known", since a DVD rip states a source that is none of the four, and "(never)" follows a kind marked "Never".
For a release whose file was read before DMM read the sound, the two last are "Sound not read yet" and "Channels not read yet" (`KindsFrom::sound_unread`, `the_sound_and_the_channels_score_and_are_named`).
Without a resolution or a source the picture does not count as SDR, so it reads "Picture not stated", and a sentence says why a stated codec earns less than its points, "Its source is not known, so its codec, picture, sound and channels each get the fewest points any of their kinds has." (rule 7, `a_kind_the_name_does_not_give_says_so`).
The facts above the points name the six kinds by the same words and from the same place (`ReleaseInfo::kinds`), so they never differ from the rows: a release named 1080p BluRay whose file is named 720p WEB reads "720p · WEB" once DMM has read the file (`releases::facts_text`, rulings 75 and 86 of the points plan, `the_line_above_the_points_never_says_another_kind`).
They leave out a kind DMM does not know, SDR, and a codec or a sound with no name of its own, and a camera recording says "Camera".
"7.1 or more" is "7.1" there and in the line of a copy's file, since it would read as a condition among facts (`releases::channels_in_a_line`).
Under the rows `releases::notes` gives a `p` for each thing that applies: "From the file itself." for a release DMM read before (rule 17, `a_release_read_before_says_its_kinds_are_the_files`), or "From the file itself, but its picture from its name only.", "…, but its codec from its name only." or "…, but its codec and picture from its name only." where the file left one or both out (`languages::KindsFrom`), or "From the file itself, but the plus of HDR10+ from its name only." for one read as HDR10 and named HDR10+, with "its codec and the plus of HDR10+" where the file left the codec out as well (`releases::from_the_file`, `a_release_read_as_hdr10_and_named_hdr10_plus_says_where_the_plus_is_from`), and in the same way "its sound and channels", "the Atmos of its sound", "the X of DTS:X" or "the HD MA of DTS-HD MA" (rule 42), the sentence on what is not known, "Ready now", and why the release comes after every other as ready, whatever its points: "Audio in another language: it comes after every other release that is as ready." or "Smaller than 50 MB: it comes after every other release that is as ready." (rule 10 and ruling 33 of the points plan).
A release that holds only part of a season, because the search has that season as two, says "Part of season 2" (`Line::part_of`, `a_line_says_which_season_a_release_is_part_of`).
The facts name the languages the release's flags give for its sound, "Audio: Romanian" for a release flagged 🇷🇴, in the English names `language_name` holds, which a copy's page uses too; a flag with no name there is left out, and a release that says it has many languages says "Audio: several languages" (`a_line_names_the_language_of_a_release_flagged_ro`).
Each button and the summary "How it scored" are described by the line's name (`aria-describedby`), so a screen reader that moves from one to the next names the release (`each_button_is_described_by_its_releases_name`).
The marks are "In the library", "DMM's choice", "Picked", "Never fetched since 3 Dec: Poor sound", "Failed a check on 2 Dec: …" in `picking::failure_words`, and "Corrected to another title" (`each_mark_is_drawn_in_its_words`); a row turned away with no time recorded gives no date.
A release a hard filter dropped is `li.release.filtered`, drawn in the dim colour with its filter's words in place of its points: "A camera recording" and "Not ready and no one shares it".
One of a ruled-out kind, a resolution on "Never" among them, is dim too, but keeps its points and "How it scored", and says "Never fetched: 2160p" among its marks, the first kind it states that an admin ruled out (`points::kind_words`, `a_ruled_out_release_says_which_kind_and_can_be_picked_anyway`).
The resolution is the one its facts and its points name (`points::Resolution::of`), so a release named 4320p says "2160p" in each (`a_release_of_an_odd_height_is_called_by_one_resolution`).
Only a line that a ruled-out kind drops, and nothing else (`Line::settings_alone`), has buttons: "Pick anyway", not filled, with what DMM does with the copy later beside it (`span.hint`), and "Never fetch this" or "Allow again" as on a ranked line (rule 32 of the points design, `a_line_never_alone_drops_offers_pick_anyway`, `a_line_of_a_ruled_out_kind_offers_pick_anyway`).
The sentence is "DMM replaces it when a release of a kind you allow turns up.", and while the upgrade engine is off "The upgrade engine is off, so DMM does not replace it." (`releases::replaced_when`).
Every other filtered line has none, so a camera recording at 2160p offers no pick (`a_camera_recording_has_no_pick_anyway`).
A line on "Never" that holds several seasons says so and offers "Never fetch this" alone (`a_release_of_several_seasons_on_never_cannot_be_picked_anyway`).
It keeps its marks, so the library's copy of a resolution on "Never" still reads "In the library", a pick of it "Picked", and a filtered release turned away "Never fetched" (`a_filtered_line_keeps_its_marks`).
"Pick this release" posts to `…/pick` with the release's hash, what it holds, the episode, and the hashes ranked above it, which the pick passes over; it waits with "Picking…".
"Pick anyway" posts the same fields and passes over every ranked release (`releases::passed_over`), so the upgrade engine never replaces the pick with one of them (rule 12 of the points design).
A release that holds several seasons says "This release holds several seasons, so it cannot be picked." and offers no pick.
A title a pick may not be made for (`picking::may_pick`: leaving, only come along with another title, or on no list and not held as the library's own) offers none either, with a line that says why: "Nothing can be picked for a title that is leaving.", "Nothing can be picked for a title that only came with another one." or "Nothing can be picked for a title nobody lists." (ruling 25, `a_title_leaving_only_come_along_or_unlisted_offers_no_pick`).
"Never fetch this" posts to `…/never`, which ends every decision to keep a file of the release in the transaction that writes its row (`Store::turn_away_and_stop_keeping`, ruling AF of the unread-files plan, `never_fetch_this_ends_the_keeps_of_the_release`); a release turned away offers "Allow again" in its place, which posts every scope that applies on this page, and a release a correction moved to another title offers neither.
On a film's page a scope is only "all": a row of an episode of a show that shares the film's number is not one of the film's (`allow_again_on_a_line_sends_only_what_the_page_reads`).
A release with a row that does not decode is turned away for everything, and its line's "Allow again" posts "all", which also deletes that row (`Store::allow_again`).
The turned-away box below cannot list such a row, since its titles cannot be read.

`POST …/pick` checks its fields only for form: a 40-character hex hash, what the release holds as the page sent it, an episode on a show's page and none on a film's, and at most 200 passed-over hashes, each 40 hex; anything else answers 400, and nothing is searched again.
A page an older build drew may also send `over`, which is not read, so its pick is recorded like any other (`pick_anyway_records_a_pick_like_any_other`).
It refuses with 409 a release of several seasons, a title a pick may not be made for, a release turned away or corrected away from the title, and a second pick while the first is on its way, whether it waits, is being fetched or is being checked ("A pick of this is still on its way. Pick again once it is done."), and records nothing then (`a_pick_that_cannot_be_is_refused_and_records_nothing`, `a_title_leaving_only_come_along_or_unlisted_offers_no_pick`).
It needs the lists, the records, the turned-away releases and the corrections to tell those apart, so a read of any of them that fails answers 503 and records nothing; the records are read with `Store::try_all_torrents`, since an unread library taken for an empty one would let a title that only came along be picked (`a_pick_whose_records_cannot_be_read_answers_503_and_records_nothing`).
Otherwise `picking::request` records it and wakes the pick job, and the page leads back with "DMM fetches the release you picked. This page says how far it has got." (`a_pick_records_a_request_and_leads_back_to_the_title`).
Before setup is finished the pick is recorded and the page says "Picks wait until setup is finished." (`before_setup_a_pick_is_recorded_and_the_page_says_it_waits`).
The log line of a pick names the release by the first eight characters of its hash.
`POST …/never` turns the release away for the title and every other title its record holds, with "Turned away" as its reason, and leads back to `?did=never&hash=…` with "DMM never fetches that release again.", or "DMM never fetches that set again, for any of its titles." for a release of several titles.
For a release the library holds, the notice goes on to say what DMM does next, in the words a copy's page gives a mark of the whole copy (`copy::next_after_never`), such as "DMM fetches a replacement and keeps this copy until one passes its checks."; `POST …/allow` takes the scopes it was sent off the table and leads back to `?did=allowed&hash=…&scope=…` with "DMM may fetch that release again." (`never_fetch_this_turns_a_release_away_and_allow_again_undoes_it`).
Each notice is drawn only while it holds, so an address typed by hand says nothing false: "never" while the release is turned away, "allowed" while it is turned away for none of the scopes named, "picked" while the title has an open pick, and "pick-waits" while setup is not finished (`a_notice_typed_by_hand_says_nothing_false`).
On a show's page all three lead back to the episode they were sent from.
A POST from someone signed out answers 401 and writes nothing (`a_signed_out_change_is_refused_and_writes_nothing`).

While a pick is on its way, the line under "What the library holds" of the picked release's own record, or a line of its own when the library holds no record of it, says how far it has got: "Picked: waiting to be fetched", "Picked: being fetched (42%)", "Picked: being checked", and on a show "Picked for S01E03: …" (`a_picks_progress_is_said_on_its_line`).
The copy it replaces keeps its own line until the swap.
A pick of the copy the library already holds is checked where it is, so its line reads "Picked: being checked" from the start, and a pick that passed reads the same until it is swapped in (ruling 26, `a_pick_of_the_copy_held_waits_to_be_checked`).
A copy whose slot a pick marks ends "Picked".
A copy marked as bad ends "marked as bad", or "S02E03 marked as bad" for episodes of it; a row "Never fetch this" wrote is no mark as bad, and a member's page says neither (`a_copy_marked_as_bad_says_so_on_its_line`).
A pick that failed in the last seven days says "The pick failed: DMM could not check it. The library keeps the copy it had.", the last sentence only when the title holds a copy (`a_live_pick_is_marked_and_a_failed_one_says_why`).
While a pick of a title the library holds and someone lists is on its way, the title's card and ribbon read "Fetching" (`model::TitleFacts::pick_on_its_way`, `a_held_title_whose_pick_is_on_its_way_is_fetching`).
Below the box, "Releases DMM never fetches for this title" lists each row of the turned-away table for the title: its name, or "A release turned away on 3 Dec", its episode on a show, its reason, who turned it away and when (the day only once, for a row with no name), and "Allow again", described by the row's name (`the_releases_turned_away_are_listed_with_allow_again`).

## A copy's page

`pages/copy.rs` serves `/ui/copy/{id}` and its three steps, `/ui/copy/{id}/change` and `/ui/copy/{id}/undo` (rules 31 to 39 of the re-match design), `/ui/copy/{id}/bad` (rules 22 to 26 and 32 to 34 of the releases design, below), and `/ui/copy/{id}/keep` and `/ui/copy/{id}/unkeep` (rules 33 to 37 and 40 of the unread-files design, below).
The id is the first 16 characters of the copy's hash, in lower case (`copy::copy_path`), so the address names no title; an id that no record has, or that two records share, answers 404 with the page every unknown address gets.
The page and every step, GET and POST, are for admins: anyone else gets 403, "Admins only", with "Only an admin can change what a copy is." and the link to the watchlist, whether or not a copy has the id.
The mark as bad answers a member with the same page and "Only an admin can change a copy or mark it as bad." (`a_member_or_a_visitor_signed_out_cannot_mark_a_copy_as_bad`), and the keep and its end with "Only an admin can keep a file whatever its languages, or stop keeping it."; a visitor signed out is sent to sign in, or answered 401 for a post (`a_member_is_given_neither_screen`).
A store read that fails answers 503, "Copy unavailable".

The page's heading is the copy's name at the debrid service, from the cached listing, or the name of its largest file when the listing is gone, and "A copy" when its files are not read either.
Under it a line says how the copy arrived, "Added at the debrid service.", "DMM fetched it for Skyfall (2012)." or "DMM fetched it.", then how many files the debrid service keeps for it and their size, "4 files, 10.1 GB." (ruling 22).
"What it holds" names each title of the record, "Skyfall (2012), a film", with "Change" and "Not a film or an episode", which act on every file shown as that title.
Under a show whose copy lost its episodes, a `p.lost` says the same sentence as the show's page, once (`a_copy_that_lost_its_episodes_says_so_once`).
A file whose name gives only episodes TMDB does not list (`FileNumbering::NotInTmdb`) is left out of the tree, so in "Files", on the change's first screen and on the mark's screen it says "Not shown: TMDB lists none of the episodes its name gives." in place of its "Shown as" line (`copy::shown_line`).
The confirming screen's sentences take it as shown as nothing (`copy::served`), and removing a correction that puts it back says "Correction removed: Money.Heist.S01E05.1080p.mkv goes back to not being shown, since TMDB lists none of the episodes its name gives." (`a_file_tmdb_lists_no_episode_of_is_said_not_to_be_shown`).
An extra the tree leaves out, since the copy holds the episode it names in another file, says "Not shown: this copy holds the episode's own file." in the same places.
The page asks the tree which those are (`copy::left_out`, `vfs::extras_left_out`), so one a person placed, one an admin keeps and one with an episode of its own are shown there as they are in the library, and so is every extra placed on nothing while the corrections or the kept files cannot be read (`an_extra_the_tree_leaves_out_is_said_not_to_be_shown`).
Its confirming screen and the notice of a removed correction follow the same rule: "The file shown as nothing becomes S01E07 of Breaking Bad (2008).", "Correction removed: Animatics - S01E01.mkv goes back to not being shown, since this copy holds the episode's own file."
The line above a change of a whole title still counts both kinds among the files shown as or beside it, since the change acts on them.
The notice after a change of a whole title says what the shown files are now, then that files TMDB lists no episode of are not shown, "The other file is not shown, since TMDB lists none of the episodes its name gives.", or only that, "Changed: the file of Money Heist (2017) is not shown, …", when every file it changed is one (`copy::title_notice`, `the_notice_of_a_change_says_a_file_tmdb_lists_no_episode_of_is_not_shown`).
"Files" lists every file the listing holds, in its order, with its size, a file the debrid service keeps no data for (one not selected) included (ruling 20): a video file the record holds says "Shown as: the film Skyfall (2012)", "Shown as: S01E02 of Breaking Bad (2008)", "Shown as: a file beside Skyfall (2012)" or "Shown as: not a film or an episode", where a file set to nothing in a copy that holds a title is "a file beside" the title of the copy's largest file the debrid service keeps, as the tree chooses the folder it serves the file in (`copy::served_beside`; `a_file_on_nothing_is_shown_beside_the_title_whose_folder_the_tree_puts_it_in`), a file the record does not hold, such as a sample or an NFO, says "DMM does not show this file." and has no link (ruling 11), and a file with no data says "The debrid service keeps no data for this file.", has no link and is left out of the heading's count and size.
With no listing stored, it lists the record's files.
Under the "Shown as" line of each file placed as a film or on an episode, a `p.languages` says what DMM read of its tracks (`copy::languages_line`, rule 39 of the unread-files design): "Sound: English, Russian. Subtitles: English.", each language once, in the order of the tracks.
A commentary is named as one, "Sound: English, English (commentary).", once for each language too (`the_line_names_a_commentary`).
A track with no language, one the probe only assumes is English, and one tagged `und`, `mul`, `mis` or `zxx` is "not stated" (ruling G); a code with no English name in `releases::language_name`, which holds both three-letter forms of a code that has two, is shown in capitals, "Sound: HAW."; a file with no sound or no subtitle track says "No sound." or "No subtitles.", and one whose tracks could not be parsed says "DMM could not read its languages.".
A `p.kinds` says what the file scores (`FileLanguages::kinds_line`, rule 33 of the points design): "1080p, BluRay, HEVC, Dolby Vision with an HDR10 picture: 1,155 points.", in the words of "How it scored" (`a_file_shows_its_kinds_and_points`).
The file is weighed as the planners weigh it: `languages::Judged::as_judged` puts on it what DMM read, and `selection::served_quality` caps its source by its own name; its resolution is that of its image, so a file named 720p whose image is 1080p is 1080p.
"By its name only." follows when nothing of its kinds comes from the file (`Judged::kinds_from`): DMM has not read it, cannot read its container, or found none of them in it (`a_file_not_read_yet_says_its_name_is_all`).
A file that states one of the two while its name alone gives the other says "Its picture by its name only." or "Its codec by its name only.", and one whose image gave the resolution and nothing else "Its codec and picture by its name only.".
The sound and the channels join that list, "Its sound and channels by its name only." (rule 42, `a_file_says_its_sound_and_its_channels`).
A file an older build read, without its sound, reads "sound not read yet, channels not read yet", and where its name gives them "DMM has not read the format of its sound yet." follows that sentence (`a_file_not_read_for_its_sound_says_so`).
One read without whether its DD+ is Atmos says "DMM has not read yet whether its DD+ is Atmos." (`a_file_not_read_for_atmos_says_so`).
A file whose tracks were read and hold no sound says "No sound." in the line above, so this one leaves the sound and the channels out; where its name gives them they have points, and the line shows them as the name's (`a_file_with_no_sound_track_says_only_that`).
A file with two sound tracks or more says which one counts, by its language: "DMM counts its English sound track.", "DMM counts one of its English sound tracks." or "DMM counts its sound track that states no language." (`copy::FileLanguages::track_line`, rule 38).
A commentary is not among them (`no_commentary_is_among_the_tracks_that_can_count`).
A file read as HDR10 and named HDR10+ says the sentence a title's releases say, "From the file itself, but the plus of HDR10+ from its name only.", or "From the file itself, but its codec and the plus of HDR10+ from its name only." (rule 14, `a_file_read_as_hdr10_and_named_hdr10_plus_says_where_the_plus_is_from`).
"You ruled out this kind: Dolby Vision only." follows for a file of a kind marked "Never", with the first such kind (`a_ruled_out_file_says_so`).
A file placed on no film or episode, or with no quality on record yet, has no such line, and nor has any while the readings cannot be read (`a_file_dmm_does_not_weigh_says_no_kinds`).
A second `p.languages` says what the file counts as (`copy::standing_line`, rule 40), judged as the jobs judge it (`languages::Judged`) for its first slot that an admin's decision to keep it does not hold (ruling D).
A file with the wrong sound says "Its sound is not in the language set. DMM replaces it when it finds a better release.", one without the wanted subtitles "It has no subtitles in the language set. DMM replaces it when it finds one that has them, with as many points and no worse a source.", and each stops after its first sentence when the upgrade pass would not replace the file (ruling AD): while the engine is off (`with_the_engine_off_nothing_is_promised`), for a title the pass leaves alone for the lists, leaving or only come along, as `upgrade::left_alone_for_the_lists` says, and while `Store::list_snapshot` fails.
A file without the wanted subtitles that is of a kind marked "Never", and was read for its kinds, says "DMM replaces it when it finds a release you allow that has them." for the second, since `points::improvement` then asks for no points and no source (`FileLanguages::rules_out`, `a_ruled_out_file_without_subtitles_waits_for_any_allowed_release`).
A set DMM could not split, a file before setup is finished and one in the day after a language change keep both sentences, since the replacement only waits.
A file due a read says "DMM has not checked its languages yet." alone.
A file that passed and one that is unchecked for another reason have no second line, and a file with no reading, such as an AVI, has no first line; a file shown beside a title, or as nothing, has neither (`a_file_placed_on_nothing_has_no_line`).
A file an admin keeps for every slot says who keeps it in the second line, with what it would count as without the decision (`Judged::standing_unkept`, rule 40): "Kept by Ada on 3 Dec, though its sound is not in the language set.", "Kept by Ada on 3 Dec, though it has no subtitles in the language set.", or "Kept by Ada on 3 Dec." for a file that would pass.
A decision that does not decode holds nothing (ruling AG of the unread-files plan, as refined): the file shows its languages and its line as a file nobody keeps does, since the jobs judge it so, and the line ends "Whether this file is kept could not be read." (`a_kept_file_that_cannot_be_read_or_now_passes_says_so`).
A failing file then offers "Keep this file anyway", whose decision takes the damaged row's place, and any other file "Stop keeping it", which deletes the row.
The page reads only the copy's own readings and keeps (`Store::try_languages_of`), and judges them with the records that hold any of its titles, which `find` keeps as `Held::relatives`, since a title's languages may come from any of its copies.
While the readings or the decisions to keep a file cannot be read, a `p.problem` under the heading "Files" of a copy with a film or episode file DMM reads (an MKV or MP4) says "The languages of this copy's files could not be read." and no file says anything of its languages; the rest of the page is drawn as before (`readings_that_cannot_be_read_leave_the_page_whole`).
Either way the corrections are paired with every file at once (`corrections::by_listed_path`, ruling 4), so of two files of one name and size in two folders each keeps its own correction, and one correction is drawn on one file.
A video file has "Change", and "Not a film or an episode" unless it is shown as nothing already.
A corrected file says "Corrected by Alex on 12 Dec. Before: a file beside Skyfall (2012).", with "Remove this correction".
While DMM is still checking the copy, or has not read its files, or its corrections row cannot be read (ruling 9), the page draws the sentence of that refusal in the problem colour in place of every link (`changeable`).
Since no change was tried, a refusal there, and on a change's screen loaded, never says that nothing was changed (`refusal_unsent`): an unreadable row reads "Something DMM needs to read for this copy could not be read, so it cannot be changed now.", with no "Try again", since a row that does not decode stays so until an admin or a later build mends it, TMDB's silence "TMDB gave no answer. Try again in a minute.", a change that moves nothing "DMM shows it as that already, so there is nothing to change.", an episode TMDB does not list "TMDB lists no such season or episode of that show.", a subject that is no video file or no title of the copy "DMM cannot change that part of this copy.", a plan with no fingerprint "DMM could not prepare this change. Try again.", and a removal of a correction the file does not have "This file has no correction to remove.".
After a change sent, each of these ends ", so nothing was changed." instead, as below.
The page is the only one that shows a file name or a release name; a member's page carries neither, nor a copy's address.

`GET …/change` takes the subject as `file={index}` or `title={m|s}.{id}`, and draws by the fields it is given.
With no `to`, it is the search for the right title: the Search page's form and hint, labelled "Search for the film or show it really is", which asks TMDB for its first page only (`title_search`, lifted from the Search page) and finds an IMDB id as the Search page does.
Each title found is a link that carries the choice, "Harbour Master (2018) · Film", in TMDB's order; the film the file is shown as, or the title asked about, is drawn without a link, "Spectre (2015) · Film · DMM shows it as this now", since choosing it would change nothing.
Under the list, while TMDB has more, "Only TMDB's first results are shown. A year after the title narrows the search." stands in the dim text.
A show chosen for one file asks "Which episode of Breaking Bad (2008) is this file?" with "Season", "Episode" and "Last episode, when the file holds more than one", filled in from the file's name (`vfs::parse_se_all`), or, for a file whose name was read in its show's translation, from the TMDB episodes it is placed on, none when TMDB has none for it (`a_translated_file_is_filled_in_with_its_tmdb_episode`), and "Next"; what is not a season and episodes, the last earlier than the first, answers 422 with "Give the season and the episode as numbers, the last episode no earlier than the first.".
Otherwise it is the confirming screen (rule 37): `correcting::plan` is drawn, and its sentences (`copy::sentences_for`, told to the viewer, so an admin's own list is "your list" and the other names follow in alphabetical order) say, one a line, what the files become, which titles come off or go on whose list, whether DMM fetches the old title again, and whose plays move, or "No plays move.".
The sentences name no file; the screen names the file once, above them, with what it is shown as now.
A file set to nothing in a copy that holds a title stays beside that title in the tree, so its sentence says so: "The file shown as the film Spectre (2015) becomes a file beside Skyfall (2012), and DMM will not read it as a film or an episode again.", or "The file shown beside Skyfall (2012) stays beside it, and DMM will not read it as a film or an episode again." when it was beside that title already; only a copy that holds no title has "… is no longer shown as a film or an episode.".
The confirming screen of an undo that puts a file back on nothing, or where the library already shows it, says "The file shown as the film Spectre (2015) goes back to what DMM read it as." (or "The 2 files shown … go back to what DMM read them as."), since removing the correction takes away the pin.
A change that moves no file, such as a title set to the show it already is, is refused by `correcting::plan` as `NothingToChange` (ruling 21), and the screen says "DMM shows it as that already, so there is nothing to change.", with no button.
The form posts the subject, the target and the plan's fingerprint as `drawn` (rule 38) to the same address, and has one filled button, "Change it", with "Back to the copy" beside it.

`POST …/change` runs `correcting::apply` and answers 303 to `/ui/copy/{id}?did=changed&file={index}`, whose page says in the good colour "Changed: Skyfall.2012.1080p.BluRay.mkv is now the film Spectre (2015).".
A change of a whole title answers 303 to `?did=changed&title={m|s}.{id}&files={indexes}`, the title changed and the files it moved, whose page names that title, by its stored record when the copy no longer holds it: "Changed: the 2 files of Skyfall (2012) are now the film Spectre (2015) and files beside it.", "Changed: the file of Skyfall (2012) is now …", or "… are no longer shown as a film or an episode."; a set-aside file the tree serves beside a title reads "Changed: DMM will not read Clip.mkv as a film or an episode again, and shows it beside Skyfall (2012).", and the whole title's notice "Changed: DMM will not read the 2 files of Skyfall (2012) as films or episodes again, and shows them beside Skyfall (2012)."; each notice is drawn only while every file it names has a correction.
A show for one file sent with no season and episodes, or with ones that are not numbers, answers 422 with the screen that asks for them.
A refusal reads the copy again, which answers 503, "Copy unavailable", logged at warn, when the read fails, and draws the confirming screen again from the copy as it is now, with the refusal's sentence above its sentences and its status: 409 when the copy, a list, a play or a slot changed while the screen was open, "The library changed while this page was open, so nothing was changed. Look at it again.", 503 when something could not be read, 422 for a season or episode TMDB does not list, 500 when the change could not be saved.
When TMDB gave no answer, the screen has its sentence, 503, and no sentences of the change and no button, since drawing them would ask TMDB again and the press would wait twice the bound.
`GET …/undo?file={index}` is the same confirming screen for the removal of that file's correction, headed "Remove a correction", with "Remove the correction"; `POST …/undo` answers 303 to `?did=undone&file={index}`, whose page says "Correction removed: Clip.mkv is a file beside Skyfall (2012) again.".
A correction made with a whole title's goes with the others of that act (decision 3), so a removal that puts back more than one file answers 303 to `?did=undone&files={indexes}`, whose page says "Correction removed: the 2 files it covered are as DMM read them again.", drawn only while none of those files has a correction.
A file with no correction gets "This file has no correction to remove.", and after a removal sent "This file has no correction to remove, so nothing was changed.".
The confirming forms and the search say while they wait "Changing…", "Removing…", "Searching…" and "Checking…" (under "Forms that wait" below).

### Mark as bad

Under the line of how the copy arrived, the page offers "Mark as bad", a link to `…/bad`, and each video file the record places on episodes offers "Mark this episode as bad", a link to `…/bad?file={index}`, while any of its episodes has no row; a film's file has none (`the_copy_page_offers_mark_as_bad_for_the_copy_and_each_episode_file`).
The links read the `turned_away` table (`Store::try_turned_away`): a copy with a row for everything shows "Marked as bad by Alex on 3 Dec: Poor sound." in place of its link, and each episode with a row shows "S02E03 marked as bad by Alex on 3 Dec: Wrong language." in its file's block.
A row that "Never fetch this" wrote was no mark as bad, and reads as the title page's mark words it: "Never fetched since 3 Dec, by Alex.", or "S02E03 never fetched since 3 Dec, by Alex." (`a_release_never_fetched_reads_as_the_title_page_words_it`).
A table that cannot be read draws "Whether this copy is marked as bad could not be read." in the problem colour, and a row of the copy's hash that does not decode draws "DMM never fetches this release again: why could not be read."; neither offers a mark (`a_mark_that_cannot_be_read_offers_no_mark`).
A line ends " Nothing else was found." when a slot the copy still fills in `selection`, and that its row turns it away from, has a fetch miss (`Store::all_fetch_misses`) last recorded at or after the row's time (decision 13; `nothing_else_was_found_is_said_once_a_search_missed_after_the_mark`).

`GET …/bad` draws the form for the whole copy, headed "Mark as bad", under the release's name, and `GET …/bad?file={index}` the form for that file, headed "Mark this episode as bad", under the file's name, size and what it is shown as; an index that is no video file placed on episodes answers 404.
A list of sentences says what the mark does, "DMM never fetches this release again.", "DMM never fetches this set again, for any of its titles." for a record of several titles, or "DMM never fetches this release again for S02E03 to S02E04.", and what DMM does next (`copy::next_after_mark`): "Nothing is fetched until setup is finished." before setup (rule 34), "DMM fetches a replacement and keeps this copy until one passes its checks." when any title the mark covers is fetched for, and "Nothing is fetched, since nobody lists it." when each is leaving or only came along (rule 32; `releases::is_fetched_for`, the test a pick uses), with no sentence when the lists or the records cannot be read (`a_form_whose_records_cannot_be_read_says_nothing_of_what_is_fetched`).
For an episode file the replacement is promised only where the episode monitor would fetch one, by its own rule (`wanted::reconcile_title`, through `model::episodes_fetched_again`).
The episode monitor never fetches a special, so the sentence is then "Nothing is fetched, since DMM does not fetch specials." (`a_mark_of_a_special_says_nothing_is_fetched_for_it`).
It does not fetch an episode every lister has watched unless one of them keeps the show forever, so the sentence is then "Nothing is fetched, since everyone who lists the show has watched it.", and there is no sentence when their plays cannot be read (`a_mark_of_an_episode_every_lister_watched_says_nothing_is_fetched_for_it`).
A show nobody lists yet, and that is not leaving, counts as fetched for, since it goes on the designated user's list.
A copy that holds no title, such as an item DMM could not identify, is offered the mark too, and its form says that nothing is fetched.
The form posts `reason` as one of five radio buttons, "Wrong language", "Poor picture", "Poor sound", "Wrong version or cut" and "Something else" (`turned_away::FORM_REASONS`), and `file` when it marks a file, with one filled button, "Mark as bad", and "Back to the copy" (`the_form_asks_why_with_five_reasons_and_one_filled_button`).

`POST …/bad` writes rows through `Store::turn_away_unless_there`, at the request's time, by the admin, with the listing's name: for the whole copy one row of scope everything with the record's titles, and for a file one row of scope episode for each episode the file is placed on (rules 23 and 29).
A row of the same scope already there is left as it is, so a mark sent again from a stale form or a second tab keeps the first one's reason, admin and date (`a_mark_sent_again_leaves_the_first_one_as_it_is`).
It changes no slot, fetches nothing and deletes nothing: the copy keeps serving, and the jobs that read the table refill its slots (`marking_the_whole_copy_turns_it_away_for_everything_and_keeps_its_slots`, `marking_one_episode_file_of_a_pack_turns_it_away_for_those_episodes_only`).
It answers 303 to `?did=bad`, or `?did=bad&file={index}`, whose page says in the good colour "Marked as bad." or "S02E03 marked as bad.", followed by what DMM does next, drawn only while the rows exist; for a file a link under the notice, "Pick another release for S02E03", leads to the show's page with `season` and `episode` set and the fragment `#releases`, which lands on the box of releases, unless nobody lists the show; it is there for a special or a watched episode too, since another release can still be picked for it.
A post with no reason, or one the form does not offer, draws the form again with 422 and "Choose why it is bad." and writes nothing (`a_mark_with_no_reason_is_asked_again_and_writes_nothing`); a write that fails answers 503, "Not marked", logged at warn with the first 8 characters of the hash (`a_mark_that_cannot_be_saved_says_so_and_marks_nothing`).
A member gets 403 for the form and the post, and a visitor signed out 401 for the post, and neither writes a row (`a_member_or_a_visitor_signed_out_cannot_mark_a_copy_as_bad`).
A mark ends the decisions to keep what it marks in the transaction that writes its rows: every file of the copy for the whole copy, the one file for an episode file (`Store::mark_and_stop_keeping`, rule 37; `marking_the_copy_or_the_file_as_bad_ends_it`).
A mark that cannot be written ends no keep and answers the same 503 (`a_mark_that_cannot_be_written_ends_no_keep`), and an index whose file cannot be found ends none.
The mark is written under `AppState::run_gate` and `redundant_removal`, taken in the order a keep takes them, so it waits for a keep, a dedup pass or a prune under way (`a_mark_waits_for_a_keep_under_way`), and a keep that waited for it sees it (`languages.md`).

### Keeping a file anyway

A file whose languages fail the check, with the wrong sound or without the wanted subtitles as its page shows it, offers "Keep this file anyway", a link to `…/keep?file={index}`, in a row of its own under its lines, unless the copy is turned away for everything or for every episode the file is placed on, its marks cannot be read (`Marks::keepable`), or the debrid service no longer lists the copy (ruling AI).
Each link under a file, this one, "Stop keeping it" and "Mark this episode as bad", carries an `aria-label` that adds the file's episodes, or its name for any other file, "Keep this file anyway: S01E03", so a screen reader tells the links of two files apart (`copy::link_name`, `each_link_under_a_file_has_a_name_of_its_own`).
While two such files or more are offered, a row under the heading "Files" offers "Keep this copy anyway", a link to `…/keep` (`keeping_the_copy_keeps_only_its_failing_files`).
A file kept for every slot offers "Stop keeping it", a link to `…/unkeep?file={index}`; no link ends every decision of the copy at once, though the address does.
A file that passed, one due a read and one beside a title offer neither (`a_file_that_passes_or_is_due_offers_nothing`).

`GET …/keep` draws the confirming screen (`Steps::confirms`), headed by the link's words, under the file's name, size and what it is shown as, or the release's name, with one filled button, "Keep it", which waits as "Keeping…", and "Back to the copy".
Its sentences say "DMM no longer judges it by its languages, and no upgrade replaces it.", or the first clause alone where the upgrade pass would not replace the file (ruling AD); "The library plays it for S02E03, in place of the copy it plays now." only while another copy's file holds a slot the keep would take (`languages::slots_to_take`; `the_screen_names_the_slot_only_when_another_copy_holds_it`), or only "The library plays it for S02E03." while the copy that slot names has lost its files, since that one does not play now; and "It still goes when nobody lists Breaking Bad (2008).", left out for a set DMM could not split (`a_set_dmm_could_not_split_does_not_say_it_goes`) and, logged at warn, while the copy's corrections cannot be read, since such a set cannot then be told.
Several films or episodes are joined with "and" in the first and "or" in the second, "Heat (1995), Ronin (1998) or S01E02" (`copy::joined`).
Its form carries the file's index and its path (`file` and `path`).
A file it cannot keep gets a sentence with 409 and no button: "The file no longer fails the language check.", "The copy's files have changed." for one that is gone, "The debrid service no longer lists this copy.", "The file is marked as bad.", "DMM never fetches this release again." or "DMM has not checked its languages yet." (`copy::nothing_to_keep`); one kept already gets "Kept." as a plain notice (`Steps::done_already`), with 200 and no button (`the_notices_follow_the_store`).
`POST …/keep` keeps the file, or every failing file of the copy, through `languages::keep`, under the admin's name and the request's time, and answers 303 to `?did=kept&file={index}` or `?did=kept`, whose page says "Kept." in the good colour while the store agrees (`keeping_a_file_stores_who_and_when_and_takes_its_slot`).
Sent again for a file kept already, it leads to the same address and changes nothing.
Sent for a file it cannot keep, it changes nothing and answers 409 with the copy's page and why:

- "Nothing was changed: the file no longer fails the language check." for a file that passes by now, which DMM can still replace for its kind or its points (`a_file_that_passes_or_is_due_offers_nothing`).
- "Nothing was changed: the copy's files have changed." for an index that names no file of the record, a path that is not the file at the index, or an index and no path (`a_form_for_a_file_no_longer_at_its_index_changes_nothing`).
- "Nothing was changed: the debrid service no longer lists this copy." (`a_keep_of_a_copy_no_longer_listed_changes_nothing`).
- "Nothing was changed: the file is marked as bad." for a mark as bad that covers the file, written before the keep or while it waited; the page's mark line names it (`a_keep_of_a_file_marked_before_says_it_is_marked`, `a_keep_refused_for_a_mark_written_meanwhile_says_it_is_marked`).
- "Nothing was changed: DMM never fetches this release again." where the row that covers the file came from "Never fetch this" (`Reason::TurnedAway`), which is no mark as bad (`copy::turned_away_for`, `a_keep_of_a_release_never_fetched_does_not_say_it_is_marked`).
- "Nothing was changed: DMM has not checked its languages yet." for a file still to be read (`a_file_that_passes_or_is_due_offers_nothing`).

An index that is not a number answers 404.

`GET …/unkeep` is the same screen, headed "Stop keeping it", saying "DMM judges it by its languages again, and replaces it when it finds a better release.", or the first clause alone where the file would pass or the upgrade pass would not replace it, with one filled button, "Stop keeping it", which waits as "Stopping…"; a file nobody keeps gets "No longer kept." as a plain notice, with 200 and no button, and a file no longer there "The copy's files have changed." with 409.
`POST …/unkeep` deletes the decision (`Store::stop_keeping`) and answers 303 to `?did=unkept&file={index}` or `?did=unkept`, whose page says "No longer kept." while no decision is left; nothing is read again, so the file is judged by its stored reading (`stopping_judges_it_by_its_stored_languages_with_no_new_read`).
Sent for a path that is not the file at the index, or with an index and no path, it changes nothing and answers 409 with the copy's page and "Nothing was changed: the copy's files have changed.".
Either post that cannot write the decision answers 503 and changes nothing, headed "Not kept" or "Still kept".
A screen, or the keep, that cannot read the languages or the decisions to keep a file answers 503, headed "Not read", with "The languages of this copy's files could not be read. Try again.", and one that cannot read the copy's marks, or reads a row of them that does not decode, with "Whether this copy is marked as bad could not be read. Try again." (`marks_or_keeps_that_cannot_be_read_answer_503`).
Both posts hold `AppState::run_gate` for reading, as the other routes that write do, so a move to another account does not rename the kept files while a decision is written (`a_keep_waits_for_a_move_to_another_account`).
The decision outlives the copy's record, so a copy removed and added back is still kept (`a_kept_copy_removed_and_added_back_is_still_kept`).

## A change of a title on one's own list

`pages/title.rs` also serves `/ui/title/{m|s}/{id}/change`, GET and POST, and `GET /ui/title/s/{id}/started` (rules 29, 30 and 36 of the re-match design).
They are a copy's change for a title on the viewer's own list that the viewer has started, named by the title and the episode and never by a copy (`correcting::Subject::Mine`).
Any signed-in user may use them; an admin's title page offers no link to them, since an admin has the copy's page.
A film's `…/started` answers 404.

`GET /ui/title/s/{id}/started` is headed "Which episode of Breaking Bad (2008) is something else?" and lists the episodes `may_correct` answers, under a heading for each season ("Season 1", and "Specials" for season 0), each a link "S01E02" to `…/change?item=S01E02`, with "Back to the title".

`GET …/change` draws, by its fields, the steps of a copy's change (under "A copy's page" above): the search, the season and episode of a show chosen for one episode, and the confirming screen.
Both pages draw these steps and their refusals with the same functions (`pages/steps.rs`), each with its own sentences, way back and heading (`steps::Words`).
It is headed "Change Skyfall (2012)", or "Change S01E02 of Breaking Bad (2008)" with `item=S01E02`, and every step leads back with "Back to the title".
The fields name the episode (`item`), the target (`to`, and `season`, `episode` and `last`) and the plan's fingerprint (`drawn`) only; `correcting::plan` finds the copy and the file the library serves the title or the episode from, so nothing the pages send or draw names a copy, a file, a release or a hash.
For a change of the whole title, the title itself is among the results without a link, "Breaking Bad (2008) · Show · DMM shows it as this now"; for one episode, the show is a choice, of another episode.
The season and episode step asks "Which episode of Breaking Bad (2008) is it?", filled in with the episode's own season and number.
"Not a film or an episode" is not offered, and `to=none` answers 404.
Each GET first asks `may_correct`, and answers 403 when the title is not on the viewer's list or they have no play of it, or when the episode named is not one they have a play of, or the title is a film; a read that fails answers 503.
It then asks `correcting::names_a_copy`, the part of `plan` that needs no TMDB, so a title the library serves from no copy DMM can name (rulings 18 and 19) is refused with its sentence on the first screen, before any search, and a release whose corrections row cannot be read with `Unreadable`.
The confirming screen's sentences are a copy's (`copy::sentences_for`), told to the viewer as an admin's are: their list is "your list", as other pages name it ("Spectre (2015) goes on your list and on Ada's and Lee's."), and their play "Your play of Skyfall (2012) moves to Spectre (2015).".

`POST …/change` runs `correcting::apply`, which checks again under the lock that the title is still on the viewer's list and the play still stored, and answers 303 to `/ui/title/{m|s}/{id}?did=changed&to={m|s}.{id}`, with `&item=S01E02` for one episode.
The title's page then says in the good colour "Changed: what DMM showed as Skyfall (2012) is now the film Spectre (2015).", or "Changed: what DMM showed as S01E02 of Breaking Bad (2008) is now S01E05 of Breaking Bad (2008).", only while the store holds a correction the viewer made to the title the address names, one made from that episode first and then the latest (`title::my_change_notice`).
A file corrected before keeps in its row what DMM showed before the first correction (decision 4), so the notice names the page's title as what DMM showed, and not the row's.
A season or episode that is not numbers answers 422 with the season and episode step, to a user who may change the title; anyone else gets the refusal, 403.
A refusal asks `may_correct` again: a read that fails then answers 503, logged at warn, and a user who may no longer change the title gets that refusal.
Otherwise it draws the confirming screen as it is now under its sentence, or the sentence alone, with no form, when the plan is refused as well.
When TMDB gave no answer, the screen has its sentence, 503, and no sentences of the change and no button, as a copy's does.
An episode set to the episode it is shown as is refused by `correcting::plan` as `NothingToChange` (ruling 21).

The refusals a member reads name no copy, no file and no release.
Only the refusal of a change sent says that nothing was changed:

| Refusal | Screen loaded | Change sent | Status |
|---|---|---|---|
| `NotAllowed` | "This is not on your list, or you have not started it." | "This is not on your list, or you have not started it, so nothing was changed." | 403 |
| `NoSuchCopy`: the library serves the film or the episode from no copy DMM can correct, or from more than one file (rulings 18 and 19), or the served tree is older than a correction | "DMM cannot tell which file in the library you watched. An admin can correct it." | "DMM cannot tell which file in the library you watched, so nothing was changed. An admin can correct it." | 409 |
| `StillChecking` | "DMM is still checking the library's copy of it. It can be changed once the check is done." | the same | 409 |
| `NotReadYet` | "DMM has not read the library's copy of it yet. It can be changed once it has." | the same | 409 |
| `Changed` | | "The library changed while this page was open, so nothing was changed. Look at it again." | 409 |
| `Unreadable`, also when a release that holds the title has a corrections row that does not decode | "Something DMM needs to read could not be read, so it cannot be changed now." | "Something DMM needs to read could not be read, so nothing was changed." | 503 |

`NoSuchEpisode`, `TmdbUnavailable`, `NothingToChange` and `Unsaved` take a copy's page's sentences, loaded and sent, which name no copy.

## Search

`pages/search.rs` serves `GET /ui/search?q=...&pages=...`.
The query is trimmed and cut to 100 characters, and the form shows it back, escaped by `maud`.
The form has the class `search`, by which `app.css` puts the label, "Search for a film or show", on its own line, the box and its button side by side, and the hint on a line of its own under them (`flex-basis: 100%`).
The hint, "A year after the title narrows the search: Dune 2021.", with a title a household knows, is a `p.hint` in the small dim text every hint has, and the box names it as its description (`aria-describedby="q-hint"`).
The box takes the focus (`autofocus`) unless the address points at a card on the page (`points_into`): a page past the first, `again`, `did` or `card`, which "More results", a list change and a refused one lead to with a card's fragment, since in WebKit the focus can win over the scroll to the card and leave the page at its top; the server decides it, so the page without the script does the same.
The box starts at 12 rem, grows to 28 rem at most, and gives way to its button below those 12 rem (`min-width: 0`).
While a search waits, the box starts from nothing (`flex-basis: 0` under the form's `aria-busy`), so the button, grown to hold "Searching…", stays on the box's line at every width the suite measures and the box takes the rest (under "Forms that wait" below).
An empty query shows only the form and asks TMDB nothing.
The form searches as the person types (under "Searching as the person types" below).
The page reads the library first, so a failed read answers 503 with "The library could not be read. Try again." and no TMDB request is made.
With nothing searched for, it reads the library only for the notice of a list change its address carries; a read that fails then costs the notice, and the form is drawn as ever (`a_failed_read_for_a_notice_draws_the_search_form_with_no_notice`).

A query that is an IMDB title number, `tt` and digits as `TmdbClient::find_by_imdb` checks it, or an address with no space in it that holds one between its slashes or in its query, is looked up with `TmdbClient::find_title_by_imdb`, one request to TMDB's find, whose answer holds the name, date, poster and overview a card needs.
The number of an episode or of a season, which TMDB's find answers with the id of its show (`show_id`), finds that show, with one request more, the show's own details (finding 46 of the follow-up).
The page then shows that title's card alone and makes no text search; when TMDB knows no title for the number, or the show an episode's number names, it says "Nothing matches that number. Try the title's name.".
A number of another shape, such as `tt12a34` or `TT30334316`, is searched for as text.
Any other query is searched for as typed, films and shows (`TmdbClient::search_page`).
When it ends in a year, four digits alone or in round brackets after at least one other word, from 1900 to five years past the request's own year (`year_search`), the page also searches for the words before the year with TMDB's year filter, `primary_release_year` for films and `first_air_date_year` for shows, since TMDB's text search matches titles only.
It still searches for the text as typed, so a title that ends in a year, as "Wonder Woman 1984" does, is found.
"Blade Runner 2049" ends in no year the page takes until 2044, so it makes only the text search.

The results come in TMDB's own order: for each search, its pages in order, and inside one search films and shows taken in turn by their place, the first film, the first show, the second film and so on, the rest of the longer list after the shorter one runs out (`in_turn`).
The year search's titles come before the text search's, a title two searches or two pages return is shown once, at its first place, so that no two cards share an id (`http::card_id`), and a result with no name is left out.
Nothing is cut and nothing is sorted by popularity.
The address's `pages`, from 1 to 5, and 1 when it is absent, out of range or not a number, says how many of TMDB's pages of 20 each search reads (`pages_of`, `MAX_PAGES`).
The page reads the first page of each search at once, which gives TMDB's `total_pages` and `total_results`, then at once every further page each search has up to `pages`, never one past TMDB's `total_pages`.

A search, an add, a title's page, its check of what can be fetched and a collection's page wait for TMDB no longer than `pages::TMDB_WAIT`, 15 seconds, which `UiService` holds and hands to the pages in `Ctx` (`Ctx::tmdb_wait`), so a test can make it short (finding 47 of the follow-up, and for the check fix round 1 of task 13, F-1).
Setup's library step, its finished titles screen and "Finish setup" read TMDB for every title with no such bound.
The requests of one view share one deadline, 15 seconds from the first, and so do TMDB's find and the read of the show it names.
When TMDB's find fails or has not answered by then, or the first page of any search has not, the page says "Search got no answer from TMDB. Try again in a minute." and shows no results.
When a later page fails or has not come by then, the view keeps what it read: it is drawn as the view of the most pages every search answered whole (`Found::drawn`), a search that answered every page it has counting as whole for any number, with the cards, the count, the landing and the link of that view, and above the count, in the problem colour, "Search got no answer from TMDB for more results. Try again in a minute." (`p.problem`, half a step above the count).
"More results" then leads to one page more than the view drew, which asks TMDB again; a card's way back still carries the `pages` the address asked for.
When that page more is the address the view was asked with, as when a view of two pages drew one, the link would differ from the page's own address only by its card's fragment, which a browser scrolls to without asking for the page again, so it carries `again=1`, which the page reads as nothing; a view whose address carries `again` leads back without it.
A request the bound drops keeps the place it reserved in the client's pacing, as one of a view the person left does, and the client's own tries and the background jobs are not bounded.
Only reads from TMDB are bounded: the stubs the view writes, and anything else the page writes to the store, are written whatever the time.
With TMDB not answering at all, a search, an add and a title's page each took 15.0 seconds against a loopback stub that never answers, where before the bound they took 252.8, 253.5 and 252.7 seconds, the client's ten tries of 10 seconds with its waits between them.

When every search answers with nothing, the page says "Nothing matches that. Check the spelling, or try the title in its original language.", and for a query that ends in a year, which the year search has already narrowed, "Nothing matches that. Try it without the year, or in its original language." (finding 46 of the follow-up).
While TMDB has a page past those drawn of any search and fewer than five are drawn, a `div.search-more` under the list holds a line, "Showing 40 of 3,004 titles that match.", and "More results", a paragraph that is one link (`p.alone`).
The block has a class of its own so that its rules space nothing else, a title's overview among them (finding 50 of the follow-up).
The line counts the cards drawn against the sum of TMDB's `total_results` for the searches made, films and shows, so a title two searches return counts twice in the sum.
"More results" carries the Search button's waiting words, "Searching…", in `data-busy`, which `app.js` shows while the page it leads to is read (finding 45 of the follow-up, under "Page frame" below).
"More results" leads to the same search with one page more and lands, by its card's id, on the last title before the first new one: the last card the view draws from the first search that has a page past those drawn, the year search before the text search, or from a search before it (`Found::landing`).
With one page more, that search's new titles follow that card, since a search's part of the list only grows at its end while every page but the last holds 20, and the cards' own `scroll-margin-top` puts it 1 rem below the window's top, as far as the page can scroll.
For a query with no year, or one whose year search has no page more, that card is the last of the list, so the person goes on from the title they saw last.
For a query with a year whose year search has a page more, it is the last title of the year search's part, in the middle of the list: the year's new titles follow it, and below them stand again the titles of the text search, which the person has seen; when the text search has a page more too, the same press reads it, and its new titles stand at the end of the list, where nothing points to them (finding 48 of the follow-up).
When the view draws no card up to the end of that search's part, the link has no fragment.
The view asks TMDB nothing for the landing.
With five pages drawn and more left, the line says "Showing the first 200 of 3,004 titles that match. Add the year to narrow the search.", and there is no link; for a query that ends in a year it leaves out the second sentence, since the year is there already.
When every page is read, the page draws neither.
The line is in the small dim text of a secondary line, and the block stands 1.5 rem below the list.

The requests of one view go through the client's own pacing, one every 100 ms whatever else uses the client.
A first page is two requests, films and shows, or four with a year search, and five pages of a search with a year are twenty.
The collections add one request, and one more for each collection shown, four at most whatever the pages.
Against the unit tests' loopback stub, which answers at once, with one view after another through one client, five pages of a search with a year took 1.93 seconds, then one page of a search with a year 0.38 and one page with no year 0.20; each view after the first includes up to 100 ms of pacing after the last request of the view before.
A year search doubles a view's requests, and each further page adds two requests, films and shows, 200 ms, for each search made.

A result the library holds or a list names gets the library's own card, so a result the viewer lists shows their progress as it does in the library.
Any other result gets a card with the status `NotInLibrary`, built from the result, and its poster goes through `model::poster_file` as a stored record's does.
A result with no title record gets one written from the result: title, year, poster path and overview, with `fetched_at` 0, so its page and poster work and `ensure_title` refreshes it on first use.
A record that exists is never written over: the stubs of a view, up to 400, go through `Store::put_titles_if_absent`, which checks each in the one write transaction that writes them all, so a record a refresh wrote meanwhile stays and the view commits once.
A stub that nothing names later (no copy, entry, left record, leaving time or fetch miss) is deleted by the scan loop's daily maintenance, unless it holds an IMDB id (`store.md`), and no stub holds one.
That maintenance runs in the first scan tick, once a day is up, that gets as far as it: a tick ends before it while no provider token or TMDB key is set, when the listing fails or is an empty one the loop does not trust, and while a move to another debrid account waits, so while any of those lasts the stubs stay.
Until then each stub is a row of the `titles` table that every page decodes when it reads the library (`Store::all_titles`).
When a record was written, the library is read again so that the card of a title it holds uses the new name.
Each card's buttons carry `back=/ui/search?q=`, the percent-encoded query, `&pages=` past the first page, and the card's id as the fragment, so the add returns to the same search, with as many pages, at the same card, which holds the notice.
The page changes no list: the add button posts to `/ui/list/add`.

### The collections a search shows

Above the films and shows the page draws the TMDB collections whose name holds the words typed (`ui/collection_search.rs`; rules 11 to 17 of `docs/superpowers/specs/2026-12-22-collections-design.md`).
`find_collections` asks TMDB's search for collections once, for the query without the year it ends in, keeps in TMDB's order the first three whose names match, and asks for those together how many films each has (`at_most_three_collections_are_shown`).
A collection of one film, or of none with a name, is then left out, and no fourth is looked for in its place (`a_collection_of_one_film_is_not_shown`).
A query that is an IMDB number asks for none.

`names_every_word` decides whether a name matches.
A typed word counts as held when the whole of it is one of the name's words, or a part of one between punctuation, or when each of its own parts is, so "spiderman", "spider man" and "spider-man" all find "Spider-Man Collection".
The words are compared as titles are (`identification::normalize_title`), so case and accents do not count, and "&" is the word "and".
Punctuation typed on its own is no word, and a query with no word in it finds no collection.
TMDB itself also answers "dune" with The Princess Diaries Collection, which this leaves out.

The collections are found beside the films and shows, within the same bound, `Ctx::tmdb_wait`, and the first requests for films and shows take their places in the client's pacing before theirs.
Once the searches for films and shows have ended, the collections have two seconds more, or until that bound when it comes sooner, and what has come by then is shown (`collection_search::out_of_time`, `films_that_came_do_not_wait_long_for_the_collections`).
One whose count fails or does not come in time is drawn without it, and when the search for collections fails the page is as it would be with none, with a warning in the log and no word on the page (`a_search_for_collections_that_fails_costs_no_films`).
When the films and shows fail, the page says so at once, waits for no collection and shows none (`films_that_fail_say_so_whatever_collections_came`).
When only collections match, their list stands alone, with no view switch and without "Nothing matches that.".

`collection_list` draws them as `ul.collections`, a row for each: a poster 3 rem wide at `w185`, the name as a heading, and "Collection · 3 films, 2017 to 2025", or "Collection" with no count.
The name and the poster lead to the collection's page, and the poster is kept from a keyboard and a screen reader, as a card's is.
The name's link is as high as a target, 32 pixels with a mouse and 44 under a thumb.
The list has no class of a title list, so Grid and Rows leave it alone.
A row stores nothing: only the collection's own page writes records for its films.

### Searching as the person types

The Search page's form and a change's search for the right title (`steps::Steps::search`, for `/ui/copy/{id}/change` and `/ui/title/{m|s}/{id}/change`) carry `data-live="results"`, and no other form does.
Every load of either page draws the results region, `div#results`, after the form, empty with nothing searched for, and beside it the line that announces, `p.said#results-said` with `aria-live="polite"`, always empty (`title_search::results_region`).
The region holds what the page drew as results: the collections, the view switch, the cards and "More results" on the Search page, the links on a change's search, or the sentence drawn in their place.
Its `data-said` is the sentence a screen reader hears once `app.js` draws it: "1 result." or "12 results." (`title_search::results_said`), counting the cards on the Search page and the lines on a change's search, the title the change would change nothing to among them; where the results are a sentence in place of a list, it is that sentence, `UNAVAILABLE` or what nothing matching says.
With collections above the cards the Search page counts them first: "1 collection, 5 results.", or "2 collections." when no title matches (`search::said`).
`app.css` keeps the line out of sight and out of the page's flow (`.said`: absolute, one pixel square, clipped), so a screen reader still reads it.
The wording checker reads `data-said` with the page's text.
The Search page's notice of a list change under its heading stays outside the region, as before, and `app.js` takes it away when it draws a region.

`app.js` waits until the box has not changed for 400 ms and holds at least two characters once trimmed, then asks for the form's own address with the form's fields, the carried hidden fields of a change among them, the query trimmed (`fetch` with `credentials: "same-origin"` and `redirect: "error"`, so a redirect to sign-in is a failure).
An address on another origin is never asked.
Words equal to those whose results the page shows, or to those already on their way, ask nothing.
A 200 answer of type `text/html` that holds a region of the same id has that region put in place of the page's, its `data-said` moved into the line (emptied first, then given the sentence 100 ms later, so the same sentence twice is announced twice), the notice under the heading removed, and the address replaced with the one asked for (`history.replaceState`).
Anything else, a failed request, a redirect, another status, another type or an answer with no region, leaves the page as it was.
The answer is read with `DOMParser`, and only its region is taken in, with `document.adoptNode`.
This is the only place `app.js` reads markup: the owner allowed `DOMParser` for this search on 15 December 2026, for the service's own answers to it alone.
Everywhere else the script puts text in as text (`textContent`), and `innerHTML`, `outerHTML`, `insertAdjacentHTML`, `createContextualFragment` and `document.write` stay out of it, since each turns a string into markup in the live page, where a name or an overview from TMDB that holds markup would run as the page's own.
The parsed answer is a separate document whose scripts never run, and the region adopted from it is markup the service drew and escaped.
The test `the_script_puts_what_is_available_in_as_text_and_parses_markup_only_in_the_live_search` (`pages/title.rs`) keeps `DOMParser` to one use, between the block's `// Search as the person types (begins).` and `(ends).` comments.
A box emptied empties the region and takes the query out of the address, asking nothing.
A change of the box stops a request on its way for other words, a newer search stops an older one, and a turn number drops any answer that is not the newest, so an answer for words no longer in the box is never drawn.
Every newer turn also aborts the request, so an older answer cannot reach the turn check in practice: the check stays as a guard, and no test reaches it.
Nothing is asked between `compositionstart` and `compositionend`; the end of a composition starts the wait.
While a request is on its way the form is `aria-busy` and the Search button shows "Searching…" by the same functions a press uses (`showWaiting`, then `atRest` once the answer is drawn or the request fails); the buttons are not marked `aria-disabled`, since a press still sends the form.
A request on its way waits a minute at most, the press's `GIVE_UP`, kept in the press's `timers`; then it is stopped and the form is at rest.
The press's own minute clears one a live search left, so it never puts a form being sent at rest.
A `submit` of any form, and a click that follows a link in this tab (the main button, no key held, no other target or `download`, not a move within the page), stop every live search on the page, the wait and the request on its way, so no answer is drawn and the address is not replaced while the next page loads; a live form that was waiting is put at rest, but the one being sent keeps the press's waiting look.
A form already sent asks nothing.
`beforeunload` is not used, since in Firefox it keeps the page out of the back-forward cache.
When focus was inside the old region as an answer is drawn, it goes to the box, with the caret at the end, since the element it was on is gone.
On `DOMContentLoaded`, and after a `pageshow` from the back-forward cache, a box whose trimmed words differ from those whose results the page shows, as when a browser puts typed words back on a reload or a Back, is searched as if the words were typed.
A `pageshow` from the back-forward cache first stops the wait and the request on its way and puts the form at rest.
Search waits at every pause, so on these forms the script gives it at rest a least width of what "Searching…" needs: it measures the button with those words in place of its own and sets `--waiting-width` on it, which `app.css` takes as its `min-width`, and sets `--box-basis` to `0px` on the form, the basis the box has while the search waits, so that the wider Search shares the box's line on a narrow screen too.
It measures once the page's stylesheets have loaded (each `link`'s `sheet`, or its `load` event): WebKit can run the deferred script before `app.css` applies, and a button measured then has WebKit's own padding, 18 pixels narrower than the one `app.css` gives it, so the box gave way while a search waited.
A stylesheet that fails to load leaves Search as wide as its own words.
The width tests in `live-search.spec.js` hold `app.css` back half a second, so that in WebKit the script always runs first.
Nothing on the form moves while a search waits, typed or pressed; `busy.spec.js` holds these buttons at rest to the width their waiting words need, and every other waiting button to its width without the script.
Without the script the button is as wide as its own words, and the box's basis is 12 rem.
A region drawn is set up as a page that loads is (the view switch shown, the chosen view applied, a poster that failed marked), by a `dmm:drawn` event the region sends.
Each card's add, keep and remove carry the way back of the search drawn, so a change from a card comes back to it.
Without the script nothing of this happens, and the pages are as before.

## A collection's page

`pages/collection.rs` serves `GET /ui/collection/{id}`, the films of the TMDB collection `id`, to every signed-in user (rules 3, 4 and 10 of `docs/superpowers/specs/2026-12-22-collections-design.md`).
An `{id}` that is not made of digits only or does not fit a `u64`, anything after it, and any other method answer 404 with the "Not found" page and ask TMDB nothing (`a_collection_tmdb_does_not_know_is_not_found`).
The page reads the library first, as the Search page does, so a failed read answers 503 with "The library could not be read. Try again." and no TMDB request is made (`a_library_that_cannot_be_read_asks_tmdb_nothing`).
It then asks TMDB once, `TmdbClient::collection`, for no longer than `Ctx::tmdb_wait`, on every load: DMM keeps no copy of a collection.
An error `tmdb_client::error_is_permanent` holds for, such as the 404 for a number TMDB does not know, gives the "Not found" page.
Any other error, an answer with no list of films among them, and no answer in time give a 503 headed "Not read" that says "TMDB gave no answer, so this collection could not be read." with the link "Try again." to the same page (`a_collection_tmdb_gives_no_answer_for_says_so`).
When a list change led there, that page draws its notice under the heading, from the library it has read, and "Try again." keeps the notice's fields and leads to the title's card (`an_add_is_still_said_when_tmdb_gives_no_answer`).

The heading is TMDB's name, or "Collection" when it gives none.
Under it stand `films_line`, such as "3 films, 2017 to 2025", and TMDB's summary when there is one, then the view switch and the films as `TmdbClient::collection` orders them, in order of release (`tmdb_client.md`).
`films_line` counts every film and takes the years from those with a date: "2 films, 2019" when all are of one year and "3 films" when none has a date (`films_line_counts_the_films_and_gives_their_years`).
A collection with no film left says "TMDB lists no films in this collection." and draws neither the line, the view switch nor a list.
Each film's card is the one the Search page draws (`search::card_for`), and a film with no title record gets one from TMDB's answer, by the same `search::with_records`, which never writes over a record (`a_film_with_no_record_gets_one_and_a_stored_record_stays`).
The daily maintenance deletes such a record when nothing names it, as it deletes a search's.
Each card's buttons come back to `/ui/collection/{id}` at the card, and the notice of the change is drawn as on the other pages with cards (under "Watchlist page and list routes" above).
The page belongs to no entry of the navigation: a film's page and a search lead to it.

Between the line of years and the summary stands the page's one filled button, which adds the films the viewer neither lists nor has watched (rules 5 to 9 of the design).
It counts them: "Add the 3 films not on your list", or "Add the film not on your list" for one (`the_button_counts_the_films_it_adds`).
When it leaves out a film the viewer has watched and does not list, it says "Add the 2 films you have not watched or listed"; that film keeps "Add to my list" on its card, since adding it starts a rewatch.
A film is watched when `Library::viewer_progress` gives `Stage::Watched`, so one stopped partway is counted.
With no film left there is no button.
When the viewer's watch state cannot be read, "Your progress could not be read just now." stands in its place in the problem colour, since the page cannot tell which films to leave out (`with_the_watch_state_unread_there_is_no_button`).

The form posts the ids it counted, joined by commas in `films`, to `POST /ui/collection/{id}/add`, so a press adds those films whatever TMDB lists by then, and asks TMDB nothing about the collection (rule 7).
A `films` that is missing or empty, names more than 500 films or holds anything that is no id answers 400 and adds nothing.
`watchlist::add_films` puts them on the signed-in user's own list:

- It reads each film's title record.
  A film whose record is gone, as after the daily maintenance deleted it, is read from TMDB (`titles::ensure_title_within`), four films at a time within one `Ctx::tmdb_wait` for all of them, and the first film with no record ends the reads (`a_press_reads_missing_films_a_few_at_a_time`).
  When one gives no record, the press answers as an add does, 404 with "That title could not be found, or its details could not be read. Try again.", and adds none of the films (`a_press_that_cannot_read_a_film_adds_none`).
- Under `users::user_changes_guard` it reads the lists and leaves out the films already on the list, whose entries stay as they are.
  It then reads the user's watch state as the page does (`Store::watch_of_user`); a read that fails, or a row that does not decode, answers 503 and adds nothing (`a_press_that_cannot_read_the_watch_state_adds_none`).
- It makes each entry as an add does (`watchlist::ui_entry`), so a film watched since the page was drawn counts watching from now, and writes them all with one `Store::apply_list_changes` (`a_press_makes_one_commit_for_all_its_films`).
- What follows an add follows once for all of them (`watchlist::write_adds`, which an add of one title goes through too): a line in the log for each film, their fetch misses cleared in one write, and one wake of the reconcile job and the episode monitor.
  The write and what follows it run in a task of their own, so they are finished when the browser goes away in the middle (`a_press_whose_browser_goes_away_is_finished`).

There is no button for more than 500 films, since its press would be refused (`there_is_no_button_for_more_films_than_a_press_adds`).

The press leads back to the page with the films it added in `added`, and the page says "Added 2 films to your list." in the good colour under its name.
It says so only while every film the address names is on the viewer's list and all were added at one time, as the films of one press are, so an address made by hand cannot name films added on other days (`the_notice_counts_only_films_that_are_on_the_list`, `the_notice_names_only_films_added_together`).
An empty `added` says "Those films were already on your list, so nothing changed.", while the viewer lists a film of this collection (`the_notice_that_nothing_changed_needs_a_film_of_the_collection_on_the_list`).
The page TMDB gives no answer for draws the first of these notices and not the second, since it does not know the collection's films; "Try again." keeps both (`a_press_is_still_said_when_tmdb_gives_no_answer`).

## About page

`pages/about.rs` serves `GET /ui/about` to a signed-in user; anyone else is sent to sign-in first, as for any other page.
It holds the credits TMDB asks for.
TMDB's API terms of use (section 3) require its logo and a notice "prominently in or on Your Application", and its developer FAQ asks for the attribution to be in an "About" or "Credits" type section.
The page shows the logo, linked to `https://www.themoviedb.org`, and the notice in the terms' wording: "This application uses TMDB and the TMDB APIs but is not endorsed, certified, or otherwise approved by TMDB."
The logo is `static/tmdb.svg`, TMDB's "Alt short (blue)" from its logos page, shown 20 pixels high so that it stays less prominent than the page's own heading, which the terms also ask.
The file's one style rule is written as a `fill` attribute, because the policy the file is served under allows no inline style; a test keeps a style rule or a script out of it.
It opens with the full name once, "DebridMovieMapper (DMM) serves the films and shows kept at the debrid service as a library for a media server, and keeps that library by its users' watchlists.", and says DMM after that.
The page also gives the version, names the other services the UI's data passes through, as "DMM works with Real-Debrid or TorBox as the debrid service, finds releases through a Torrentio addon, and can read watch state from Jellyfin. Trailers open on YouTube.", with a line that none of them is affiliated with the service, and says where the licence texts of the compiled-in libraries are (`THIRD-PARTY-NOTICES`).
None of those other services asks for attribution in the API documents and terms that could be read in November 2026; TorBox's terms page could not be read.
The footer of every page drawn for a signed-in user links here, so the notice no longer stands on each page; a page drawn for nobody has no footer (under "Page frame" below).

## Forms

`http::read_form` reads a form body of at most `MAX_FORM_BYTES` (64 KiB) through `http::read_body`, which reads any request body through `http_body_util::Limited`.
A body whose declared length is over the limit is refused before any of it is read, and one with no declared length is refused at the chunk that crosses the limit, so a large body is never read to its end.
Either answers 413.
A body that cannot be read, is not UTF-8, or holds a field that is not UTF-8 once its percent escapes are decoded answers 400.
`form_urlencoded` turns such an escape into U+FFFD, so a field holding U+FFFD is refused.
`Form::get` returns a field's first value and `Form::all` every value, in the order sent.
`Form::title` reads the `media_type` (`m` or `s`) and `tmdb_id` (digits only) fields as a title, and gives `None` when either is missing or wrong.
`http::media_code` gives the `media_type` value a form sends for a title.
`MAX_SETUP_FORM_BYTES` (2 MiB) is the limit for the setup library step, which sends a choice for every title in the library, and for the two finished titles forms, which send one field for every title they offer.
A form that cannot be read answers with `pages::form_error`, whose page says "The form sent was larger than this page accepts." or "The form sent could not be read." and links back to the page the form came from.
The link is "Back to the settings.", "Back to the users." or "Back to the finished titles." on those pages, and "Back to setup." on setup, where nobody is signed in and sign-in would lead to setup anyway.
Sign-in's leads back to the sign-in page, "Back to sign-in.".
A list route's leads to the form's `back`, "Back to the page you came from.", when `safe_back` accepts it, and otherwise to the watchlist, "Go to your watchlist.", as it does when the form itself could not be read.
`http::cookie` returns a cookie's value from the first pair that names it, across every `Cookie` header.

### Forms that wait

A form whose request waits on another service carries, in `data-busy`, the words its pressed button shows while it waits (finding 6 of the audit), and `app.js` shows them (under "Page frame" below).
The words are written where the form is drawn, and the wording checker reads them with the page's text.
These forms carry them:

| Form | What it waits on | Words |
|---|---|---|
| Search (`GET /ui/search`) | TMDB | "Searching…" |
| A copy's search for the right title (`GET /ui/copy/{id}/change`) | TMDB | "Searching…" |
| A copy's season and episode form (`GET /ui/copy/{id}/change`) | TMDB, for the show's details and the season's episodes | "Checking…" |
| A copy's "Change it" (`POST /ui/copy/{id}/change`) | TMDB, and the library's records | "Changing…" |
| A copy's "Remove the correction" (`POST /ui/copy/{id}/undo`) | The library's records | "Removing…" |
| A copy's "Mark as bad" (`POST /ui/copy/{id}/bad`) | A keep, a dedup pass or a prune under way, which can last as long as the pass's deletes; then the lists and the library's records, to say what DMM does next | "Marking…" |
| A copy's "Keep it" (`POST /ui/copy/{id}/keep`) | The languages, the marks and the slots, before it writes the decision and the slots | "Keeping…" |
| A copy's "Stop keeping it" (`POST /ui/copy/{id}/unkeep`) | The store, which deletes the decision | "Stopping…" |
| The search for what a title on one's own list really is (`GET /ui/title/{m|s}/{id}/change`) | TMDB | "Searching…" |
| Its season and episode form (`GET /ui/title/{m|s}/{id}/change`) | TMDB, for the show's details and the season's episodes | "Checking…" |
| Its "Change it" (`POST /ui/title/{m|s}/{id}/change`) | TMDB, and the library's records | "Changing…" |
| Sign in | Jellyfin, for a linked user's password | "Signing in…" |
| "Add to my list", on a card or a title's page, and an admin's "Add" to another user's list | TMDB, for the title's details | "Adding…" |
| "Put back", on My watchlist | TMDB, for the title's details | "Putting back…" |
| A collection's "Add the 3 films not on your list" (`POST /ui/collection/{id}/add`) | TMDB, for each film whose record is gone | "Adding…" |
| The Settings page's debrid service and release search, TMDB and Jellyfin saves | the test of the connection (rule 12), when the save makes one | "Saving…" |
| The confirmation of a move to another account or server | the library, for up to 45 seconds, or Jellyfin | "Moving…" |
| The users page's "Add user", where a Jellyfin account can be chosen | Jellyfin's accounts and the new user's watch state | "Adding…" |
| The users page's "Link", also of "Not linked" | Jellyfin's accounts and the account's watch state | "Saving…" |
| Setup's admin step, where a Jellyfin account can be chosen | Jellyfin's accounts | "Saving…" |
| Setup's users step's "Add user", where a Jellyfin account can be chosen | Jellyfin's accounts | "Adding…" |
| Setup's connections screen | the tests of the connections | "Testing the connections…" |
| Setup's library step, both of its buttons, and its finished titles screen | a watch reading from Jellyfin and TMDB | "Saving…" |
| Setup's confirmation, "Finish setup" | a watch reading, and which Jellyfin server is in use | "Finishing setup…" |

A search made as the person types waits with the same words and the same look, on the form's Search button (under "Search" above).
"More results" on the search page, a link and not a form, carries "Searching…" in `data-busy` too, since the page it leads to reads every page of the view from TMDB again, as Search does (finding 45 of the follow-up).
Each title found by a copy's search for the right title (`GET /ui/copy/{id}/change?…&to=…`) is a link too, and carries "Checking…", since the screen it leads to reads the title from TMDB to draw what the change does.
"Saving…" is true also of a Settings save that tests nothing, such as a save of the release search alone, and of a choice of "Not linked", which reads nothing from Jellyfin.
No other form carries them, since none of these waits on anything outside DMM: signing out, keeping and removing a list entry, the Settings page's saves of values and its "Dismiss", the users page's role, password, "Clear password", "Give them to" and remove forms, setup's "Back", users step's "Remove" and going on, and settings screen, and the Finished titles page.
"Add user" with no Jellyfin, or while its list cannot be read, offers no account, and so waits on nothing.

A waiting button waits for a minute at most (the small fault the follow-up files under finding 6): after 60 seconds with no new page, as when the person stopped the request in the browser, `app.js` puts the form back as a restore from the back-forward cache does, and it can be pressed again.
The request can still be running then, and a second press sends a second request.
Each timed form's handler answers a second request without harm: a search shows its results again; a second sign-in makes a second session; a second "Add to my list", admin's "Add" or "Put back" finds the title on the list and says that nothing changed (`ListDone::Had`), and so does a second press of a collection's button; a Settings save of values already stored saves nothing and says so, and one that names another account or server asks for a confirmation again; a confirmation of a move can be used once, so a second says it can no longer be used; a second "Add user" is refused as a name already in use, under the lock every user change holds; a second "Link" finds the user changed meanwhile and writes nothing, or, once the first has finished, finds the account already linked; and setup's admin step, users step and connections screen run one after another under the draft lock, so a second admin keeps the admin's id, a second user is refused for the name, and a second save of the same connections tests them again and changes nothing.
Setup's library step (both buttons), its finished titles screen and "Finish setup" carry `data-busy-long` beside `data-busy` and get no timer: they read Jellyfin's watch state and TMDB for every title, which can rightly take minutes, and a button back at rest meanwhile would read as a failure.
A stopped request on one of them still needs the page loaded again.
A search, "More results", an add, "Put back", a title's page, its check of what can be fetched and a collection's page wait for TMDB no longer than `pages::TMDB_WAIT`, 15 seconds, and then answer as when TMDB fails (under "Search", "A title's page" and "A collection's page" above); setup's library step, its finished titles screen and "Finish setup" read TMDB with no such bound.
Before the bound, a search, "More results", an add and "Put back" held their page for about four minutes while TMDB did not answer (`TmdbClient::fetch_with_retry`, ten attempts of up to 10 seconds with waits between them), and their buttons went back while the request still ran.
A request still runs when its button goes back only while Jellyfin is slow, whose client gives each request 30 seconds and a reading of a user's watch state takes several, or while a Settings save of a token for another account lists that account, within `connections::LIBRARY_IN_BOUND`, 60 seconds, after its test; a test of a connection ends within `connections::TEST_BOUND`, 15 seconds, and a move to another account within `account_move::SWITCH_BOUND`, 45.

While a button waits it shows those words at the height it had and at least as wide; "Page frame" below says how.
Seven buttons have waiting words longer than their own, and each grows by the same amount at every width and in every project, to within a tenth of a pixel: Search by 37 pixels, an admin's "Add" to another user's list by 28, "Link" by 31, "Put back" by 31, the users page's "Add user" by 2, setup's "Next: users" by 102 and "Finish setup" by 37.
The others keep their width.
Where nothing at a button's left can give way, its left edge stays where it was; where a select or a text box of its form can, the edge moves left by no more than the button grew.
The search box gives way by 37 pixels at 320, 360 and 480 pixels wide and by 10 at 600, and the select of an admin's "Add to the list of" by 28 at every width.
A users row's select gives way by 31 wherever "Link" stands beside it, as at 320 to 768 pixels, where the table is drawn as blocks, and on a desktop's window of 1280; from 769 to 1024 "Link" is on a line of its own under the select at rest, and grows to its right.
Nothing outside the form moves: in the users table every cell starts where it did, in every row, since the form of "Link" is held at no more than the width its controls take at rest.
One row still wraps for the wait, in all four projects: "Put back" on My watchlist at 360 pixels, which stands in a line of running text and goes to the next line as a word would.
The browser suite measures each of these at 320, 360, 480, 600, 768, 769, 900 and 1024 pixels.

## Page frame

`html::layout(title, user, active, body)` renders a whole page: the stylesheet and the deferred script, the bar, `body` in `<main>`, and, for a signed-in user, a footer that names DMM and links to the About page.
Every page's `<title>` is `title` and " · DMM", as "My watchlist · DMM" or "Sign in · DMM" (finding 43 of the follow-up).
With a signed-in user the bar (`header.bar`) starts with "DMM" in plain text (`p.dmm`), then the navigation lists My watchlist first, then Library and Search, then "Menu", an empty `details` (`details.menu`) whose `summary` says "Menu", then the group it opens (`div.rest`): Users, Finished titles and Settings for an admin, then the user's name and a Sign out button.
The entry for `active` is marked `aria-current="page"`, inside the group as in the row.
One markup serves every width, so no link is drawn twice, and the stylesheet decides what shows (finding 36 of the follow-up, and below): above 48 rem the bar is one row with no "Menu" and the group's controls in it; up to 48 rem the row holds the three pages and "Menu", DMM's name moves to the footer, and the group shows under the row only while "Menu" is open.
The footer is `<p><span class="dmm">DMM</span> <a href="/ui/about">About</a></p>`, and its "DMM" shows only up to 48 rem.
A page without a user, such as sign-in, a setup screen or an error page drawn with no session, has no bar and no footer, since the About page needs a session and would lead back to sign-in or to setup (finding 8 of the audit), and names DMM in plain text above its heading, in a `header.plain` where the bar would stand.
DMM's name is never a link, and the pages have no logo.
No page is drawn for a user before setup is finished, so the footer's link only ever leads to the About page.
`maud` escapes every value, and no page passes anything from a request, a user name or a title through `PreEscaped`.
A signed-in page is handed a `Ctx`: the `AppState`, the request's reading of the configuration (`config`), the user, the request's time, the scheme and host the browser used (`origin`), the poster cache, the availability checks, the moves waiting for a confirmation, and how long the page waits for TMDB (`tmdb_wait`, `pages::TMDB_WAIT`, which a test sets shorter with `UiService::with_tmdb_wait`).

`app.css` gives the navigation bar, a centred sign-in card and readable defaults, and follows the browser's light or dark preference through `prefers-color-scheme`.
Above 48 rem the bar is one row, as it was before finding 36 of the follow-up: `details.menu` is not drawn and `div.rest` is `display: contents`, so its controls stand in the row and the person's name and Sign out sit at its end.
With the household's names it is one row from 769 pixels, 51 pixels high with a mouse.
Up to 48 rem (`@media (max-width: 48rem)`, the tables' breakpoint) the bar's "DMM" is not drawn, the footer's is, and the row holds My watchlist, Library and Search, 0.75 rem apart, and "Menu" at its end (`margin-left: auto`), which fits a window of 320 pixels with My watchlist in the strong weight; the group is a column of lines 0.5 rem apart, drawn only while `details.menu[open] ~ .rest`, the group following the `details` in the markup, so no script, `:has()` or `::details-content` is needed.
The breakpoint is 48 rem and not the targets' 40 because an admin's full row needs about 725 pixels, with DMM's name set apart: with "Menu" at 40 rem, an admin's bar on a desktop window of 660 to 700 pixels was two rows, 91 pixels high.
The size of a target keeps its own breakpoint, so on a desktop window between 40 and 48 rem the row and the group hold controls of 32 pixels.
"Menu" has a control's edge and corners, the view switch's small text, the least height of a target and the pages' focus ring, and takes the pressed view's band while open; WebKit's own triangle on a summary is not drawn.
Closed, the bar is 61 pixels high on both phones, for an admin and for a member, where the admin's was three rows, 165 pixels, and a member's two, 113.
Axe, with every rule it runs by default, over the bar's element (`header.bar`), finds no violation and leaves nothing incomplete in any of the four projects, with "Menu" closed and open on a phone's window, and closed on a desktop's (`frame.spec.js`); its `summary-name` rule passes on "Menu", so the empty `details` is nothing axe speaks against.
What a screen reader says of it is beyond what a spec can see.
Above 48 rem the bar stands DMM's name 2 rem (`--space-6`) from the first link, where the links stand 1 rem apart, so that the name does not read as one more link.
Up to 48 rem the group's line of the person's name and Sign out is no wider than the bar, and the name breaks anywhere (`overflow-wrap: anywhere`), so a name of one word up to the 40 characters a name may have does not push the page sideways at 320 pixels.
Sign out's form does not shrink (`flex-shrink: 0`), so beside such a name "Sign out" keeps its one line, about 93 by 44 pixels, where it broke into two lines of 66 by 58.
Every colour is a token at its top, defined once for the light theme and once for the dark one, and no rule below the tokens names a colour of its own.
The radii, the spacing steps and the text sizes are tokens there too, defined once for both themes; below the tokens every radius is a radius token, 0, or `50%` for an initial's circle, every margin, padding, gap and inset a spacing step, 0 or `auto`, and every text size a step of the type scale, but for a form control, which takes the size of the text around it.
A scroll margin is held to the spacing scale too, but for that of a notice in a card, the window's height less 14 rem, or less 6 rem on a low window (under "Library page and posters" above).
The least height of what can be pressed is one of two target tokens: `--target-mouse`, 2 rem (32 pixels), and `--target-thumb`, 2.75 rem (44 pixels), which `@media (pointer: coarse), (max-width: 40rem)` gives on a narrow screen or under a finger (finding 3 of the audit).
They hold for a button, a text box, a select, a navigation link, the bar's "Menu", a filter, the view switch, the label of a tick in a table (`label.cell`) or among a setting's fields, and each link that stands alone outside a sentence: a table's link (the users table's Remove, a finished title's name), the link beside a button in `.actions`, a paragraph that is one link (`p.alone`: the way back on the page that confirms a move and on the page a move to another Jellyfin server ends on, setup's "Try again" and "Check the connections.", and the search page's "More results"), a title found by a copy's search (`.picks`), an admin's line under "What the library holds" (`.holds`), the availability link, the trailer, the TMDB logo on the About page, and the footer's About.
Under that media query a filter's sides are 1 rem, a step wider, so that "All" stays wider than it is high.
Each such link is an `inline-flex` box with its words in the middle, which a least height reaches; the size comes from that and from padding, never from a larger text.
A card's name is the one link that stands alone and has no least height: it is as high and as wide as its words, since the card's poster, a link to the same page and at least 44 by 44 (144 by 216 pixels or more in the grid, 48 by 72 in the rows), is the target that opens the title, as WCAG's rule for target size allows where another control on the page does the same at full size (round 1 of task 10, under "Library page and posters" above).
Two buttons on a card or in a line of a title's box stand 0.5 rem apart, and so do the lines "Menu" opens and the rows of the bar, should a long name ever make it wrap.
A width, a height and a line height are written where they are used, and `DESIGN.md`, under Decisions, says what each token marks and why.
The unit tests in `html.rs` hold the stylesheet to them: no colour outside the tokens in any property, by hex, function or name, the fallback of a `var()` included; every token used; each state's colour marking what `DESIGN.md` gives it and nothing else; the accent marking only its own things; a ticked box in `--text`; every radius, space and size a step of its scale; and every least height a target token.
The stylesheet draws every tick's box (`appearance: none`), since WebKit edged its own unticked box at 1.59 to 1 against the page in light and 1.85 in dark (finding 35 of the follow-up).
Unticked, the box has a one-pixel edge in `--border-control` on `--bg`, 3.6 to 1 in light and 4.07 in dark in all four projects; ticked, it is filled in ink (`--text`), so a table of ticks puts no colour on the screen, with the tick in `--bg`, two edges of a small box turned by 45 degrees (`::before`), since the content security policy lets the stylesheet load no `data:` image and the stylesheet has no gradient.
It is 0.8125 rem, 13 pixels, the size of Chromium's and Firefox's own box, a pixel more than WebKit's, and keeps the browsers' margins, so it takes the room it took in its row, with its corners at `--radius-mark`.
Refused, as a tick on the Settings page can be, its edge is in the problem colour, as a refused text box's is (under "Settings" above).
Focused from the keyboard, it shows the pages' focus ring, 2 pixels in the accent, 6.74 to 1 against the page in light and 7.45 in dark.
A disabled box has a faint edge on `--bg-bar`, and under `forced-colors: active` the browser's own box comes back (`appearance: auto`).
A select that has the keyboard's focus takes the pages' focus ring.
In the search form, in a users row and in a title page's "Add to the list of", the text box or select and its button stretch to the height of the line they share, so they line up, and a label in such a row keeps its words level with its control's; on a phone a users row's button can wrap under its select.
`table.stack` marks a table that is a box for each row under 48 rem: the users page's and setup's users and library tables.
There each cell is a line of its own, the first, a name, in the strong weight, and a cell that names its column in `data-label` shows that name above it; the table's head is not shown, and an empty cell neither.
The breakpoint is the users table's.
The browser suite measures it at its narrowest, where a cell's form may wrap its button under its control (finding 11's fourth spec): with the household's three users it needs a window of 555 pixels as a table in Chromium (522 of table), and with the Jellyfin column, the Jellyfin stub's accounts and a name of thirty characters among them, 755 (722 of table), and 746 in Firefox, so 48 rem (768 pixels) leaves it room.
With every form on one line, the table with the Jellyfin column needs a window of 1,062 in Chromium and 1,053 in Firefox.
The select that links a user to a Jellyfin account (`form.row select[name="jellyfin"]`) is at most 12 rem wide; before it had that greatest width, a select as wide as an earlier thirty-character name, `living-room-television-account`, made the table need 787, past the breakpoint.
The linked name above it can be drawn 12 pixels wide, a character to a line, so it widens the column no further than the select does.
Setup's users table needs about 355 pixels and its library table about 310 with two users, and some 50 more for each user after them, so with more than about ten users the library table scrolls inside its box above 48 rem.
The Finished titles table (about 190 pixels of table) fits at 320 and is never blocks.
So, with the scenarios' users and names, no table scrolls inside its box at any width from 320 to 1024 pixels, and `.scroll` is a plain box with nothing drawn on it, left as a net for a table such as setup's with many users.
The size of a control keeps its own rule: on a desktop window between 40 and 48 rem wide the boxes hold controls of 32 pixels, and under 40 rem of 44.
The stylesheet has no gradient and no shadow (`the_stylesheet_has_no_gradient_and_no_shadow`).
`code` takes the small step of the type scale.
A button is plain unless it is a screen's one main action, class `primary`, filled with the accent (Sign in, Search, the add of a title's page, the button that takes a setup step forward, and the confirmation of a move), or the confirmation of something that deletes, class `deletes`, filled with the problem colour (removing a user).
A button held down (`button:active`) takes `--bg-bar` with its words in `--text`, filled or plain, and nothing moves; a button marked as one that cannot be pressed (`aria-disabled="true"`) shows no press, and the pointer over it is `progress`.
The Settings, users and Finished titles pages, and the library, My watchlist, the search page and a title's page, draw the notice that follows a change with `html::Notice`: one that says what the person did was done has the class `good` and an edge in the good colour, and any other is plain.
The presses answered with a notice are every change made on the users page, the Settings page's saves, "Take these off the lists" on the Finished titles page and every change to a list, from a card, a title's page or "Put back"; each comes back with one, announced (`role="status"`), under the page's heading, but for a change to a list made from a card or with "Put back", whose notice is drawn in the title's card when the page draws it (finding 42 of the follow-up, under "Watchlist page and list routes" above).
There it is the same sentence in the same colours, in the card's small text, with a quarter and a half rem of padding and a half rem above it (`.titles .notice`), in the grid and in the rows.
A card stands 1 rem below the window's edge when the browser lands on it (`scroll-margin-top`), not flush under it; the notice a card carries stands 14 rem above the window's bottom (under "Library page and posters" above).
A Settings save that names another debrid account or another Jellyfin server is answered with the page that asks to confirm the move, and the confirmed move with a notice.
Other presses that change something come back with none: the Settings page's "Dismiss", which takes the line of a finished move away, setup's "Add user", "Remove" and "Put everything with no list on mine", whose screen shows the change itself, setup's "Finish setup", which leads to My watchlist by way of the sign-in page, "Sign out", and an admin's removal of themselves, which signs them out.
The notices of the users page and of a change to a list are drawn only when the store agrees with them as the page is drawn, and not when it disagrees or cannot be read (under "Users" and "Watchlist page and list routes" above), so a reload, the back button or an address made by hand cannot draw one that is not so.
On a title's page, whose parts stand in a grid of named areas, the notice has an area of its own, `notice`, under the name, across the width on a phone, which takes no room when there is none.
A notice breaks a long word anywhere (`overflow-wrap: anywhere`), since it can hold a user's name or a title's.
Setup's notice that the Jellyfin links were taken away and the Settings page's line about a move are plain too.
`app.js` also switches the title list between its views, loads what is available on a title's page (under "A title's page" above), searches as the person types (under "Search" above), and stops a form being sent twice, so a double click on "Sign in" counts as one attempt.
A form that waits on another service (under "Forms that wait" above) says so while it waits (finding 6 of the audit).
At rest a button is as wide as its own words need, and the page holds no room for its waiting words.
When the form is sent, the script marks it `aria-busy="true"`, marks each of its submit buttons `aria-disabled="true"`, and shows the busy words on the button that was pressed (`event.submitter`); a press of any of them is then ignored.
Before it changes the words, it sets the pressed button's least width and height to the ones it has (`style.minWidth` and `style.minHeight`, properties the content security policy allows a script to set, where it refuses a `style` attribute), so the button keeps its height, never shrinks, and grows by as much as its waiting words are longer.
Seven buttons have waiting words longer than their own; "Forms that wait" above says by how much each grows, and which rows still wrap.
A form laid out as a row whose controls all stand on the button's line (`display: flex`) keeps that line while it waits: the script sets its `flex-wrap` to `nowrap`, a waiting button does not shrink (`flex-shrink: 0`), and the control beside it gives way.
The search box starts from nothing while its form is busy (`flex-basis: 0`), and an admin's "Add to the list of" lets its select shrink below its words (`min-width: 0`) and keeps its label on one line; a users row's select already gives way down to 8 rem.
A row already on two lines at rest keeps its wrapping.
Such a row with a select or a text box beside the button, and any form with one in a cell laid out as a table's cell, is also held at no more than the width its controls take on one line at rest (`style.maxWidth`, which the script reads by setting the form's width to `max-content` for a moment), so that the control gives way inside the form and nothing outside it moves.
A table shares its width out among its columns by what each cell's content needs, so a form held at its own box's width, which in a wide table is more than its controls need, would still move the columns: on a window of 1280 the Jellyfin column then started 15 pixels earlier in Chromium and 17 in Firefox.
It does not make a button `disabled`, since a button disabled before the browser collects the form's data leaves its name and value out of the request, as the value `mine` or `next` of setup's library step.
The script holds no sentence of its own, and a form without `data-busy` only ignores the second press.
A page the browser brings back from its back-forward cache (a `pageshow` whose `persisted` is true) has its forms as before the press: no busy mark, no disabled mark, each button's own words, least width and height and the form's wrapping and greatest width as they were, and each form can be sent again.
A `pageshow` that is not from the cache changes nothing, so a press made before the page's own `pageshow` keeps waiting and a second press still sends nothing.
When it marks a waiting form busy, the script also starts a timer of 60 seconds (`GIVE_UP`), unless the form carries `data-busy-long`; when it fires, the form is put back as a restore puts it back (`atRest`), and a restore clears it.
A page that arrives replaces the one that waited, and its timer with it.
A link that carries `data-busy`, which only the search page's "More results" does, waits as a form's button does (finding 45 of the follow-up): pressed with the first mouse button and no key held, the script marks it `aria-busy="true"` and `aria-disabled="true"`, sets its least width and height to the ones it has, and shows the words of its `data-busy`, so the link keeps its box and nothing on the page moves; a second press while it waits goes nowhere (`preventDefault`), it is put back after the same 60 seconds, and a page brought back from the back-forward cache has it at rest.
A press that opens the link elsewhere, with a key held or another mouse button, and one that only moves to a card of the address the page already has, which a browser scrolls to without asking for a page, leave it as it was; the first is left to the browser while the link waits too, since the script asks about the key and the button before it asks whether the link was sent (fix round 1 of task 13, M-1).
The pointer over a link marked so is `progress`, as over a waiting button.
Without the script the link is a plain link.
In none of the four projects does a page fire its `load` or a `pageshow` once one of its forms has been sent, so no real press reaches that case; the browser suite sends such a `pageshow` itself, so that a later change cannot open it either.
The script also listens for touches, with a listener that does nothing, since Safari on an iPhone has shown `:active` only on a page that does; the browser suite cannot check that (under "Browser suite" in `docs/development.md`).
Every page works without the script.

The pages keep to the words of `DESIGN.md` (Wording).
"The library" is the films and shows that are held, and it does nothing itself: it does not look, fetch or identify.
"The debrid service" is TorBox or Real-Debrid, where the library's files are kept.
DMM is the program, the one that looks, fetches, identifies, tries again and removes, and the pages never call it "the service" or "we".
The About page gives its full name once, as "DebridMovieMapper (DMM)".
The pages say "film" and never "movie", except inside a name: the folder `Movies/`, another product's name, or DebridMovieMapper.
They never say "torrent", "cached", "the provider" or "the UI", and a place where something was done on a page reads "here".
They say "debrid" only in "the debrid service", name a title whose name is not known "Title not known yet" and never by its TMDB number, and never mention IMDB.
DMM fetches a copy, and the pages never call that a download, in any form (finding 38 of the follow-up).
The Settings page, setup's connections screen and the About page may name Real-Debrid and TorBox, and the About page also Torrentio, where it credits what DMM works with.
The Settings page also says "token" and "account", since those are what the admin types; the users page speaks of Jellyfin accounts in the same way.
The library, watchlist, title, finished titles and setup library pages say "account" nowhere.
`html::wording::assert_wording` checks these rules on what a person reads of a page: its text, the `title`, `alt`, `aria-label` and `placeholder` of its elements, and the words `app.js` shows from a form's or a link's `data-busy` and a line's `data-checking` and `data-failed`, with addresses, classes and form values left out.
It refuses "provider" and "download" in any form, accepts "debrid" only in "debrid service", with "the" before it or without, as a heading or a label has it, and refuses TorBox and Real-Debrid on every page that is given no names.
It lets a page use no name that is, or holds, one of the words it refuses.
`assert_wording_naming` takes the names a page may use: `SETTINGS_NAMES` (Real-Debrid and TorBox) for the Settings page and setup's connections screen, `ABOUT_NAMES` (DebridMovieMapper, Real-Debrid, TorBox and Torrentio) for the About page, and `COLLECTION_WORDS`, with the names of the collections drawn, for a page that shows a TMDB collection.
A name is matched whole, so leave to say "1 collection" is none to say "21 collections" (`a_name_passes_only_on_a_page_given_leave_to_use_it`).
Every other page is refused "collection", since a torrent of several titles is "a set".
The tests of every page call one of them on the pages they draw, the pages that answer a failure included.

## The browser suite

The tests above call each route in-process and check its markup.
The browser suite loads the pages in Chromium, Firefox and WebKit, so it also checks the stylesheet's layout, `app.js` and the phone widths.
Its specs are in `ui-tests/`, and `browser.rs`, a test-only module (`#[cfg(test)] mod browser`), serves the pages they load; `docs/development.md` says how to run it.

`browser.rs` holds one ignored test, `the_pages_work_in_real_browsers`, which builds the suite's Docker image and runs Playwright in it against a control endpoint on loopback.
A spec file asks that endpoint for a fresh scenario before its first test in each worker, with `POST /scenario/household`, `POST /scenario/household-jellyfin`, `POST /scenario/household-moved`, `POST /scenario/setup` or `POST /scenario/setup-reading`, so it starts from a known state whatever ran before it and in whichever browser.
The answer is JSON that always holds the scenario's address.
For the household it also holds the users with their ids and passwords, a session for the admin and one for a member, each title's page and name and the names of the users who list it, and the four searches; for the household with Jellyfin also the Jellyfin account each user can be linked to, who is linked, and the longest account name; for setup, the Jellyfin account the walk links the admin to and the film its finished titles screen offers.
A scenario lives until the run ends, or until a spec that is done with it sends `POST /end/{port}` with the port of its pages, which closes every port the scenario opened, its stubs' among them, and every connection they accepted, so that what it holds is freed; the walk of finding 12, which starts a scenario for each press, ends each one (`an_ended_scenario_closes_every_port_it_started`).
Each scenario is the real `UiService` on a loopback port of its own, over an in-memory store built in code with the page tests' helpers, and a state built as the service builds its own: the configuration from the stored settings record, and one set of clients in `Connections` that the pages and the engine share.
Every outside service is a stub on loopback: TMDB and its image host; the release search, which the stored record names as the release search's address and as its proxy; Jellyfin, which only the household with Jellyfin names; and the debrid service and TMDB that a connection's test reaches.
Every provider client and every release search client a save builds is sent to the stubs too (`Connections::send_to`, `Connections::send_search_to`, `connections.md`), so no save a spec makes without typing an address gives a fixture a client that reaches an outside service.
A save that types an address, Jellyfin's or the release search's proxy, reaches what was typed.
A scenario reads nothing from the environment or `.env`.
`every_client_of_a_scenario_sends_to_loopback_only` covers the household, setup, the household with Jellyfin and the household after a finished move.
It first reads where each client would send, with `Connections::redirects`, `TmdbClient::addresses` and `JellyfinClient::address`, all test-only, and fails before any request is sent when one is not on loopback, naming the client and never its address.
It then sends each a request, the test of the Jellyfin connection as it is stored among them, and checks again after each save a spec can make without typing an address: another token, a switch to Real-Debrid with a token typed, another interval, another TMDB key, and the release search's address, its proxy or both cleared.
A scenario without Jellyfin has no Jellyfin client, and its Jellyfin stub is sent nothing.
The debrid service stub answers Real-Debrid's account read for a token that starts with `rd`, as it answers TorBox's for one that starts with `tb`.
The browsers ask for `127.0.0.1`, an IP literal, which the `Host` check always accepts, so the scenarios set no `UI_ALLOWED_HOSTS`.
A path outside `/ui` answers 404 there.

The `household` scenario has setup finished and three users: the admin Alex and the members Jo and James, two names with one initial.
Its library holds a film all three list; one Alex took off their list yesterday, which is on no list and leaving; one Jo listed that the library does not hold yet, which waits for DMM's next run (`waiting`); one a search has not found twice, the last yesterday, so DMM looks again in six days; a show on Alex's list and Jo's with no IMDB id, which the episode monitor marked yesterday, so DMM cannot fetch it (`cannot_fetch`, finding 34 of the follow-up); one Alex keeps forever; a set of three films DMM fetched for The Lighthouse Keeper (`set_kept`), which James lists, whose other two films are on no list and stay with it (`in_a_set` is one of them, Return to the Lighthouse); a film added at the debrid service in one torrent with a second film, whose names give no year, so DMM reads it as one film and cannot split the set, which nobody lists and whose delay ran out long ago (`unsplit_set`, Tidal Shift, ruling 23 of the torrent-holds-files plan); an item DMM could not identify; a film with a very long name, one with no poster and one whose poster answers 404.
It also holds an ended show Alex had watched to the end before setup put it on Alex's list, as setup writes such an entry, counting from setup, so it stays there and is a row of the Finished titles page; a show under way with 6 of its 12 aired episodes watched, the last an hour ago, so that it comes before the film Alex stopped a day ago under "Continue watching", which Jo lists too and keeps and Alex does not; a running show whose next season has a day; a show whose one copy is still coming in, at 42%, which DMM is fetching (`fetching`); a running show Alex is up to date with, all 9 of its aired episodes watched and the next in three days; a film Alex stopped 40 minutes in; and a film added at the debrid service whose details were never read, on Alex's list with no title record and its copy identified as "Low Tide", so its card and its notices name it by that copy until something reads its details; TMDB's stub knows it, as TMDB knows any title DMM identified, so its page or a member's "Add to my list" reads them and writes its record.
Four more films the library holds are on James's list, named to come after the show under way in the library's order, so that on a desktop's window the library runs to a fourth row of cards and that show's card, in the second row, can be landed on at the scroll's margin (round 1 of task 10).
After them comes a film James lists whose one copy was checked and whose torrent the last listing showed unfinished again, stuck at 63%, so DMM is fetching it (`unfinished`, Zero Meridian, rules 7 and 8 of the watchlist-fetch-states design).
Jo also lists a film, Zuni Mesa, which she stopped 30 minutes in, and an ended show, Zurich Blue, of which she played the first episode and stopped the second, each with one copy added at the debrid service, so that she may correct both and the show's page draws both of a member's links (`own_changes`, rules 29, 30 and 36 of the re-match design).
Each copy the debrid service lists has its files: one for a film, one for each episode of a show, three for the set, each placed on its film in the set's torrent record.
The copy of The Quiet Harbour, the film all three list, has a second video file, a commentary that DMM read as a file beside the film and that Alex corrected two days ago to nothing (`hold_corrected`), so its page draws a corrected file with "Remove this correction"; that copy and the unidentified item have hashes of their own (`CORRECTED_HASH`, `UNMATCHED_HASH`), and the scenario's JSON gives both copies' pages under `copies`.
The stub of TMDB answers the seasons of the shows it knows: season 0 with two episodes and season 1 with six.
Alex's watchlist has a title in each of its four groups, and an entry in "Left your list in the last 7 days".
Jo's watchlist has a title in each of the four states, and Zodiac Coast, a show whose episodes are in three of them, so every filter of My watchlist has titles to show there; Alex's has none that waits, and James's "Fetching" holds three, the most of any filter in the household (`the_households_watchlists_give_each_filter_titles_to_show`).
The survey also visits Alex's watchlist under "Waiting" (`watchlist-waiting`), which holds none of Alex's titles, so the specs that measure every page see a chosen filter at 0 and the sentence that links back to the whole list.
The stub of TMDB finds five titles for "harbour" on its first page and one more film, Harbour Bells, on a second, with TMDB's totals, so the first page of that search draws "Showing 5 of 6 titles that match." and "More results"; it finds none for "zzzz", and refuses "fail" with a 401, which the client does not retry.
For "harbours" it finds on the first page what it finds for "harbour", with the same totals, and refuses every later page with a 401 at once, so the view of two pages of that search falls back to its first and says "Search got no answer from TMDB for more results. Try again in a minute." above its count (finding 47 of the follow-up); the survey visits that view, `search-more-failing`, so the screenshots, the contrast and the target specs see it.
With TMDB's year filter it finds those of the titles "harbour" finds that are of that year, Harbour Master for 2018 and nothing for 2021, and its find gives each title it knows for its IMDB number, `tt` and the TMDB id in seven digits, and nothing for any other.
No more titles than that: the walk loads every poster of a page before each press of it (`the_tmdb_stub_answers_a_second_page_a_year_and_an_imdb_number`).
It knows one collection, 9001, "Harbour Collection", of four films in no order of release, of which Alex lists The Quiet Harbour and nobody the others, and it refuses 9002 with a 401; the scenario's JSON gives both pages under `collection`, and the survey visits the first (`the_households_collection_draws_what_the_specs_check`).
Its search finds that collection for "harbour collection" alone, and Harbour Master with it, which the survey visits as `search-collection`, and the details of the collection's films name it.
It answers the details of the titles the library does not hold, and its image host draws every poster as a plain coloured rectangle, a PNG the module writes itself, and answers 404 for `missing.jpg`.
The release search stub finds one 1080p release for any title, so a title's availability box has an answer.
The stored record names the account the stub says the token belongs to, as setup leaves it.
One token, `tbmove-another` (`another_account_token` in the scenario's JSON), belongs to another account, so a save of it, with the release search address cleared, asks to confirm a move of the library; only the spec with JavaScript off confirms it, in a household of its own.
The survey's third confirmation is that of the points (`settings-points`), reached by ruling H.264 out and lowering 1080p, of which the household holds many copies; `settings.spec.js` and the spec with JavaScript off confirm it, each in a household of its own.
The `household-jellyfin` scenario is the household with a Jellyfin stub on loopback, whose address, key, library folder and server id the stored settings record holds, as a save of the connection leaves them, so the users page draws its Jellyfin column, a link form in each row, the Jellyfin account in the form that adds a user, and the webhook's address, from a stored secret.
James has a password of his own and is linked to the account whose name, `FamilyLivingRoomTelevision2026`, is thirty characters long, so his row offers "Clear password" and draws that name above his select; Alex and Jo are linked to none.
The name has no hyphen or space, so a line can break inside it only where the page allows, and its capitals make it wider than the select's greatest width.
The stub lists an account for each of the three, that one and `guest`, which is no user's name, so a new user can be linked to it; it answers its id and version 10.10.7, refuses every sign-in, and takes a second over each page of an item listing, so a link, which reads two, waits as it waits on a real server.
The `setup` scenario is a database in which setup has not started: the settings record an environment with the stubs' connections would seed and a Jellyfin server, as a save of the connection leaves it, and three films in the library with the first read done.
Its Jellyfin stub is the household's stub serving other data (`SETUP_JELLYFIN`): it lists two accounts, `sam` and `robin`, answers at once, and its item listing has `sam` with the first film, Northern Lights, played.
The walk links the admin to `sam` on the admin step, since Jellyfin is now the only source of watch history at setup and the finished titles screen offers a title only to someone who has watched it.
Walked with its suggestions, setup shows each of its seven screens, and the finished titles screen offers that one film.
With Jellyfin there, the admin step's form and the users step's "Add user" read Jellyfin's accounts and say so while they wait, so the survey sees all thirty kinds of form that wait but a member's search and season and episode form, since the survey shows only the confirming screen of a member's change.
The `setup-reading` scenario is the same at the library step while the first read of the library runs, 342 of 1,210 checked.
`browser.rs` also has ordinary tests, which check in-process that the scenarios hold what the specs rely on.

The specs check, in each of the four projects, that:

- every page of the household, as the admin and as a member, and the users page of the household with Jellyfin load with status 200 and the content security policy above, with no console error, no refused request and no violation of the policy, and with the stylesheet and the script from their fingerprinted addresses;
- a wrong password is refused, the right one leads to the user's own watchlist, whose link comes first in the navigation, or to the page asked for, and signing out, behind "Menu" on a phone, leads back to sign-in;
- the bar is one row, for an admin and for a member, at the project's own width and at 320, 360, 480, 600, 700, 768, 769, 900 and 1024 pixels, 700 lying between 40 and 48 rem, with "Menu" drawn, closed, up to 48 rem only and DMM's name beside the row above it; on both phones it is one row on My watchlist and a title's page; "Menu" opens the admin's three pages, or none for a member, and Sign out, on the phones at their own width and on the desktops at 390 and at 700 pixels, each a target of the window's least height, 44 or, at 700 with a mouse, 32, and every control of the bar 8 pixels from the next, with the current page marked in the accent and the strong weight inside the group as in the row, and a second press closes it; a user of a 40-character name in one word, added on the users page, signs in at 320 pixels, and with "Menu" open the name breaks, "Sign out" keeps its one line, the page does not scroll sideways and every control is 44 high; above 48 rem no "Menu" is drawn, the bar shows all it holds in one row, and DMM's name stands at least 8 pixels further from the first link than the links stand apart; and axe, with every rule it runs by default, over `header.bar`, closed and open, finds no violation and leaves nothing incomplete (`frame.spec.js` and `first-screen.spec.js`, finding 36 of the follow-up and fix round 1 of task 11);
- every page's title ends with " · DMM", and DMM's name shows once at every width, never as a link: in the bar above 48 rem and in the footer up to it, and above the heading of the sign-in page, setup's first screen and the page an unknown address answers to nobody (`frame.spec.js`, finding 43 of the follow-up);
- a search finds titles, a title added is on My watchlist, removed it is under "Left your list in the last 7 days", and "Put back" returns it, each change coming back to its page with the notice that names the title (finding 33), at the card's id (finding 42 of the follow-up);
- "Keep forever" on the card of the show under way, in the middle of the library, pressed with the page at its top and the card's text below the first screen, comes back to the library with "Stop keeping" in the card and the page's one notice there, carrying the card's id; the notice's top within a pixel of 14 rem above the window's bottom and its bottom inside the window, the page able to scroll further, so the margin and not the end of the page placed it; the card's name inside the window; and, on a desktop's window of 1280 by 800, the card's poster inside it too, top and bottom; the same on a window of 360 by 560 for the film not found yet, whose card has a long line, and on a low window of 740 by 340, a phone held sideways, where the room is 6 rem and the card's name and buttons are in the window too, and in the rows view after "Rows" is pressed, where the card's poster is at least 44 by 44; the room of 14 rem holds the tallest notice a card can carry, measured in a card 9 rem wide; "Remove" on a card of My watchlist, and on one of the library's "On my list", comes back to a page that has not scrolled, with its one notice under the heading and inside the window; each with the pages' script and with the script refused, but the rows view, which needs it (`cards.spec.js`, finding 42 of the follow-up and rounds 1 and 2 of task 10);
- on every page the survey visits, at 320, 360, 480, 600, 768, 769, 900 and 1024 pixels, the words of the names of one row of a grid start within a pixel of one height, a link or an unmatched item's name alike; the space from a name's last line to the line under it is the same, within a pixel, for names of one line and of more, by what comes under it; a name's link is no wider than its words; a name's link lower than the target is let through only where a link to the same address in the same card, its poster, is at least 44 by 44; and each year is inside its name's link and that link's box, or an unmatched item's name's box; a row that holds an unmatched item's name beside a link, on a member's library (`library-member`) since an admin's unmatched item links to its copy's page, and names of one line and of more above the same kind of line, must be among those measured (`cards.spec.js`, finding 41 of the follow-up and round 1 of task 10);
- the admin's watchlist shows its four groups in order, each with its titles in the group's own order, in the grid and in the rows, with no progress line on a card under "Not started", a card that names only the others who list its title, and where the admin stopped in the show under way;
- Jo's watchlist draws "All" and the four states' filters in order, each with its count; each filter, pressed, is named in the address, marked as chosen, and shows as many cards as its count says, the household's titles it should hold, in the order of the whole list, with no group heading; and "All" leads back to the whole list (`watchlist.spec.js`, rules 16 to 20 of the watchlist-fetch-states design);
- James, signed in through the form, reaches "Fetching" with Tab from "All" and follows it with Enter, and its three cards, the most any filter of the household holds, keep the order of his whole list;
- a library card of a title the viewer lists shows the viewer's progress in the grid, first under the name and in the name's colour, and a card of a title they do not list shows nobody's;
- the card of the title the admin keeps and has not started reads "Not started" in the library, where My watchlist leaves that to its group's heading;
- the Grid and Rows switch changes the view, on every list of the page, the admin's watchlist's four among them, and the choice survives a reload; the grid shows a card's reason and hides its quality, which the rows show;
- a title's page fills its "What can be fetched" box from the fragment route; while the request is held the line reads "Checking what can be fetched…", is `aria-live="polite"` and busy, and shows no link, the answer then takes its place and the busy mark goes, and a request that fails, one answered with 500, one redirected to sign-in because the session ended, and one answered with something that is not the fragment each put the link back, with "DMM could not check. Try again." before it (finding 7, and the small fault the follow-up files under it);
- on a desktop, an admin's "Add to the list of" is one line: the label, a select narrower than half its box, and the button, one height with the select;
- a poster whose address fails becomes the plain block with the title's name, on a title's page and on a card;
- the card and the page of the household's film in a set, which nobody lists, say "In a set with The Lighthouse Keeper, so it stays" under a ribbon "In a set"; the page says under "Who lists it" "It is on no list, but stays: it is part of a set with The Lighthouse Keeper, and leaves when the set does.", and its copy's line reads "Film · 1080p BluRay · part of a set of 3 films · came with The Lighthouse Keeper" (rules 57 and 58 of the torrent-holds-files design);
- the card and the page of the household's film in a set DMM could not split, which nobody lists and whose delay ran out long ago, say "In a set DMM could not split, so it stays" under a ribbon "In a set", the Leaving filter leaves it out, the page says under "Who lists it" "It is on no list, but stays: its copy is in a set whose other films DMM could not tell apart, and DMM never removes such a set.", and its copy's line reads "Film · 1080p BluRay · added directly" (ruling 23 of the torrent-holds-files plan);
- a second press of a submit button, while the first form is held on its way, sends no second request, and without `app.js` the same two presses send it twice;
- "Link", in the household with Jellyfin, is as wide at rest as without the script, and while it waits shows "Saving…", marked as one that cannot be pressed in a form marked busy, as high as before and no narrower, its left edge moved only leftward and by no more than it grew, nothing in its row on another line, on the two desktops no cell of the users table started anywhere else, at least as high as its target, with words of 4.5 to 1 and an edge of 3 to 1 in light and in dark, and with no violation of the content security policy; a `pageshow` whose `persisted` is false leaves it waiting and one whose `persisted` is true puts its own words and width back; a second press sends nothing; the request carries the account chosen; and back in the history the button reads "Link" and sends again (finding 6);
- on setup's library step, each of the form's two submit buttons is where a press at its middle lands; the one pressed shows "Saving…" and the other keeps its words, both marked and unmoved, a press of the other sends nothing, and the request carries `action=mine` or `action=next`, whichever was pressed; without the script the same two presses send the form twice, once with each value (finding 6);
- a press of a title page's add, made before the page's `load`, still shows "Adding…" once the page has loaded and fired its one `pageshow`, whose `persisted` is false, and a second press then sends nothing, made at a point the spec checks lies on the button, where the click lands (finding 6);
- on every page the survey visits, each form is on one of two lists in the spec, the forms that wait, with their words and whether they can rightly wait minutes, and the forms that wait on nothing; each carries in `data-busy` what its list says, and `data-busy-long` only where its list says so, a form on neither list fails, and the twenty-one kinds of form that wait which the survey draws, setup's two that wait only with Jellyfin among them since the setup scenario has Jellyfin, and a copy's search, its season and episode form, "Change it" and "Remove the correction", and a member's "Change it", among them, are the twenty-one the spec names (finding 6);
- with the clock the suite controls, a search and a title page's "Add to my list" whose sending is cancelled once `app.js` has handled the press, as a stopped request leaves the page, still wait at 59 seconds, read as at rest at 60.5, with no mark and no size of the script's, and a second press sends the form; setup's library step, marked to wait minutes, still waits after two minutes; and a search whose page arrives is left as it arrived two minutes later, with no further navigation (the small fault under finding 6 of the follow-up);
- "More results", pressed while the browser holds the page it leads to, shows "Searching…", marked busy and as a link that cannot be pressed, at its own height and at least its own width, where it stood, with the heading, the count, its paragraph, the last card and the footer where they were; a `pageshow` whose `persisted` is false leaves it waiting and one whose `persisted` is true puts it back; a second press while the page is held asks for nothing; its words reach 4.5 to 1 in light and in dark, which `search-more-searching.png` shows; back in the history it reads "More results" and is followed; each page is brought to rest, every poster loaded, before the press that leaves it, so no poster is stopped on its way; with the clock the suite controls, stopped on its way, it still waits at 59 seconds, is at rest at 60.5 and is followed when pressed again; and a press with Control held is left to the browser, unprevented, at rest and while the link waits (`busy.spec.js`, finding 45 of the follow-up, and M-1 of fix round 1 of task 13);
- typing in the Search page's box, with no press, draws the search's cards and sets the address to it, with `history.length` unchanged and the box keeping its words, its focus and the caret at the end, after one request made once the typing stopped; one character asks nothing, nor do words equal to those shown; an answer held while newer words are typed and drawn does not replace them when it comes; while a request is held the button says "Searching…" with the form busy, and it is at rest after the answer and after a request that fails, which leaves the list and the address as they were; an answer with a status other than 200, of a type other than HTML, with no results region, or that redirects, even to a search with results (skipped in WebKit, where Playwright cannot answer with a redirect), is not drawn, and the button is at rest; an answer that holds a notice, a second list and a script beside its region puts only the region in the page, and the script never runs; a card's add or a card's link pressed while a search is held stops it, so its answer is never drawn; a search held for a minute on Playwright's clock is stopped and its button is at rest; an answer drawn while focus is in the old results puts focus in the box with the caret at the end; words in the box at load, set before the script runs, and words in the box of a page back from the cache, are searched once; at 360 and 1280 pixels, with `app.css` held back half a second, the box is as wide at rest as while a search waits, typed or pressed; an emptied box empties the results and the address loses its query; a reload of the address shows the same cards, and a `pageshow` from the back-forward cache puts the button at rest and drops the search on its way; Search or Enter pressed while a search is held loads the page the press asks for; words typed between `compositionstart` and `compositionend` are searched once, after the end; a card's add after such a search comes back to it, and the notice under the heading goes once a search is drawn; the line that announces holds "{n} results." for the cards drawn, or the sentence drawn in their place; an admin's search for a copy's right title and a member's for a title on her list draw their links, with the copy's hidden `file` sent along; and with the script off, typing asks for nothing (`live-search.spec.js`);
- "More results" pressed ten times on a search whose second page TMDB refuses, a card's add on a search, and the way back from an add refused three times, each with the page delivered in two parts, the script the parser waits for right before the card the address names, land with that card in the window and the box not focused, and a plain search and the empty Search page focus the box (`landing.spec.js`);
- a title found by a copy's search for the right title, pressed while its navigation is cancelled, shows "Checking…", marked busy and as a link that cannot be pressed, and the season and episode screen of a show chosen for a copy's file (`copy-change-episode`) is among the survey's stops, so its form's "Checking…" is among the forms that wait (`busy.spec.js`, round 1 of task 10);
- a title's overview stands 1 em below the row above its area and keeps 1 em under it, and on the phones, where its area ends the title's block, stands 1 em and 1.5 rem above "Who lists it" (`title.spec.js`, finding 50 of the follow-up);
- on every page the survey visits, at 320, 360, 480, 600, 768, 769, 900 and 1024 pixels, a press of each button whose form waits, cancelled once `app.js` has handled it, shows the form's words at the button's height and no narrower; its left edge stays where it was, or, where a text box or a select of its form at its left can give way, moves only leftward and by no more than the button grew; in a cell laid out as a table's cell the button stays inside its form's box at rest, the form does not move and no cell of the table starts anywhere else; nothing in its row, the table's row it stands in or else the form's block, goes to another line, but in the rows listed as wrapping for the wait (under "Forms that wait" above); a `pageshow` from the back-forward cache then leaves no busy mark, no least width and no wrapping or width of its own on the form; the content security policy refuses nothing; and every waiting button was pressed, none left out because its form would not be sent, with every kind of waiting form the survey draws among them (finding 6);
- on the pages that hold them, each button whose waiting words are longer than its own is as wide at rest as without the script, but for Search on a form that searches as the person types, which is as wide at rest as its waiting words need (finding 6);
- every button that can be pressed, a filled one, a plain one and the view switch, held down takes `--bg-bar` with its words in `--text`, keeps 4.5 to 1 for its words and 3 to 1 for its edge, and moves nothing, in light and in dark;
- the sign-in page, a setup screen and the page a GET of the webhook's address answers to nobody have no footer link, and a signed-in user's footer links to the About page (finding 8);
- with JavaScript off the pages load, a form posts and redirects, the view switch is absent and the availability link works as a plain link, "More results" leads to one page more as a plain link, My watchlist's filters work as plain links and "Remove" under "Waiting" comes back to that filter with its notice, a count one lower and the line of what left, whose link leads to the whole list with the film under "Left your list in the last 7 days", and every form that waits posts and redirects as before: sign-in, a search, "Put back", "Add to the list of", the TMDB and the debrid service saves, the confirmation of a move, "Link", "Add user" with a Jellyfin account and no password, the Jellyfin save, and setup's connections, library (both buttons), finished titles and confirmation forms; a copy's search for the right title, its "Change it", which lands on the copy's page with "Changed: …", and its "Remove the correction", which lands there with "Correction removed: …"; and a member's change of her own film, from "This is not Zuni Mesa?" on its page through the search to "Change it", which lands on the film's page with "Changed: what DMM showed as Zuni Mesa (2016) is now the film Harbour Master (2018).";
- a collection's films stand in order of release, and a film added from its card comes back to that card with the notice in it, each with the script and without; its button adds the three films the admin does not list, says so under the name and is gone, with the script and without (`no-script.spec.js`); its Grid and Rows switch works; and at 390 pixels the page, in both views and after that press, and the page TMDB gave no answer for, with a notice and without, are no wider than the window; a film's page leads to its collection, and a search for the collection's name shows it above the film and leads to it, each with the script and without; and Grid and Rows leave that search's collection as it is (`collection.spec.js`);
- setup can be walked from its first screen to "Finish setup", after which its admin signs in and lands on My watchlist;
- "How it scored" opens from the keyboard under each release that has one, and its rows, like the line of each file's kinds and points on a copy's page, fit a window of 320 pixels (`title.spec.js` and `copy.spec.js`, which keep screenshots of both as `title-releases-scored-*.png` and `copy-pack-scores-*.png`);
- a Settings save the page refuses marks the refused field and says why beside it;
- in light and in dark, the outline of the viewer's own titles in the library is one pixel wide, stands two pixels off the poster in the accent, and My watchlist draws none;
- in light and in dark, the page of each title that carries a ribbon (leaving, not found yet, cannot be fetched, kept, waiting, fetching, and the film in a set) carries on its poster the ribbon its card carries, with the same words, fill and colour of its words;
- the search box and its button are one height, and so are the controls of a row form on the users page whose top and bottom overlap, which share a line; on a desktop, in each user's row of the table, every form with a select or a text box has it on one line with its button;
- a focused card name's ring stands at least 0.25 rem off the outline of the poster above it, in light and in dark;
- a tick the Settings page refuses has its words and its box's edge in the problem colour, the edge 3 to 1 or more against the page, with the keyboard's focus and without it, and on a phone every switch's box is level with the first line of its words;
- a box on the Settings page focused from the keyboard has the 2 pixel ring in the accent, 3 to 1 or more against the page, in light and in dark, and the iphone project keeps a picture of it (`settings-box-focus.png`); and in the chromium project, under emulated forced colours, a box's `appearance` is the browser's own (`focus.spec.js`, finding 35 of the follow-up);
- the label "Give them to" on the users page has its words level with its select's, within 2 pixels;
- a ticked box is in the text colour, in light and in dark;
- every checkbox the survey draws, unticked and ticked, has an edge of 3 to 1 against what is behind it, in light and in dark, read from a screenshot of the box, and every ticked box shows its tick (finding 2's spec, finding 35 of the follow-up).

The pages keep the policy they send.
Playwright's own scripts and axe run through each browser's debugging protocol, which the policy does not govern, so no spec loosens it.
A violation is caught with the `securitypolicyviolation` event, from a script Playwright adds to each document, and one spec sets a violation off on purpose to show it is caught.

While a navigation the suite holds is on its way, Chromium answers nothing from the page, not an evaluation, a change of theme nor a screenshot, where Firefox and WebKit answer all three.
So finding 6's specs measure a press that is sent from inside the page, with a function an init script puts there, and report it in a console message; and they take the look of the waiting state in each theme, and its screenshots, `users-jellyfin-linking.png`, from a press whose sending the spec cancels once `app.js` has handled it.
The spec of "More results" does the same for a link: the press that is followed is measured from inside the page as `app.js` leaves it, and the look and `search-more-searching.png` come from a press whose navigation the spec cancels (`preventDefault` on the window, which hears the click after the document, where `app.js` listens).
The screenshots are taken on a second page of their own, which no spec watches for violations of the policy: in WebKit, Playwright's screenshot adds a `<style>` element to the page, which the policy refuses, and the watch would report that as the page's fault.
None of the four projects brought the users page back from its back-forward cache after a link: each loaded it again, as the pages' `Cache-Control: no-store` allows, so the spec sends a `pageshow` itself, with `persisted` true, to check what a page brought back from the cache shows, and with `persisted` false to check that the page's own `pageshow` leaves a waiting form waiting.

The specs for findings 1, 2, 3, 4, 9, 10, 11 and 22 of the audit of 30 November 2026 measure what the audit could only work out from the stylesheet: the contrast of the text, the edges of the controls, the size of touch targets, the names behind the listers' initials, the focus outline of a refused Settings field, what a phone shows of a title's page on its first screen, at widths from 320 to 1024 pixels the pages and the tables that scroll sideways and the controls a box hides, and the fields of setup's connections screen.
Each keeps what it measured in `target/ui-tests/measure/` and checks that it measured something before its final assertion, and every one of them passes.
Findings 1 and 2: axe finds no contrast violation, and every text box, select and plain button, and on the phones the bar's "Menu", has an edge of 3 to 1, on every page the survey visits, in light and in dark; finding 2's file keeps the lowest ratio of each kind of control in each theme.
Finding 2's spec also measures every checkbox, unticked and ticked (finding 35 of the follow-up): a box in a browser's own look is drawn by the engine, and no computed style gives its edge, so the spec takes a screenshot of the box, reads it with `lib/png.js`, which decodes a PNG with Node's own zlib, and keeps the pixel that stands out most against the colour behind the box, its edge when unticked and its fill when ticked.
Before the stylesheet drew the box, that was 1.59 to 1 in light and 1.85 in dark on the iphone project, and 4.32 and 4.79 on the Chromium ones and 3.77 and 5.74 in Firefox; it is now 3.6 and 4.07 in all four.
A ticked box must also show its tick: some of the middle of its screenshot must stand out from its fill by 3 to 1.
Finding 2's measurement reads the colour behind a control from `background-color` alone, so it fails on a `background-image` other than `none` on the control or anything around it, as it fails on a colour it cannot read.
A node axe reports as incomplete, whose contrast it could not work out, fails finding 1's spec too, unless its reason is on the spec's list of reasons it lets through, each with a sentence that says why axe cannot check such a node and what checks it; the list is empty.
Finding 1's file keeps, for each theme, the nodes axe checked and the nodes it left incomplete by reason, and the kinds of ribbon it checked, by their words.
Axe must have checked every kind of ribbon the household shows in each theme, "Cannot be fetched" and "Waiting" among them (findings 34 and 37 of the follow-up), or finding 1's spec fails.
Finding 3: on the two phones every button, navigation link, the bar's "Menu", filter, view switch control, select, text box, tick's label and link that stands alone is at least 44 pixels high on every page the survey visits, and every filter at least 44 wide; on the two desktops, whose pointer is fine, each is at least 32; and in every project two buttons on a card or in a line of a title's box, and two controls of the bar drawn one after the other, are at least 8 pixels apart, with gaps of all three kinds measured.
A card's name is measured as a kind of its own and may be lower only where a link to the same address in the same card, its poster, is at least 44 by 44, in every project; the spec keeps each name it lets through so, and fails when it lets none through (round 1 of task 10).
Each file keeps the lowest height of each kind and the closest two buttons.
Finding 4: in grid view, on the library, My watchlist and the search results, as the admin and as a member, each user the household says lists a title is named in what assistive technology reads of its card, the viewer as "your list", and the card has one initial for each, hidden from assistive technology and with no `title`; every title and lister the household gives is checked on some card.
On My watchlist the viewer is left out, as every title there is theirs: a card names and circles only the others, and none says "your list" (finding 39 of the follow-up).
Finding 9: a refused Settings field that the keyboard reaches has a two-pixel outline in the accent, in light and in dark.
Finding 10: on the two phones the name and the add button of every title the admin does not list, the one with a very long name among them, are on the first screen, and on the page of each title that carries a ribbon the poster is at most 8 rem wide, with the ribbon inside it and none of its words cut off.
Finding 11, at 320, 360, 480, 600, 768, 769, 900 and 1024 pixels, 769 being the first width at which the tables drawn as blocks are tables again: no page scrolls sideways and no table scrolls inside its box; no box that scrolls or clips sideways (`overflow-x` of `auto`, `scroll`, `hidden` or `clip`) hides a control past its edge, among the controls checked inside such boxes, which must be some; and at 320 and 360, on the users pages with and without Jellyfin and setup's users and library steps every table row is a block, every control in `main` can be reached without scrolling sideways, every cell with a select or a text box shows its column's name, and every tick's label has words.
On the two desktops, finding 11's fourth spec measures the users table with and without the Jellyfin column at 769 and 1024 pixels: at 769 each row is a table's row and the table does not scroll inside its box, the window it needs at its narrowest is no wider than 769, each select that links a Jellyfin account offers the thirty-character name and is no wider than its greatest width, and James's linked name, drawn above his select, can be drawn no wider than that; its file keeps the table's narrowest and widest widths and the windows they need (under "Page frame" above).
Finding 11's fifth spec loads Jo's watchlist, whole and under "Cannot be fetched", at 320 and 360 pixels: the row holds its five filters, each inside the window, the page does not scroll sideways, and at 320 the row wraps onto more than one line.
Finding 22: on setup's connections screen the API token's field is at most 20 rem wide, as on the Settings page, and no wider than there on a desktop, a group's fields are no wider than a section of the Settings page, its "Set" badge has a one-pixel frame, the note at the top is in the caution colour, and a field the screen refuses has an edge and a one-pixel outline in the problem colour.
The users page of the household with Jellyfin is among the pages the survey visits, so its Jellyfin column, its link forms, "Clear password" and the Jellyfin account of the form that adds a user are measured with every other page.
The `household-moved` scenario is the household after a move of the library to another account has finished, 3 releases brought over and 1 given up, as `account_move::save_state` leaves it, so the Settings page draws the move's line and its "Dismiss", which no other scenario draws; its Settings page is among the pages the survey visits.
The spec for finding 13 checks that no page, in light or in dark, has more than one filled button, and that sign-in, Search, a title's page the admin does not list, setup's admin step, the three confirmation pages, a copy's search for the right title, a copy's two confirming screens and a member's confirming screen of a change of their own film each have theirs.
A screenshot spec saves every page of the scenarios in each project, in light and in dark, and on the two desktops the two users pages, the Finished titles page and setup's library step also at 768 and 1024 pixels.
On `chromium` and `iphone` it also saves My watchlist in the rows view (`watchlist-rows.png`).
It also saves each page that draws the notice of a change with one, after a change made with one of its own buttons in a household of its own: the library's Leaving filter after an add, whose notice stands under the heading; the library after "Keep forever" on the show under way, in the grid (`library-kept`) and in the rows (`library-rows-kept`), and on the film not found yet on a window of 360 by 560 (`library-short-kept`), My watchlist after "Put back" and the search page after an add, whose notices are in the card; My watchlist after "Remove" (`watchlist-removed`), whose notice stands under the heading; a title's page; and the users page.
Each is saved whole and as the window showed it where the browser landed (`<page>-notice-window.png`), both themes' windows before either full length, since on the android project a full-length screenshot moves the page.
The specs that go through every page visit them in one tab (`ui-tests/lib/survey.js`): the sign-in page, every page of the household as its admin, the page an unknown address answers, the page that confirms removing Jo, reached by its link on the users page, and the one that confirms a move, reached by saving `tbmove-another`, then the users page of a fresh household with Jellyfin as its admin, the Settings page of a household whose move has finished, the three pages a member of the household sees differently (My watchlist, the library and the title page), the page of a show on Jo's list that she has started, with its two links, the episodes of it she started, and the confirming screen of her change of a film on her list, every setup screen, and setup's library step during the first read.
They take that last page without its `Refresh` header, so it does not load again under a measurement.
Each page of that survey (`STOPS`) also says how to show it from a fresh scenario, and the survey walks the list in one tab.

The walk of finding 12 (`clickthrough.spec.js`) opens each page the survey visits and presses every control the page draws, each once, from a scenario of its own that nothing else has touched; `docs/clickthrough.md` is the record of what each did, and a whole run of the suite fails when its record differs from that page.
A control is a link with an address, a button, an `input` of type `submit`, `image`, `button` or `reset`, a `summary`, or anything else given the role of a button (`CONTROLS` in `lib/walk.js`); the pages draw links, buttons and the bar's one `summary`, "Menu".
No control is pressed while it cannot be seen: on a window up to 48 rem the walk presses "Menu" before a control the bar holds behind it, and since above 48 rem "Menu" is not drawn, a desktop's walk presses "Menu" itself on a window 390 pixels wide and puts the window back, so that all four projects press it and their records agree; "Menu" must then be open with every control it holds in view (finding 36 of the follow-up).
It finds the controls on the page as it is drawn, once the page has settled, and holds their number to the same count of the page's HTML, less a title's availability link, which the script replaces with its answer, so a control a page gains is pressed without anyone adding it.
A control drawn only in a state no page of the survey shows is outside the walk; "Dismiss" after a finished move was one, and the survey's Settings page of the `household-moved` scenario now shows it.
The frame of a page, its navigation with "Sign out" and its footer, is pressed on the first page of each scenario and person the survey visits, and every other page of theirs must draw the same frame, the same controls with the same words and addresses.
It presses with the pointer on the desktops and with a tap on the phones, in light in all four projects: a theme changes nothing a press does, and the surveys look at every page in both.
A form is sent as the page draws it, but for the empty text boxes the spec names (the admin's name and password on sign-in, a search, a new user, a password to set, setup's admin) and a select that must have a choice and has none.
Before each press the walk asks for every image of the page, a lazy one too, and waits until each has loaded or failed, so that the press stops no poster part-way.
When the walk types in a search box that searches as the person types, it waits for that search's answer and for the form to be at rest before it presses, so that the press does not stop the search on its way, which every engine reports as a request that failed; what the search does counts as the press's.
A press fails it when it cannot be made, when the images of its page have not all loaded or failed five seconds after the walk asked for them, when anything answers 500 or more, when the page it leads to has no heading, when a link leads to an address that does not exist, when the console shows an error, a request is refused or fails, a poster's among them, also one the browser stopped or cancelled, the content security policy refuses something, or a request goes to an address off loopback while it is pressed, and when the page it leads to says nothing of what the control's words promise, by a check the spec holds for each handler.
One poster is let through: the household's `missing.jpg`, which answers 404 on purpose so that a page shows a poster whose address fails, by `watchPage(page, { allow: [BROKEN_POSTER] })` in the walk's test.
Since the walk presses a page whose images have all loaded or failed, any other poster request that fails or is stopped is the page's, in every engine; WebKit cancels a poster it cannot decode, and that fails the press.
A change of a list must come back with a notice in the good colour that names the title, wherever the page draws it, under its heading or in a card; a change on the users page, a save on the Settings page and "Take these off the lists" with a notice; and each such notice must differ from the one the page showed before the press.
A member's "Change it" on a title of their own list must come back to the title's page with a new notice in the good colour, "Changed: what DMM showed as … is now ….".
"More results" must lead to a page with more cards than before, at the fragment of a card the page before drew, whose top is inside the window and after which in the page stands a card the page before did not draw.
On a view that fell back, whose page before says "Search got no answer from TMDB for more results. Try again in a minute.", it may instead lead, while TMDB still refuses the page, to the same view saying so again, with as many cards, at a card the page before drew whose top is inside the window; such a press is kept as refused, by the rule's own check (`refused`), as `search-more-failing`'s is against the household's stub (task 13 of the follow-up fixes).
A browser can scroll to an address's fragment after the page's `load`, as WebKit did once in eighty presses of "More results", so before it reads the page a press led to, the walk waits, for no longer than the five seconds a press may take to be made, until the element the fragment names, when the page has one, has its top in the window; what it then reads is judged as ever.
The record keeps where each press ended with its fragment, so a change made from a card ends at the card's id.
A press on the users page must also lead back to the users page, and setup's "Add user" and "Remove" to its users step; a user added must be in the table and one removed gone from it; setup's "Back" must lead to the step `Setup::previous` goes back to, by the step the press was made on; and "Dismiss" must lead to the Settings page without the move's line.
A search that TMDB does not answer is kept as refused.
Every spec runs behind the proxy `playwright.config.js` gives the browsers (`use.proxy`), a closed port on loopback, with 127.0.0.1 and localhost let through, so a request to any other address fails at once, before it leaves the machine, in all four projects.
`specs/loopback.spec.js` shows it in each engine: it asks for 192.0.2.1, an address kept for documentation, and holds the refusal to the engine's own words for a proxy it cannot reach, Chromium's `net::ERR_PROXY_CONNECTION_FAILED`, Firefox's `NS_ERROR_PROXY_CONNECTION_REFUSED` and WebKit's "Could not connect to proxy server 127.0.0.1", and to coming within five seconds.
No other spec asks for an address off loopback.
The walk also refuses, with a route, a request whose address is off loopback, and its watcher keeps every request to such an address, a redirect's later hop among them, which a route is not asked about; each fails the press that made it, or the page's test when no press did.
In the other specs such a request is refused by the proxy, and a spec that watches the page for failed requests (`watchPage` in `lib/watch.js`) keeps it and fails; the pages' content security policy lets a page load nothing and send no form to another address.
A press refused for a reason the page gives is kept and does not fail, and a link that leaves the pages, TMDB's on the About page, is kept with where it leads and never followed.
The walk cannot stand for a real phone, since the phones are a desktop engine with a phone's screen and touch, nor for a screen reader, which it does not run; and it never goes back in a browser's history, so the back-forward cache is not part of it, where the spec of finding 6 sends the event a page brought back from that cache receives.
It sends each form once, as drawn, and so tries no other choice and no wrong words.
