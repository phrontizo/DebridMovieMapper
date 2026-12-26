# `settings.rs`

The settings record: one JSON value in the `ui_settings` table, under the key `SETTINGS_KEY` (`"settings"`), that holds every setting except the six that stay in the environment (`DB_PATH`, `PORT`, `RUST_LOG`, `UI_ALLOWED_HOSTS`, `RESET_PASSWORD_USER` and `RESET_PASSWORD`).
`MOVED` names the 29 environment variables whose values the record holds, in the order of the record's groups.
The design is `docs/superpowers/specs/2026-11-29-settings-page-design.md`, whose numbered rules the code cites.

## The record

`Settings` has eight groups: `debrid` (the provider, its token, `SCRAPER_ADDON_URL`, `SCRAPER_PROXY_URL` and `SCRAPER_MIN_INTERVAL_MS`), `tmdb` (`TMDB_API_KEY`), `jellyfin` (the three Jellyfin values), `quality` (the two languages, and `MAX_RESOLUTION`, `PREFER_HEVC` and `PREFER_HDR` as the points stand for them), `library` (`REMOVAL_DELAY_SECS`, `FETCH_BUDGET_PER_RUN` and `EPISODE_FILE_NAMES`), `upgrades` (the three upgrade values and the switch that removes duplicates), `advanced` (the four intervals, the two acquisition timeouts, `MAX_ACQUIRE_ATTEMPTS` and `CDN_FIRST_READ_MB`) and `identity`.
`debrid.provider` is `"realdebrid"` or `"torbox"`, and `debrid.token` is that provider's token, so the two token variables share one field.
`identity` holds the debrid account and the Jellyfin server the record's values belong to, each as the id the provider or the server gives it, kept as text exactly as it was sent (`DebridProvider::account_id`, `JellyfinClient::server_id`).
A seeded record has neither, and the first scan tick whose connection answers fills in the one that is missing (`AppState::record_identity`, `tasks.md`).
An id names a person's account or a household's server, so no log line, error or page holds one, and the `Debug` of `Identity` says only whether each is set (`the_identity_is_stored_as_it_is_and_never_shown`).
Each value is kept in the form its environment variable takes: text for the resolution (`720p`, `1080p` or `2160p`), the languages (`original`, `none` or a code) and the episode naming (`canonical` or `original`), numbers in the variable's unit (`cdn_first_read_mb` is megabytes), and booleans.
`upgrade_interval_secs` 0 is the engine turned off, and `upgrade_budget_per_tick` `None` is no cap.
`points` holds the points an admin gives each kind of release, each "Never" and the step (`points.md`); the next section says how they are kept.
Every struct is `#[serde(default)]`, so a group or a field missing from a stored record reads as its default (`points` alone reads as `None`), and a field this build does not know is ignored: a later setting is a new field with no schema version step.
`Settings::default()` is what an empty environment seeds, so the defaults are the parsers' defaults, with one exception: `dedup_remove_duplicates` defaults to `true` (`DEDUP_REMOVE_DUPLICATES_DEFAULT`), where the variable defaulted to `false`.
The `Debug` of `DebridSettings`, `TmdbSettings` and `JellyfinSettings` prints the token, the TMDB key, the Jellyfin key, the addon address and the proxy address as `<redacted>` when they are set (the addon address can hold the token, and the proxy address a password), so `Settings`' `Debug` shows no secret (`the_debug_of_settings_shows_no_secret`).
The record itself is stored as text, so a copy of the database carries every value in it, the five above included: the token, the TMDB key, the Jellyfin key, the addon address and the proxy address.

## The points

The rule numbers here are those of `docs/superpowers/specs/2026-12-21-points-design.md`.
`Settings::points` is `None` only in a record the build before the points wrote, or in one whose field is no JSON object.
`load_or_seed` fills it at start-up (`fill_points`) from the row `POINTS_KEPT_KEY` (`"points_kept"`), or, without one that decodes, from the record's two switches and its highest resolution (rules 5 and 26, `a_record_from_the_build_before_gets_its_points_from_its_switches`, `a_stored_limit_becomes_never_on_the_resolutions_above_it`).
A word for the highest resolution that nobody knows counts as 1080p, as the build before reads it.
The build before compared copies by other rules, so filling the record counts as a change of the points: once setup is finished, its time is written in the same transaction (rule 27, `its_first_start_counts_as_a_change_once_setup_is_finished`).
A new database is seeded with the points `MAX_RESOLUTION`, `PREFER_HEVC` and `PREFER_HDR` stand for and has no such time (`a_new_database_is_seeded_and_has_no_change`).

A build that does not know the field drops it when it writes the record.
Every save therefore writes the points a second time, in the row `points_kept`, in the transaction that writes the record (`every_save_of_the_record_keeps_its_points`).
When a later start finds a record without points, it takes them from that row (`going_back_and_forward_keeps_the_points`).
A switch in the record that differs from what the kept points stand for was turned in the older build, so it is turned in them too, and every other kind and the step stay as kept (`the_kept_points_win_over_the_switches`).
The highest resolution goes the same way: one raised or lowered there takes "Never" off the resolutions between or puts it on them, the resolution it names is allowed (ruling 171), and a "Never" on a lower one stays (`Points::turn_limit`, `a_limit_turned_in_the_build_before_is_applied_to_the_kept_points`).
An older build that saved nothing leaves no mark, so coming forward again notes no change and gives no day of hold.

99f926c knows the points, but not those of the sound and the channels, and it writes both the record and `points_kept` without the two rows.
Every save of this build therefore writes the points a third time, in the row `SOUND_POINTS_KEPT_KEY` (`"points_kept_with_the_sound"`), which 99f926c leaves alone.
A start that finds points which name no kind of the two rows takes the two from there (rule 43, `take_the_kept_sound`, `going_back_to_99f926c_and_forward_keeps_the_points_of_the_sound`).
Where that changes a number or a "Never", it is saved and noted as a change of the points.
Where it changes nothing, nothing is saved and no day of hold starts for it (rule 41, `the_first_start_with_the_sound_changes_nothing`).

A record can also hold points and a highest resolution that is not the one they stand for: a build that knew the points and still had the limit wrote it.
The start brings the points into line with the stored limit then, writes both rows, and notes the change like any other of the points (`points_that_do_not_stand_for_the_stored_limit_follow_it`).
From the next start on the two agree, so nothing changes again.

Before going back to the build before the points, turn off "Remove duplicates" and the upgrade engine on the Settings page (ruling 70 of the points plan).
That build reads both switches from the record.
It compares copies by resolution and source first, whatever points an admin set, and knows no hold for the points, so it starts deleting and moving slots by its own order as soon as the library is idle.
Coming forward again brings no deleted copy back.

A kept row that does not decode is passed over with a warning, and one that cannot be read stops the start as an unreadable record does (`kept_points_that_cannot_be_read_stop_the_start`).
When the filled record cannot be written, the start stops with "The points of the kinds of release could not be stored, because the database could not be written (cause). The next start tries again; check that the database file can be written and that its disk has space."

The record goes on holding `prefer_hevc`, `prefer_hdr` and `max_resolution` for a build that goes back.
They are written as the points stand for them (`Points::switches`, `Points::limit`): HEVC on when it has more than 0 points, HDR on when any HDR or Dolby Vision kind has, and as the limit the greatest of 720p, 1080p and 2160p that is not above the highest allowed resolution, so 1080p where that is 1440p (`the_build_before_reads_a_record_with_points`).
`load` and `to_config` derive the two switches the same way, and read the stored two only when there are no points.
No page shows the two switches, so only an older build turns one, and the kept points then follow it when this build starts again (`Points::turn_switches`, `a_switch_turned_in_an_older_build_sets_its_points`).
HEVC gets 15 or 0.
HDR turned off takes each HDR and Dolby Vision kind above 0 to 0, and turned on it takes each one at 0 to 4; a number below 0 stays (`a_switch_that_is_turned_leaves_a_negative_number`).
With all of them below 0 turning it on changes nothing (`a_switch_with_no_number_to_raise_stays_off`).
A form of the quality group gives a `QualityForm`, which holds the two languages, and `QualityForm::put_in` leaves the group's switches and its highest resolution as they are, whatever the form sends for them (`a_quality_form_leaves_what_the_points_stand_for`).

The fill logs at info where the points came from and, when it noted a time, that no copy is replaced, or deleted as a duplicate, for a day (`a_fill_that_notes_a_time_says_that_nothing_is_replaced_for_a_day`).
Each start with a stored record also warns once of each time, that of the languages and that of the points, which lies in the future, as one noted by a clock that ran ahead does: the library is held until a day after it (`a_time_in_the_future_is_warned_about_at_start_up`).
Times that cannot be read are warned about there too, and stop no start.

A record can be edited by hand or written by another build, so decoding brings every number inside its limits and never stops the start (`points.md`, `a_record_with_odd_points_starts`).

## The seed

`Settings::seed(lookup)` builds the record from an environment read through `lookup`.
It reads each moved variable by name and passes it through the parser `Config` has always read it with (`AcquisitionConfig::from_parts`, `WatchlistConfig::from_parts`, `UpgradeConfig::from_parts` and the `config::parse_*` functions), so a value that parser corrected is corrected the same way and with the same warning: `SCAN_INTERVAL_SECS=1` seeds 10, `MAX_RESOLUTION=banana` seeds `1080p`, `4k` seeds `2160p`, and `UPGRADE_INTERVAL_SECS=off` seeds 0.
A missing value is not an error: an environment with no token or no TMDB key seeds a record without one.
Two contradictions are errors, each with the message start-up has always given and neither holding the token nor the address: both provider tokens set ("Set only one of RD_API_TOKEN or TORBOX_API_KEY, not both", from `provider::choose_provider`), and a proxy address that is not `http` or `https` (`scraper::build_http_client`'s error).
The three Jellyfin values are kept as they are set, trimmed, and Jellyfin is on only while all three are set, as before; so the two fixed Jellyfin lines of `compose.yml` are in the record of a compose install that has no Jellyfin key.
`DEDUP_REMOVE_DUPLICATES` seeds `true` only when it is unset or blank (`seed_dedup`).
A value that is set is read as the builds before the changed default read it: a boolean word as itself, and any other word (`flase`, `dry-run`, `disabled`) as `false`, the dry run, with the parser's warning saying it falls back to `false` (`seed_keeps_a_dedup_switch_the_environment_set`).
`env_differing` reads the variable through the same function, so such a word stands for `false` there too (`env_differing_reads_a_dedup_word_that_is_no_boolean_as_off`).

## Start-up

`main` calls `load_or_seed(store, lookup)` once the store is open.
It returns the stored record when there is one, with its points filled in if it had none (above) and after the one raise of the stall timeout described below, and the environment is then not read for any moved setting.
When the database has none, it seeds one, saves it and logs at info that it did.
A record that cannot be read stops the start and nothing is written over it: `load` reads it with `Store::try_ui_setting`, which fails on a read error or a row that does not decode where `Store::ui_setting` reads as none, and fails itself on text that does not decode as `Settings`, naming only the line and column where decoding stopped.
Either failure is an `AppError::SettingsRecord` whose text `main` prints as it is and then exits 1: "The settings record in the database cannot be read (cause). It has been left as it is; restore the database from a copy, or start the build that wrote the record."
The cause is the store's own (such as "ui_settings row settings does not decode") or "it does not decode as settings at line L, column C", and never the row's contents (`a_record_that_cannot_be_read_is_reported_as_such`).
`save` writes the record and its kept points (`Store::save_settings`, `store.md`).
`save_changed` writes them together with the time of each change its `Changed` names: another sound or subtitle language than the running configuration's, or other points.
`encode` gives the stored form, the JSON texts of the record and of its points, and is the one place it is built: both saves, `Store::begin_account_move` and `Store::begin_server_move` all store what it gives.
When the seed cannot be written, `load_or_seed` stops the start with "The settings could not be written to the database (cause). Nothing was stored, so the next start reads them from the environment again; check that the database file can be written and that its disk has space." (`a_seed_that_cannot_be_written_is_reported_as_such`).
An environment the seed refuses is the seed's `AppError::Config`, which `main` prints as a `Configuration error`.

The stall timeout's default became 86 400 seconds, 24 hours, with the build of 12 December 2026, and the timeout came to time every copy with a record, one that was ready to watch and one added directly among them, where it had timed only DMM's own fetches.
A record stored before then holds a value chosen under the old meaning: the old default, 1800, or one an admin set.
`load_or_seed` raises a value below 86 400 once (rule 4 of `docs/superpowers/specs/2026-12-12-watchlist-fetch-states-design.md`), and the `ui_settings` row `STALL_TIMEOUT_RAISED_KEY` (`"stall_timeout_raised"`) records that it has.
The row `IMAGE_COUNTS_KEY` (`"image_counts_before_the_name"`) records in the same way that the database has had a start of a build that counts the size of the image before the resolution of a name.
The first such start counts as a change of the points, so nothing is replaced or deleted for a day, since every copy with a wrong name counts as another at once (`hold_for_the_image_once`, `the_first_start_that_counts_the_image_begins_a_day_of_hold_once`).
A database that goes back to an older build and forward again gets no second day.
A stored record with no such row has a `stall_timeout_secs` below 86 400 raised to 86 400 and saved; a value of 86 400 or more stays, and the row is written after the record (`a_stored_value_below_24_hours_is_raised_once`, `a_stored_value_of_24_hours_or_more_stays`).
With the row there, the record is returned as it is stored, so a value an admin sets afterwards is kept, whatever it is (`a_value_chosen_after_the_raise_stays`).
A seed writes the row before the record, so a value the environment seeded is never raised (`a_value_the_environment_seeds_stays`), and a start that stops between the two writes seeds again.
A start that stops after the raise's save and before the row finds 86 400 stored next time, and writes only the row (`a_row_that_cannot_be_written_after_the_raise_stops_the_start_and_is_written_next`).
The row's value says what happened: `seeded`, `raised` or `kept`.
A raise logs once at warn the old value and the new one, why it was raised, and that the Settings page can set another.
When the row cannot be read, the start stops with the error of a record that cannot be read and writes nothing, so a later start that can read it raises the stored value then (`a_row_that_cannot_be_read_stops_the_start_and_changes_nothing`).
When the raise cannot be written, the start stops with "The stall timeout could not be raised to its new default of 24 hours, because the database could not be written (cause). The next start tries again; check that the database file can be written and that its disk has space." (`a_raise_that_cannot_be_written_stops_the_start_and_is_tried_again`).

`env_set(lookup)` lists the moved variables set to something other than blank, in the order of `MOVED`.
`env_differing(s, lookup)` lists those of them whose value differs from what `s` holds, comparing each as its parser reads it, so `SCAN_INTERVAL_SECS=1` does not differ from a stored 10.
A token is the stored one only when it is the stored provider's variable, so the other provider's token always differs.
A Jellyfin address is compared without its trailing `/`s, as `JellyfinClient::new` reads it.
`compose.yml` always passes `JELLYFIN_URL` and `JELLYFIN_RCLONE_MOUNT_PATH`, so while the record holds no Jellyfin connection, as after an admin cleared it on the page, neither is named (`env_differing_leaves_out_the_fixed_jellyfin_lines_while_no_jellyfin_is_set`).
`MAX_RESOLUTION`, `PREFER_HEVC` and `PREFER_HDR` are never named: they say only which points a new database starts with, and the page has no such setting to make the record agree with them.
It reads the environment's values with their parsers' warnings silenced (a `NoSubscriber` scope), since those values are not the ones the service uses.
`warn_env_differing` logs one warning naming those variables, and that the Settings page holds them now, when there is at least one; it names variables only, never a value.
`main` calls it right after `load_or_seed`, so a record just seeded from the environment never warns.

## The configuration

`Settings::to_config(&self, env: &EnvOnly)` builds the running `Config` from the record and the environment-only values.
Each value goes through its variable's parser again as the text the variable would hold, so a value outside a limit (one written by hand, say) is clamped or replaced as the variable's would be, and the `Config` is always one the environment could have given (`to_config_reads_a_value_outside_its_limits_as_its_variable_would`).
`Config::provider` is set only when `debrid.provider` names a provider this build knows and the token is not blank, `Config::tmdb_api_key` only when the key is not blank, and `Config::jellyfin` only when all three Jellyfin values are set.
It takes the database path, the port and the allowed hosts from `EnvOnly`, and never the password reset: `Config` has no field for it, so a `Config` built again from the record and an `EnvOnly` cannot carry the password (`to_config_carries_no_password_reset`).
`to_config_of_a_seeded_record_equals_the_config_the_environment_gave` pins, for four environments the old `Config::from_env` accepted, every field of the `Config` that function built; its expected values were taken by running it before it was removed.
The password reset that function put in the old `Config` is compared with `EnvOnly`'s, which holds it now.
The only field that differs is `dedup_remove_duplicates`, `true` for an environment that leaves the variable unset.

## The Settings page's forms

`quality_from_form`, `library_from_form`, `upgrades_from_form` and `advanced_from_form` each read one group from a form of the Settings page (`ui.md`) through `get`, which gives a field's value, or `None` when the form does not send it.
Each returns the group, or every `FieldError` the form holds: the form field's name, which is the record field's name, and the sentence the page shows beside it.
They know nothing of HTTP or markup.

A field takes what its environment variable took, with the same limits and words (rule 7), from the constants that variable's parser uses (`config.md`).
A number must lie within its `config::Limits`, a language must be `original` (audio), `none` or `off` (subtitles), or a code `config::lang_code` takes, and `episode_file_names` one of `config::EPISODE_FILE_NAMES_WORDS`.
The upgrade interval takes 0, an off-word (`config::UPGRADE_OFF_WORDS`) or at least 600, and the upgrade budget takes a blank, for no cap, or a number within `config::UPGRADE_BUDGET_PER_TICK`.
A value the parser would have clamped or replaced is refused, and so is a value that is not a whole number where a number is wanted, or one too large for the field's type.
A subtitle code that means no language (`xx`, `zxx`) is refused, as `SubReq::parse` refuses it, while the audio takes it.
A 3-letter code the probe does not know, and `no` or `na`, are taken as the variable took them, and `to_config` warns about them as it always has.
A blank text or number field takes the default.
A checkbox the form does not send is off, since a browser sends nothing for an unticked box, and one it sends must hold one of the boolean words (`config::bool_word`); any other value is refused with "This box takes on or off.".

What is stored is the record's form of each value: trimmed, a language code lowercased, `original`, `none` and the episode file names in lower case, `off` for the subtitles as `none`, and an off-word for the upgrade interval as 0.
`to_config` therefore reads every stored value as it is, with nothing clamped or corrected (`every_value_a_form_stores_reads_back_through_to_config_unchanged`).
A refusal's message gives the accepted range or words and never repeats what was typed, for example "Type a whole number of seconds, 10 or more.", "Type a whole number of MB, from 2 to 16.", "Type original for the title's languages, or a language code such as en or eng.", "Type 0, false, no or off to turn the upgrade engine off, or a whole number of seconds, 600 or more." and "Leave it blank for no limit, or type a whole number, from 1 to 4294967295."
A whole number too large for the field's type is refused with "That number is too large." and the field's upper limit: its own where it has one, as "That number is too large. Type a whole number of MB, from 2 to 16." for `cdn_first_read_mb`, and otherwise the type's largest value, as "That number is too large. Type a whole number, from 1 to 4294967295." for `max_acquire_attempts`.
`audio_language_takes` and `subtitle_language_takes` give the sentence of what each language field takes, built from `config::AUDIO_ORIGINAL`, `config::SUBTITLE_NONE_WORDS` and the phrases saying what they do; the page shows it beside the field, and a refusal of a language repeats it.
`audio_language_note` and `subtitle_language_note` give the note the page shows beside a language field while it holds a code the start-up warning would be about: `no`, `na` or a 3-letter code the probe does not know.
The note is "`code` is" followed by the warning's own advice (`config::LangCode::advice`), such as "haw is not a language code this build knows; using it as written. ...", and a keyword, a code taken silently or a value the field refuses has none (`a_language_code_the_service_warns_about_carries_the_warnings_advice`).
`the_quality_form_takes_what_its_variables_took_and_refuses_the_rest` and the three tests beside it pin, for every field of the four groups, the smallest and the largest value taken, one beyond each, a blank, surrounding spaces and values that are not whole numbers.
`points_from_form` reads the points: for each kind its number `points_<name>` and its box `never_<name>`, where `<name>` is the kind's name in the record (`points::KIND_FIELDS`), and the step as `points_step`.
The group "Points" of the Settings page sends that form, and so does the screen that asks before a change is saved (`ui.md`).
A blank number is the one DMM starts with, and a box that is not sent is not ticked (`the_form_takes_what_the_record_holds`).
Anything but a whole number within the limits is refused beside its own field, with "Type a whole number from -10,000 to 10,000." for a kind and "Type a whole number from 1 to 10,000." for the step (`the_form_refuses_a_fraction_a_word_and_a_number_out_of_range`, `the_step_is_at_least_1`).
`EPISODE_NAMES_CHOICES` are the values the record stores for the field the page draws as a choice.

`DeletingSwitch` names the two switches that delete (rule 9): `UpgradeEngine`, which is on while `upgrade_interval_secs` is not 0, and `RemoveDuplicates`.
A build before 23 December 2026 also had `allow_resolution_downgrade` in the record: a stored value of it is read past, and the next save leaves it out (`a_value_left_of_the_switch_for_copies_above_the_limit_is_ignored`).
`DeletingSwitch::field` gives the upgrades field that turns each on, and `DeletingSwitch::is_on` says whether it is on in a group.
`switches_turned_on(old, new)` lists the switches that are off in `old`, the stored values, and on in `new`; a switch left on, or turned off, is not listed (`a_switch_that_deletes_is_turned_on_only_from_off`).
`unticked(old, new, ticked)` is rule 9's tick: the switches `new` turns on whose tick `ticked` says was not given, for each of which a save is refused (`a_switch_turned_on_without_its_tick_is_unticked`).

## The connection forms

The provider, TMDB and Jellyfin forms keep their secrets out of the page (rule 8), so a blank secret field keeps the stored value, and the release search address and its proxy each have a clear box.
What is read here is applied to the record's values under the saves lock, so each form has a function that reads it and a function that applies it.

`debrid_from_form` reads the provider form into a `DebridForm`: `provider` (one of `PROVIDER_CHOICES`, the record's spelling with the name the page shows, or none chosen), `token` (`None` while blank), the address and the proxy as a `SecretEdit` each (`Keep` while blank, `Clear` when the box `scraper_addon_url_clear` or `scraper_proxy_url_clear` is ticked, whatever is typed beside it, or `Set`), and `scraper_min_interval_ms` within `config::SCRAPER_MIN_INTERVAL_MS`, refused with "Type a whole number of milliseconds, from 100 to 60000.".
A provider this build does not know is refused with "Choose Real-Debrid or TorBox.".
`DebridForm::apply(old)` gives the record's debrid values once the form is applied to `old`, the values stored then, or every refusal it meets against them.
A token typed needs a provider chosen, and choosing another provider than `old` names needs its token typed, since the stored token belongs to the old provider: "Type the TorBox token. The token that is set is for another debrid service." (`the_provider_form_chooses_a_provider_this_build_knows_and_its_token`).
With no token anywhere and no provider chosen, the provider stays as it is.
While an address is stored, a new token or the other provider needs the address typed again or cleared, because the address can hold the old token (rule 15): "The address can hold the old token, so a new token needs the address typed again, or Clear ticked." (`a_new_token_needs_the_release_search_address_again_or_cleared`).
A new proxy, other than none, needs the same while the stored address is not an https one and the save keeps it, because the new proxy would see that address in full, where of an https address it sees only the host: "The address is not an https address, so a new proxy would see it in full: a new proxy needs the address typed again, or Clear ticked." (`a_new_proxy_needs_a_plain_http_release_search_address_again`).
The address and the proxy the record would hold, typed or kept, are checked for form by the code that builds the release search from them, `scraper::check_search_address` and `scraper::build_http_client` (rule 13), and a stored one that fails is refused too, so that a save which keeps it does not fail when the release search is built.
Neither message repeats the value: "Type an http or https address, such as https://addon.example/manifest.json, or tick Clear." and "Type an http or https proxy address, such as http://user:password@host:3128, or tick Clear. A socks proxy cannot be used.", each after "The address that is set cannot be used." or "The proxy address that is set cannot be used." for a stored one (`a_release_search_address_or_proxy_that_cannot_be_used_is_refused_without_repeating_it`).

`tmdb_from_form` gives the typed key, trimmed, or `None` for a blank field, which keeps the stored key; the key has no clear.
`jellyfin_from_form` reads the Jellyfin form into a `JellyfinForm`: `Clear` when `jellyfin_clear` is ticked, else the address, the key and the folder, each trimmed.
`JellyfinForm::apply(old)` gives no values for a clear, and otherwise the values sent with the key kept while blank: the page draws the address and the folder with their stored values, so a blank one is blank.
Values that are the record's as they are go through, even a record that holds two of the three, and otherwise each missing value is refused, since Jellyfin needs all three (`the_jellyfin_form_needs_all_three_values_or_a_clear`).
An address other than the stored one, compared as text, with the key left blank is refused beside the key (rule 16): "Type the key again: the key that is set would otherwise be sent to the new address." (`a_new_jellyfin_address_needs_the_key_typed_again`).
The same address with another folder keeps the stored key.
The `Debug` of `DebridForm`, `SecretEdit` and `JellyfinForm` shows no secret (`the_debug_of_a_connection_form_shows_no_secret`).

## A change of account or server

Two pure functions say whether a new connection is the one the record holds or a move to another, which the Settings page calls under the saves lock once the connection test has given the new id (`connections.md`, `ui.md`).

`debrid_change(stored, old, new_provider, new_account, library)` is rule 14, and answers `DebridChange::Same` or `DebridChange::Move`.
`new_provider` is a `ProviderKind`, so the record's spelling (`"realdebrid"`) and a client's name (`"real-debrid"`) cannot be confused.
While `library` is `LibraryIn::Empty` it is `Same`, since there is nothing to move.
Otherwise, when `old` names the other provider, it is a `Move`, because the other provider is always another account.
When `old` names the new provider or none, a stored account id decides: the same id is `Same`, another is a `Move` (`a_token_for_another_account_or_provider_is_a_move_while_the_library_holds_a_copy`).
A record names no provider when the database's first start under this version found no token, and its admin may then type the token of the account the library is already in; a provider name this build does not know reads as none, as `to_config` reads it.
With no account stored, the new token's listing decides: `HeldByNewAccount` is `Same` and `NotHeldByNewAccount` a `Move` (`with_no_stored_account_the_new_accounts_listing_decides`).
`listing_decides(stored, old, new_provider)` says when that is: with no account stored, and a record that names the new provider, none, or a name this build does not know.
Only then does the page list the new token's account (`Connections::library_in`); otherwise `Store::has_torrents` tells an empty library from one that holds a copy, and `debrid_change` reads no more than that (`the_listing_is_consulted_exactly_where_debrid_change_reads_it`).
Whatever it answers, the caller records `new_account` as the identity once the change is saved.

`jellyfin_change(stored, old, new_server, an_admin_has_no_password)` is rules 16 and 17, and answers `JellyfinChange::Same`, `JellyfinChange::Move` or the refusal.
A new address or key for the stored server is `Same`, the ids compared as `jellyfin_client::same_id` compares them, without regard to case or dashes, and another server is a `Move`.
With no server stored, a first connection (`old` holds none, as `to_config` reads it) is `Same`, since there is nothing to move from.
A server that replaces a connection whose server was never recorded is a `Move`.
That connection has not answered since this version first started, so it is most likely a dead server being replaced, and calling the replacement the same server would keep links to accounts of the old server and let the new one's unplayed reports clear the stored marks.
A caller should first try to read and record the present server's id through the client it holds, so that this answer is given only when that server does not answer, as the Settings page does (`Connections::present_server_id`).
Clearing Jellyfin (`new_server` `None`) is `Same`, since there is no server to move to (`another_jellyfin_server_is_a_move_and_the_same_one_is_not`).
While an admin has no local password, clearing and every `Move` are refused with `JELLYFIN_CHANGE_REFUSED`, the sentence the page shows, because that admin signs in through Jellyfin and might not be linked again on another server.
A new address or key for the stored server, and a first connection, are still allowed then (`clearing_or_moving_jellyfin_is_refused_while_an_admin_has_no_password`).
Whatever it answers, the caller records the new server's id once the change is saved.
