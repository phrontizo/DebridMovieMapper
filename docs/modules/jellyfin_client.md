# `jellyfin_client.rs`

Optional Jellyfin client.
It notifies Jellyfin of changed paths, lists Jellyfin's users, reads every movie and episode with one user's watch state, reads the server's id, checks a user's Jellyfin password, writes a played mark and a resume position for a user, and clears a user's played mark (below).
`new()` rejects a key containing `"`, `\` or `,`, which would break the quoted `Token` parameter, and an address that is not a valid URL or does not start with `http://` or `https://`.
Its error names neither the key nor the address, nor the scheme it found: an address can hold a user name and a password, and a schemeless one parses with the user name as its scheme (`a_refused_address_is_named_in_neither_the_error_nor_the_log`).
No page shows that error yet.
`from_config` builds the client from `Config::jellyfin`, the three values the settings record holds, and no longer from the environment.
It delegates to the pure `from_values`, which trims each value, gives no client when one is blank, and gives none with the warning "Failed to create Jellyfin client" when `new` refuses them.
`connections::Connections::new` builds the start-up client with it, and `Connections::build`, which a save uses, calls `new` itself, so a refusal there is an error that changes nothing (`connections.md`).
`mount_path()` returns `JELLYFIN_RCLONE_MOUNT_PATH` without its trailing slash.

## Notifications

Notifies Jellyfin of changed paths via `POST /Library/Media/Updated`, authenticating with `Authorization: MediaBrowser Token="<key>"` (newer Jellyfin releases disable the legacy `X-Emby-Token` header by default; 10.x accepts the same scheme).
A send that fails to connect, times out, or loses its connection after the request was sent (a reset, or a close before any response, as when Jellyfin restarts mid-request) is retried every 5 s, up to 10 sends; a 502/503/504 or 429 is retried the same way, and any other status or error gives up.
Each transient error is logged with its cause chain (`error_chain`: the error and its `source()` chain, since reqwest's Display names only the kind and URL), so a DNS failure, a refused port and a TLS error read differently, and the give-up line names the last cause.

## Reads

The routes and fields below were checked against Jellyfin 10.11.11, except the sign-in; `/System/Info` was checked by the live test against a 10.11 server.
`users()` is `GET /Users` with the API key, and returns each account's `Id` and `Name`.

`server_id()` is `GET /System/Info` with the API key, and returns the answer's `Id`, the server's own id, as text exactly as Jellyfin sends it.
`server_info()` is the same request, and returns that id with the server's version: `major.minor` of the answer's `Version`, or none when it cannot be read so (`server_info_reads_the_id_and_the_version_the_writes_need`).
`ServerInfo::takes_writes` says whether the server can take the two writes below: one known to be older than `WRITES_FROM` (10.9) cannot, and one whose version could not be read refuses nothing.
`ServerInfo`'s `Debug` hides the id.
The settings record keeps it to tell a new address or key for the same server from another server (rule 16), so it is never logged, put in an error or shown.
In Jellyfin 10.11's source (`SystemController`, `SystemManager`) the route needs the `FirstTimeSetupOrIgnoreParentalControl` policy, which an API key meets as an administrator, and its `Id` is the server's `SystemId`, as is the `Id` of the anonymous `GET /System/Info/Public`; the client uses the authenticated route, so the id comes from an answer the configured key was accepted for.
The answer is read as JSON without a typed field, so no decode error can quote a part of it, and an answer without an `Id` is an `AppError::Upstream` that quotes nothing.
It is sent once, with no retry, because the scan tick that reads it tries again at its next run (`server_id_reads_the_servers_id`, `server_id_is_sent_once_and_needs_an_id_in_the_answer`).

`user_items(user_id)` pages through `GET /Items?userId=…&recursive=true&includeItemTypes=Movie,Episode&fields=ProviderIds,Path&enableUserData=true&enableImages=false`, asking for 1,000 items at a time.
It stops when the items read reach the first page's `TotalRecordCount`.
`enableImages=false` leaves out the image tags, which cuts a 1,000-item page from about 1.8 MB to 1.1 MB.
It then pages the same way through `GET /Items?recursive=true&includeItemTypes=Series&fields=ProviderIds`, which names no user, to map each episode's `SeriesId` to its series' TMDB id.
A failure on any page of either listing fails the whole read, so a caller never acts on part of the library.
Either listing also fails when a page comes back empty before that total, when a page's `TotalRecordCount` differs from the first page's, or when an item `Id` comes back twice.
Those happen when the library changes during the read (a rescan this service asked for, say), because offset paging then drops or repeats an item.
Only movies and episodes are read, and an item of any other `Type` is skipped.

Each `JellyfinItem` is read from these fields:

- `tmdb_id`: a movie's own `ProviderIds.Tmdb`, which Jellyfin sends as a string.
  An episode takes its series' id and never its own `ProviderIds.Tmdb`, which would name the episode in TMDB.
- `season` and `episode`: an episode's `ParentIndexNumber` and `IndexNumber`.
  A movie has neither.
  A file holding several episodes reports its first one in `IndexNumber`, and `IndexNumberEnd`, its last, is not read.
- `played`: `UserData.Played`.
  An item with no `UserData` reads as unplayed, with no position and no time.
- `position_secs`: `UserData.PlaybackPositionTicks` divided by 10,000,000.
- `last_played_at`: `UserData.LastPlayedDate` in unix seconds.
  Jellyfin writes it in UTC with 2 to 7 fractional digits, and the fraction is dropped.
  A date that does not parse, or falls before 1970 (Jellyfin's empty date), gives `None` and a debug line that names the item's id and never its title.

`user_item(user_id, item_id)` is `GET /Items?userId=…&ids=…` with the same fields, plus `GET /Items?ids=<SeriesId>&fields=ProviderIds` for an episode's series.
It returns `Ok(None)` when the answer holds no movie or episode with that id, compared without dashes or case.
An unknown user id gets a 404 from Jellyfin, which is an error.

`authenticate(username, password)` posts `{"Username","Pw"}` to `/Users/AuthenticateByName`.
Jellyfin opens a session for the user it signs in and needs a client identity for that, so the request sends `Authorization: MediaBrowser Client="DebridMovieMapper", Device="DebridMovieMapper", DeviceId="debridmoviemapper", Version="<crate version>"` and no API key.
A 2xx gives `Ok(Some(User.Id))`, and a 401, or a 403 for a disabled or locked account, gives `Ok(None)`.
`auth::sign_in` compares that id with the user's linked one through `same_id`, the comparison item ids use, without regard to case or dashes.
Any other status, or no answer at all, is an error.
The access token in a successful answer is never parsed.
The sign-in is tested only against the loopback server, so its 401 and 403 handling is unverified against a real Jellyfin.

## Writes

The writes are the only requests besides the notification and the sign-in that are not a GET.
Only `jellyfin_move::write_outstanding` sends the played mark and the resume position, after a move to another server, a link on a server other than the one a user's state was read from, or a correction that moved a play (`jellyfin_move.md`).
Both are `POST /UserItems/{itemId}/UserData?userId=…` with the API key and a JSON body, Jellyfin 10.11's `ItemsController.UpdateItemUserData`.
The route is in Jellyfin's `release-10.9.z` and not in `release-10.8.z`, so the writes need Jellyfin 10.9 or later (`WRITES_FROM`); an older server answers every write with a 404, and a move to one is refused (`ui.md`).
In 10.11's source (`UserDataManager.SaveUserData` with an `UpdateUserItemDataDto`) that request sets only the fields the body holds, and an API key may send it for any user, since it counts as an administrator (`RequestHelpers.GetUserId`, `AssertCanUpdateUser`).
`mark_played(user_id, item_id, played_at)` sends `Played: true` and, when the mark has a date, `LastPlayedDate` in UTC to the second (`mark_played_sends_the_played_mark_with_its_date_to_the_users_item`).
A mark with no date sends no date, so the item stays undated there.
`set_resume(user_id, item_id, position_secs, played_at)` sends `PlaybackPositionTicks`, the seconds times 10,000,000, with 0 clearing the position, and, when the position has a time, `LastPlayedDate` in UTC to the second (`set_resume_sends_the_position_in_ticks_and_its_time_when_it_has_one`).
Jellyfin orders a user's "Continue Watching" by that date, so a position written with no date would land at the end of the row.

The route Jellyfin's clients use to mark an item played, `POST /UserPlayedItems/{itemId}?datePlayed=…` (`PlaystateController.MarkPlayedItem`), is not used.
It adds one to the play count whenever it is given a date, resets the resume position, and logs a session for the API key against the user (`RequestHelpers.GetSession`).
Given no date, it stamps the item with the time of the request when the item had none, and the next reading would store that as a play made just then, which could finish a title on a list or count as the user starting it.

`clear_played(user_id, item_id)` is the one write that undoes a mark, and only a correction sends it, for the item whose play moved to another title (rule 27 of the re-match design).
It is `DELETE /UserPlayedItems/{itemId}?userId=…` with the API key and no body, which Jellyfin 10.9 and later answer by clearing the user's played mark of the item, its resume position and its date of last play (`clear_played_sends_the_unplayed_mark_for_the_users_item`).

Each id must be a Jellyfin id (`jellyfin_sync::is_jellyfin_id`), since it goes into the path and the query, and any other is refused with no request (`a_write_for_an_id_that_is_not_a_jellyfin_id_sends_nothing`, `clear_played_is_sent_once_and_refused_for_an_id_that_is_not_a_jellyfin_id`).
A write is sent once, with no retry: the next sync tries a played mark or a position again, and a clear that fails leaves rule 26 of the re-match design to keep the old mark from bringing the play back.
The three share `write_to_item`.
A status that fails a write is an `AppError::UpstreamStatus` named "Jellyfin played mark", "Jellyfin resume position" or "Jellyfin unplayed mark", and neither it nor a transport failure's text holds the key or the address (`a_write_is_sent_once_and_its_failure_names_no_key_and_no_address`).
A connect error's `Debug` names the socket address, as every read's does, so a log line shows an error by its `Display`.
The client logs nothing about a write.

## Retries

Every read but `server_id` and `server_info`, and the sign-in, retry a transport failure (one while the body is read included), a 429 and any 5xx three times, 2 s apart, so a request is sent at most four times; those two send their one request once.
Any other status is not retried.
Each retry is logged at warn level with the request's name (`user list`, `item listing from 2000`, `sign-in` and so on) and the cause, and nothing else about the request, so the password never reaches a log.
A status that fails the request is an `AppError::UpstreamStatus` that carries the status, whose text is such as "Unexpected upstream response: Jellyfin item listing from 2000: status 500 Internal Server Error", so a connection test can tell a refused key from a server that is down (`a_read_the_server_refuses_carries_its_status`).
A transport failure is an `AppError::Http`, and an answer that does not decode an `AppError::Upstream`; none carries the URL.
`tests/jellyfin_live_test.rs` runs the reads against a real server, and one played mark that it skips unless `JELLYFIN_LIVE_WRITE=1` is set (`docs/development.md`).
