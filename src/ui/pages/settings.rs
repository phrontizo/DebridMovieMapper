//! The admin's Settings page: every group of the settings record, each a form with its own Save
//! (rule 6 of the settings design). The three connections come first, the provider with its token
//! and the release search, the TMDB key and Jellyfin, then quality, the library, upgrades and
//! clean-up, and the advanced values.
//!
//! Every route needs a session whose user is an admin, judged from the user record read for the
//! request, and answers 403 to anyone else, as the users page does. The page shows the stored
//! record, read once per request, and never a secret: a secret's field is drawn empty, with whether
//! one is set beside it (rule 8). A save reads its group with the group's form function
//! (`settings::quality_from_form` and its neighbours), which refuses a value outside its
//! variable's limits (rule 7), then changes the record as it is stored when the save runs
//! (`AppState::change_settings`), assigning that group only. A save that turns on a switch that
//! deletes needs that switch's tick, which `settings::unticked` asks of the stored record under
//! the same lock (rule 9). A save that goes through redirects with a notice in the query; one that
//! is refused answers 400 and draws the page again, with each message beside its field and the
//! form's values as they were sent, its secrets left out, and changes nothing.
//!
//! A connection's save tests the connection first, with no lock held (rule 12). Under the saves
//! lock, and against the record it changes, it then decides whether the new values are the account
//! or the server the record holds, saved as any other value, or a move to another (rules 14 and
//! 16). A move saves nothing: the page asks the admin to confirm it, and holds the change in memory
//! until then ([`PendingMoves`]), never in the page.

use super::{form_error, message, not_found};
use crate::app_state::SettingsNotChanged;
use crate::config::bool_word;
use crate::error::{AppError, ConnectionFailure};
use crate::provider::ProviderKind;
use crate::settings::{
    advanced_from_form, audio_language_note, audio_language_takes, debrid_change, debrid_from_form,
    episode_names_text, jellyfin_change, jellyfin_from_form, library_from_form, listing_decides,
    provider_label, quality_from_form, subtitle_language_note, subtitle_language_takes,
    tmdb_from_form, unticked, upgrades_from_form, DebridChange, DebridForm, DebridSettings,
    DeletingSwitch, FieldError, JellyfinChange, JellyfinForm, JellyfinSettings, LibraryIn,
    Settings, UpgradeSettings, EPISODE_NAMES_CHOICES, PROVIDER_CHOICES, RESOLUTION_CHOICES,
};
use crate::ui::html::{layout, Nav};
use crate::ui::http::{page, read_form, redirect, Form, MAX_FORM_BYTES};
use crate::ui::Ctx;
use crate::users::Role;
use crate::vfs::EpisodeNames;
use dav_server::body::Body;
use hyper::{Method, Request, Response, StatusCode};
use maud::{html, Markup};
use std::collections::HashMap;
use std::time::Duration;
use tracing::{info, warn};

/// The page.
const SETTINGS: &str = "/ui/settings";

/// Where a move to another account or server is confirmed.
const CONFIRM: &str = "/ui/settings/confirm";

/// How long a move waits for its confirmation.
const CONFIRMATION_LIFETIME: Duration = Duration::from_secs(600);

/// Rule 10, beside the resolution limit.
pub(crate) const RESOLUTION_SENTENCE: &str = "A change can bring a deletion forward. When you \
     raise it, the upgrade engine can replace copies with ones of a higher resolution. When you \
     lower it while copies above the highest resolution are replaced (under upgrades and \
     clean-up), the copies above the new limit are replaced. A copy that is replaced is deleted.";
/// Rule 10, beside the audio language.
pub(crate) const AUDIO_SENTENCE: &str = "A change can bring a deletion forward. Removing \
     duplicates chooses which copy to keep by the audio language, and the upgrade engine which \
     release to adopt, so a copy already in the library can be deleted. Each copy still being \
     checked is also checked against the new language, and one that fails is deleted.";
/// Rule 10, beside the subtitle language.
pub(crate) const SUBTITLE_SENTENCE: &str = "A change can bring a deletion forward. Each copy \
     still being checked is checked against the new language, and one that fails is deleted. The \
     upgrade engine adopts only a release that passes this check, so after a change it can adopt \
     a release the old language held back, and it deletes the copy that release replaces.";
/// Rule 10, beside the removal delay.
pub(crate) const REMOVAL_DELAY_SENTENCE: &str = "A title on no list leaves the library this long \
     after its last entry came off. Shortening it brings forward the removal of every title \
     already leaving.";
/// Rule 11, beside the episode file names.
pub(crate) const EPISODE_NAMES_SENTENCE: &str = "Changing it renames every episode file, and a \
     media server then reads the library again. The files are renamed once nothing in the library \
     has been read for the idle time under upgrades and clean-up.";
/// Rule 9, beside the upgrade interval, which turns the upgrade engine on.
pub(crate) const UPGRADE_ENGINE_SENTENCE: &str = "Every interval, the upgrade engine looks for \
     better releases of the titles in the library. When it finds one, it puts it in place and \
     deletes the copy it replaces, and a copy added to the library directly can be replaced too. \
     It also gathers a show's single episodes into a whole season and deletes the single \
     episodes. It changes a copy only once that copy has not been read for the idle time below.";
/// Rule 9, beside the removal of duplicates.
pub(crate) const DEDUP_SENTENCE: &str = "When the library holds a title more than once, this \
     deletes the extra copies: it keeps the best copy of a film, and for a show the copies that \
     between them hold every episode. A copy added to the library directly can be deleted too. \
     Off, the copies it would delete are only listed in the log, though a second copy of the very \
     same release is deleted either way.";
/// Rule 9, beside the replacing of copies above the resolution limit.
pub(crate) const DOWNGRADE_SENTENCE: &str = "When a copy in the library is above the highest \
     resolution, the upgrade engine replaces it with one within the limit and deletes it. A copy \
     with nothing to replace it is kept. Off, a copy above the limit stays as it is.";

/// What a save that turns on a switch that deletes, without its tick, says beside the tick.
pub(crate) const TICK_NEEDED: &str = "Tick the box to say you have read what this deletes.";

/// What a refused form says above its fields.
const REFUSED: &str =
    "Nothing in this group was saved. The message beside each marked field says why.";

/// Beside the provider token.
const TOKEN_HINT: &str = "Leave it empty to keep the token that is set. While the library holds \
     a copy, a token for another account, or for the other provider, moves the library there, and \
     you are asked to confirm that first.";
/// Beside the release search address.
const ADDON_HINT: &str = "A Stremio addon's address, such as \
     https://addon.example/manifest.json. With none, the default release search is used with the \
     token. The address can hold the token, so it is never shown. Leave it empty to keep the one \
     that is set.";
/// Beside the release search's proxy.
const PROXY_HINT: &str = "An http or https proxy that release searches go through, such as \
     http://user:password@host:3128. It is never shown. Leave it empty to keep the one that is \
     set. A new proxy needs a release search address that is not https typed again, since the \
     proxy would see it in full.";
/// Beside the TMDB key.
const TMDB_HINT: &str = "Leave it empty to keep the key that is set.";
/// Beside Jellyfin's address.
const JELLYFIN_URL_HINT: &str = "Jellyfin's address, such as http://jellyfin:8096. An address \
     and key for another Jellyfin server move the service there, and you are asked to confirm \
     that first.";
/// Beside the Jellyfin key.
const JELLYFIN_KEY_HINT: &str = "An API key from Jellyfin's dashboard. Leave it empty to keep \
     the key that is set, unless the address changes: a new address needs the key typed again.";
/// Beside the folder Jellyfin finds the library in.
const JELLYFIN_MOUNT_HINT: &str =
    "The folder Jellyfin finds the library's files in, such as /media.";
/// Beside the box that clears the Jellyfin connection.
const JELLYFIN_CLEAR_HINT: &str = "Jellyfin is then no longer told about changes or read for \
     what users have watched, and a user linked to Jellyfin can sign in only with a password set \
     here.";

/// Above the provider's form while the stored token builds no client.
pub(crate) const TOKEN_UNUSABLE: &str = "The token that is set cannot be used, so nothing in the \
     library can be read or fetched until one that works is saved.";
/// Above the provider's form while the stored release search builds none.
pub(crate) const SEARCH_UNUSABLE: &str = "The release search that is set cannot be used, so no \
     release can be found until its address or proxy is changed.";
/// Above Jellyfin's form while the stored connection builds no client.
pub(crate) const JELLYFIN_UNUSABLE: &str = "The Jellyfin connection that is set cannot be used. \
     Type its address and key again, or clear it.";

/// Above a connection's form when the record, or the library, changed while the new values were
/// being tested.
pub(crate) const CHANGED: &str = "These settings, or the library, changed while the new values \
     were being tested, so nothing was saved. Look at them again and save once more.";
/// The notice after a confirmation that cannot be used.
pub(crate) const CONFIRMATION_GONE: &str = "That confirmation can no longer be used: it was used \
     already, it is more than ten minutes old, it is another admin's, or the service does not \
     know it, as after a restart. Nothing was changed.";

/// Rules 30 to 35, in the order a move does them, for the provider whose name is `label`.
pub(crate) fn account_move_points(label: &str) -> [String; 6] {
    [
        "The service notes every copy in the library: its release, its title and the episodes \
         it holds. A copy of a title that is leaving is not noted, so it is not brought over."
            .to_string(),
        "It then forgets the copies in the present account and switches to the new one, in one \
         step. From then on the library is what the new account holds, and the present account is \
         never touched again: nothing is deleted there."
            .to_string(),
        format!(
            "It asks the new account for each noted release in turn, as fast as {label} allows. \
             A release the new account supplies is checked like any release that is fetched, and \
             takes the place the old copy had: the same title and the same episodes."
        ),
        "A release the new account cannot supply is given up. If its title is on a list, another \
         release of it is searched for, as for any listed title the library lacks."
            .to_string(),
        "Whatever the new account already holds joins the library, as a copy added to the \
         library directly does."
            .to_string(),
        "The users, their lists and what they have watched stay as they are. Until a title's \
         copy arrives it shows as being fetched, and a media server sees its files go and come \
         back."
            .to_string(),
    ]
}

/// How the service came to call a change a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Basis {
    /// The record names another account or server, or the other provider.
    Known,
    /// The record names none, and the service infers it: the new account lists half of the
    /// library's copies or fewer, or the server the service uses now could not be told from the
    /// new one.
    Inferred,
}

/// What a move to another debrid account is, before rules 30 to 35 say what it does: what the
/// service knows, or, where it infers the move, what it found.
pub(crate) fn account_move_lead(label: &str, basis: Basis) -> String {
    match basis {
        Basis::Known => format!(
            "This token belongs to another account than the one the library is in now, so saving \
             it moves the library to the {label} account it belongs to. Nothing has been saved yet."
        ),
        Basis::Inferred => format!(
            "The service has no record of which account the library is in, and the {label} \
             account this token belongs to holds half of the library's copies or fewer, so saving \
             it moves the library to that account. Nothing has been saved yet."
        ),
    }
}

/// What a move to another Jellyfin server is, before rules 37 to 43 say what it does: what the
/// service knows, or, where it infers the move, what it found.
pub(crate) fn server_move_lead(basis: Basis) -> &'static str {
    match basis {
        Basis::Known => {
            "This address and key lead to another Jellyfin server than the one the service uses \
             now, so saving them moves the service to that server. Nothing has been saved yet."
        }
        Basis::Inferred => {
            "The service has no record of which Jellyfin server it uses now, so it cannot tell \
             whether this address and key lead to the same one, and saving them moves the service \
             to the server they lead to. Nothing has been saved yet."
        }
    }
}

/// Rules 37 and 39 to 43, in the order a move does them. Rule 38 refuses the move before this
/// page is drawn.
pub(crate) const SERVER_MOVE_POINTS: [&str; 6] = [
    "Each user is linked again. A user whose Jellyfin user name is on the new server is linked at \
     once to the new server's account of that name, and a user with no match is left unlinked, \
     for you to link on the users page. The page then lists who was linked and who was not.",
    "For each user linked to the new server, what they have watched is written to it: a played \
     mark with its date, and the position to resume from, for every item the new server holds.",
    "A title the new server does not hold yet has nowhere to take this, because Jellyfin keeps it \
     per item of its own library. It is kept, and written when the server first reports the \
     title.",
    "Until it has been written for an item, the new server's report that the item is unplayed \
     does not clear what is stored. After that, such a report means the user marked the item \
     unplayed there.",
    "Where the new server already has a played mark or a position for an item, a played mark is \
     never undone, and the later of two positions wins.",
    "A write that fails is tried again at the next sync, and nothing is cleared when one fails.",
];

/// What confirming a move to another debrid account answers while that move is not built.
pub(crate) const ACCOUNT_MOVE_UNAVAILABLE: &str = "Moving the library to another account is not \
     available yet, so nothing was saved: the library stays in the account it is in, with the \
     token that is set.";
/// What confirming a move to another Jellyfin server answers while that move is not built.
pub(crate) const SERVER_MOVE_UNAVAILABLE: &str = "Moving to another Jellyfin server is not \
     available yet, so nothing was saved: the service keeps the Jellyfin connection that is set.";

/// Whether a path belongs to this page: `/ui/settings` or anything under `/ui/settings/`.
pub(crate) fn is_settings_path(path: &str) -> bool {
    path == SETTINGS || path.starts_with("/ui/settings/")
}

/// How a field is drawn.
#[derive(Clone, Copy)]
enum Kind {
    /// A whole number, typed.
    Number,
    /// Words, typed.
    Text,
    /// One of `choices`, the values the record stores. `says`, when given, is what they do, said
    /// before the field's other sentences.
    Choice {
        choices: &'static [&'static str],
        says: Option<fn() -> String>,
    },
    /// The provider: one of `settings::PROVIDER_CHOICES`, shown by its name.
    Provider,
    /// A language, typed. `takes` is the sentence of what the field takes, said before its other
    /// sentences, and `note` the note beside it while its value is one the start-up warning would
    /// be about.
    Language {
        takes: fn() -> String,
        note: fn(&str) -> Option<String>,
    },
    /// A checkbox, sent as `on` when ticked.
    Switch,
    /// A secret (rule 8): drawn empty every time, with whether the record holds one beside its
    /// label. A blank field keeps the stored one.
    Secret,
}

/// One field of a group.
struct Field {
    /// The form field's name: the record field's name, with the group in front of it for TMDB
    /// and Jellyfin, so that no two fields on the page share one.
    name: &'static str,
    label: &'static str,
    kind: Kind,
    /// The sentences under the field: what it does and, for rules 9 to 11, what a change can
    /// delete, bring forward or rename.
    hint: &'static [&'static str],
}

/// What each episode naming does, named as the record stores them.
fn episode_names_say() -> String {
    format!(
        "{} names each episode file from the episode it holds, such as Show (2010) - S01E02.mkv, \
         and {} keeps the file's own name.",
        episode_names_text(EpisodeNames::Canonical),
        episode_names_text(EpisodeNames::Original)
    )
}

const DEBRID: [Field; 7] = [
    Field {
        name: "provider",
        label: "Provider",
        kind: Kind::Provider,
        hint: &[],
    },
    Field {
        name: "token",
        label: "API token",
        kind: Kind::Secret,
        hint: &[TOKEN_HINT],
    },
    Field {
        name: "scraper_addon_url",
        label: "Release search address",
        kind: Kind::Secret,
        hint: &[ADDON_HINT],
    },
    Field {
        name: "scraper_addon_url_clear",
        label: "Clear the release search address",
        kind: Kind::Switch,
        hint: &[],
    },
    Field {
        name: "scraper_proxy_url",
        label: "Release search proxy",
        kind: Kind::Secret,
        hint: &[PROXY_HINT],
    },
    Field {
        name: "scraper_proxy_url_clear",
        label: "Clear the release search proxy",
        kind: Kind::Switch,
        hint: &[],
    },
    Field {
        name: "scraper_min_interval_ms",
        label: "Time between release searches, in milliseconds",
        kind: Kind::Number,
        hint: &["The shortest time between two release searches."],
    },
];

const TMDB: [Field; 1] = [Field {
    name: "tmdb_api_key",
    label: "TMDB API key",
    kind: Kind::Secret,
    hint: &[TMDB_HINT],
}];

const JELLYFIN: [Field; 4] = [
    Field {
        name: "jellyfin_url",
        label: "Jellyfin address",
        kind: Kind::Text,
        hint: &[JELLYFIN_URL_HINT],
    },
    Field {
        name: "jellyfin_api_key",
        label: "Jellyfin API key",
        kind: Kind::Secret,
        hint: &[JELLYFIN_KEY_HINT],
    },
    Field {
        name: "jellyfin_rclone_mount_path",
        label: "Library folder in Jellyfin",
        kind: Kind::Text,
        hint: &[JELLYFIN_MOUNT_HINT],
    },
    Field {
        name: "jellyfin_clear",
        label: "Clear the Jellyfin connection",
        kind: Kind::Switch,
        hint: &[JELLYFIN_CLEAR_HINT],
    },
];

const QUALITY: [Field; 5] = [
    Field {
        name: "max_resolution",
        label: "Highest resolution",
        kind: Kind::Choice {
            choices: &RESOLUTION_CHOICES,
            says: None,
        },
        hint: &[RESOLUTION_SENTENCE],
    },
    Field {
        name: "audio_language",
        label: "Audio language",
        kind: Kind::Language {
            takes: audio_language_takes,
            note: audio_language_note,
        },
        hint: &[AUDIO_SENTENCE],
    },
    Field {
        name: "subtitle_language",
        label: "Subtitle language",
        kind: Kind::Language {
            takes: subtitle_language_takes,
            note: subtitle_language_note,
        },
        hint: &[SUBTITLE_SENTENCE],
    },
    Field {
        name: "prefer_hevc",
        label: "Prefer HEVC (H.265)",
        kind: Kind::Switch,
        hint: &[],
    },
    Field {
        name: "prefer_hdr",
        label: "Prefer HDR",
        kind: Kind::Switch,
        hint: &[],
    },
];

const LIBRARY: [Field; 3] = [
    Field {
        name: "removal_delay_secs",
        label: "Removal delay, in seconds",
        kind: Kind::Number,
        hint: &[REMOVAL_DELAY_SENTENCE],
    },
    Field {
        name: "fetch_budget_per_run",
        label: "Searches per run",
        kind: Kind::Number,
        hint: &["The most searches one run of the watchlist or the episode check starts."],
    },
    Field {
        name: "episode_file_names",
        label: "Episode file names",
        kind: Kind::Choice {
            choices: &EPISODE_NAMES_CHOICES,
            says: Some(episode_names_say),
        },
        hint: &[EPISODE_NAMES_SENTENCE],
    },
];

const UPGRADES: [Field; 5] = [
    Field {
        name: "upgrade_interval_secs",
        label: "Upgrade interval, in seconds; 0 or off turns the upgrade engine off",
        kind: Kind::Text,
        hint: &[UPGRADE_ENGINE_SENTENCE],
    },
    Field {
        name: "upgrade_budget_per_tick",
        label: "Titles per upgrade pass (blank for no limit)",
        kind: Kind::Number,
        hint: &["The most titles one pass of the upgrade engine looks at."],
    },
    Field {
        name: "upgrade_idle_secs",
        label: "Idle time, in seconds",
        kind: Kind::Number,
        hint: &[
            "Removing duplicates, removing a title nobody lists and renaming episode files wait \
             until nothing in the library has been read for this long, and the upgrade engine \
             waits until the copies it changes have not been read for this long.",
        ],
    },
    Field {
        name: "dedup_remove_duplicates",
        label: "Remove duplicates",
        kind: Kind::Switch,
        hint: &[DEDUP_SENTENCE],
    },
    Field {
        name: "allow_resolution_downgrade",
        label: "Replace copies above the highest resolution",
        kind: Kind::Switch,
        hint: &[DOWNGRADE_SENTENCE],
    },
];

const ADVANCED: [Field; 8] = [
    Field {
        name: "scan_interval_secs",
        label: "Library scan interval, in seconds",
        kind: Kind::Number,
        hint: &["How often the library is read and its new titles identified."],
    },
    Field {
        name: "watchlist_sync_interval_secs",
        label: "Watchlist interval, in seconds",
        kind: Kind::Number,
        hint: &[
            "How often the lists are applied: listed films are fetched, and titles nobody lists \
             are removed once their delay is over.",
        ],
    },
    Field {
        name: "episode_check_interval_secs",
        label: "Episode check interval, in seconds",
        kind: Kind::Number,
        hint: &["How often the aired episodes of listed shows are fetched."],
    },
    Field {
        name: "jellyfin_sync_interval_secs",
        label: "Jellyfin sync interval, in seconds",
        kind: Kind::Number,
        hint: &["How often what each user has watched is read from Jellyfin."],
    },
    Field {
        name: "stall_timeout_secs",
        label: "Stall timeout, in seconds",
        kind: Kind::Number,
        hint: &[
            "How long a copy being fetched may go without progress. When the time passes, the \
             copy is deleted, and another release is fetched in its place unless the title is \
             leaving the library or first-start setup is not finished.",
        ],
    },
    Field {
        name: "acquire_dead_timeout_secs",
        label: "Dead fetch timeout, in seconds",
        kind: Kind::Number,
        hint: &[
            "How long a copy just added may stay unresolved. When the time passes, the copy is \
             deleted, and another release is fetched in its place unless the title is leaving the \
             library or first-start setup is not finished.",
        ],
    },
    Field {
        name: "max_acquire_attempts",
        label: "Releases tried per fetch",
        kind: Kind::Number,
        hint: &["How many of the best releases one fetch tries to add."],
    },
    Field {
        name: "cdn_first_read_mb",
        label: "First read, in MB",
        kind: Kind::Number,
        hint: &["How much of a file the first read fetches when a player opens it."],
    },
];

/// One of the groups this page edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    Debrid,
    Tmdb,
    Jellyfin,
    Quality,
    Library,
    Upgrades,
    Advanced,
}

impl Group {
    pub(crate) const ALL: [Group; 7] = [
        Group::Debrid,
        Group::Tmdb,
        Group::Jellyfin,
        Group::Quality,
        Group::Library,
        Group::Upgrades,
        Group::Advanced,
    ];

    /// The last part of the group's save route, `/ui/settings/{slug}`, and of its notice's query.
    fn slug(self) -> &'static str {
        match self {
            Group::Debrid => "debrid",
            Group::Tmdb => "tmdb",
            Group::Jellyfin => "jellyfin",
            Group::Quality => "quality",
            Group::Library => "library",
            Group::Upgrades => "upgrades",
            Group::Advanced => "advanced",
        }
    }

    fn from_slug(slug: &str) -> Option<Group> {
        Group::ALL.into_iter().find(|group| group.slug() == slug)
    }

    fn heading(self) -> &'static str {
        match self {
            Group::Debrid => "Provider and release search",
            Group::Tmdb => "TMDB",
            Group::Jellyfin => "Jellyfin",
            Group::Quality => "Quality",
            Group::Library => "Library",
            Group::Upgrades => "Upgrades and clean-up",
            Group::Advanced => "Advanced",
        }
    }

    /// The group's name in a sentence.
    fn named(self) -> &'static str {
        match self {
            Group::Debrid => "provider and release search",
            Group::Tmdb => "TMDB",
            Group::Jellyfin => "Jellyfin",
            Group::Quality => "quality",
            Group::Library => "library",
            Group::Upgrades => "upgrade and clean-up",
            Group::Advanced => "advanced",
        }
    }

    /// The label of the group's Save.
    fn button(self) -> String {
        match self {
            Group::Tmdb => "Save TMDB key".to_string(),
            Group::Jellyfin => "Save Jellyfin".to_string(),
            _ => format!("Save {}", self.heading().to_lowercase()),
        }
    }

    /// What a save of the group is: a connection's, tested before it is saved (rule 12), or a save
    /// of values.
    fn saves(self) -> Saves {
        match self {
            Group::Debrid => Saves::Connection(Connection::Debrid),
            Group::Tmdb => Saves::Connection(Connection::Tmdb),
            Group::Jellyfin => Saves::Connection(Connection::Jellyfin),
            Group::Quality => Saves::Values(Values::Quality),
            Group::Library => Saves::Values(Values::Library),
            Group::Upgrades => Saves::Values(Values::Upgrades),
            Group::Advanced => Saves::Values(Values::Advanced),
        }
    }

    fn fields(self) -> &'static [Field] {
        match self {
            Group::Debrid => &DEBRID,
            Group::Tmdb => &TMDB,
            Group::Jellyfin => &JELLYFIN,
            Group::Quality => &QUALITY,
            Group::Library => &LIBRARY,
            Group::Upgrades => &UPGRADES,
            Group::Advanced => &ADVANCED,
        }
    }

    /// What the page says once the group is saved: when its values apply (rules 19 and 20, and
    /// rule 21 for the episode file names).
    fn saved(self) -> &'static str {
        match self {
            Group::Debrid => {
                "The provider and release search settings are saved and in use from now."
            }
            Group::Tmdb => "The TMDB key is saved and in use from now.",
            Group::Jellyfin => "The Jellyfin settings are saved and in use from now.",
            Group::Quality => {
                "The quality settings are saved. They apply from the next run of each job."
            }
            Group::Library => {
                "The library settings are saved. They apply from the next run of each job, and \
                 new episode file names once nothing in the library has been read for the idle \
                 time."
            }
            Group::Upgrades => {
                "The upgrade and clean-up settings are saved. They apply from the next run of \
                 each job, and the interval from the next wait."
            }
            Group::Advanced => {
                "The advanced settings are saved. They apply from the next run of each job, the \
                 intervals from the next wait, and the first read's size from the next file \
                 opened."
            }
        }
    }
}

/// What a save of a group is ([`Group::saves`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Saves {
    Connection(Connection),
    Values(Values),
}

/// A connection's group, whose save tests the connection first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Connection {
    Debrid,
    Tmdb,
    Jellyfin,
}

impl Connection {
    fn group(self) -> Group {
        match self {
            Connection::Debrid => Group::Debrid,
            Connection::Tmdb => Group::Tmdb,
            Connection::Jellyfin => Group::Jellyfin,
        }
    }
}

/// One of the four groups that are not connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Values {
    Quality,
    Library,
    Upgrades,
    Advanced,
}

impl Values {
    fn group(self) -> Group {
        match self {
            Values::Quality => Group::Quality,
            Values::Library => Group::Library,
            Values::Upgrades => Group::Upgrades,
            Values::Advanced => Group::Advanced,
        }
    }
}

/// The name of the tick that says the admin has read what `switch` deletes.
pub(crate) fn tick_name(switch: DeletingSwitch) -> &'static str {
    match switch {
        DeletingSwitch::UpgradeEngine => "upgrade_engine_read",
        DeletingSwitch::RemoveDuplicates => "dedup_remove_duplicates_read",
        DeletingSwitch::ResolutionDowngrade => "allow_resolution_downgrade_read",
    }
}

/// The switches whose tick a page draws: each that is off in `stored`, the record the page reads,
/// and each whose tick a refusal in `errors` names. A save is refused against the record as it is
/// under the saves lock and the page then reads it again, so a switch another save turned on in
/// between still gets the tick its message sits beside.
fn ticks_to_draw(stored: &UpgradeSettings, errors: &[FieldError]) -> Vec<DeletingSwitch> {
    DeletingSwitch::ALL
        .into_iter()
        .filter(|switch| {
            !switch.is_on(stored) || errors.iter().any(|e| e.field == tick_name(*switch))
        })
        .collect()
}

/// The tick's label.
fn tick_label(switch: DeletingSwitch) -> &'static str {
    match switch {
        DeletingSwitch::UpgradeEngine => "I have read what the upgrade engine deletes.",
        DeletingSwitch::RemoveDuplicates => "I have read what removing duplicates deletes.",
        DeletingSwitch::ResolutionDowngrade => {
            "I have read what replacing copies above the highest resolution deletes."
        }
    }
}

/// Whether a checkbox's value is a ticked box.
fn is_ticked(value: Option<&str>) -> bool {
    value.and_then(bool_word) == Some(true)
}

/// The values the fields show for the record `s`, by field name, as the form sends them: each in
/// the record's text, a box that is on as `on`, and none for a box that is off or a budget with no
/// limit. It holds no secret: a secret's field is drawn empty ([`secrets_set`] says whether one is
/// stored).
pub(crate) fn stored_values(s: &Settings) -> HashMap<&'static str, String> {
    let (q, l, u, a) = (&s.quality, &s.library, &s.upgrades, &s.advanced);
    let mut values = HashMap::from([
        (
            "scraper_min_interval_ms",
            s.debrid.scraper_min_interval_ms.to_string(),
        ),
        ("max_resolution", q.max_resolution.clone()),
        ("audio_language", q.audio_language.clone()),
        ("subtitle_language", q.subtitle_language.clone()),
        ("removal_delay_secs", l.removal_delay_secs.to_string()),
        ("fetch_budget_per_run", l.fetch_budget_per_run.to_string()),
        ("episode_file_names", l.episode_file_names.clone()),
        ("upgrade_interval_secs", u.upgrade_interval_secs.to_string()),
        ("upgrade_idle_secs", u.upgrade_idle_secs.to_string()),
        ("scan_interval_secs", a.scan_interval_secs.to_string()),
        (
            "watchlist_sync_interval_secs",
            a.watchlist_sync_interval_secs.to_string(),
        ),
        (
            "episode_check_interval_secs",
            a.episode_check_interval_secs.to_string(),
        ),
        (
            "jellyfin_sync_interval_secs",
            a.jellyfin_sync_interval_secs.to_string(),
        ),
        ("stall_timeout_secs", a.stall_timeout_secs.to_string()),
        (
            "acquire_dead_timeout_secs",
            a.acquire_dead_timeout_secs.to_string(),
        ),
        ("max_acquire_attempts", a.max_acquire_attempts.to_string()),
        ("cdn_first_read_mb", a.cdn_first_read_mb.to_string()),
    ]);
    for (name, value) in [
        ("provider", &s.debrid.provider),
        ("jellyfin_url", &s.jellyfin.url),
        ("jellyfin_rclone_mount_path", &s.jellyfin.rclone_mount_path),
    ] {
        if let Some(value) = value {
            values.insert(name, value.clone());
        }
    }
    if let Some(budget) = u.upgrade_budget_per_tick {
        values.insert("upgrade_budget_per_tick", budget.to_string());
    }
    for (name, on) in [
        ("prefer_hevc", q.prefer_hevc),
        ("prefer_hdr", q.prefer_hdr),
        ("dedup_remove_duplicates", u.dedup_remove_duplicates),
        ("allow_resolution_downgrade", u.allow_resolution_downgrade),
    ] {
        if on {
            values.insert(name, "on".to_string());
        }
    }
    values
}

/// Whether the record `s` holds the secret whose field is named `name`, so that the page can say
/// "Set" or "Not set" without showing it (rule 8). Any other name holds none.
pub(crate) fn secret_is_set(s: &Settings, name: &str) -> bool {
    let secret = match name {
        "token" => &s.debrid.token,
        "scraper_addon_url" => &s.debrid.scraper_addon_url,
        "scraper_proxy_url" => &s.debrid.scraper_proxy_url,
        "tmdb_api_key" => &s.tmdb.api_key,
        "jellyfin_api_key" => &s.jellyfin.api_key,
        _ => return false,
    };
    secret
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
}

/// [`secret_is_set`] for the record `s`, as a lookup by field name.
pub(crate) fn secrets_set(s: &Settings) -> impl Fn(&str) -> bool + '_ {
    move |name| secret_is_set(s, name)
}

/// One group's fields, with no form and no Save around them, so that a page can put them in a
/// form of its own: each field with its label and default, the value `values` gives for it, its
/// sentences, the note a language code the service warns about calls for, and the message
/// `errors` holds for it, beside it. A secret's field never shows a value, whatever `values`
/// gives, and says instead whether `set` reports one stored. A field with a message is marked
/// `aria-invalid`, and its `aria-describedby` names its sentences, its note and its message. After
/// each switch in `ticks` that this group holds comes its tick, which says the admin has read what
/// the switch deletes. Every value is escaped by `maud`.
pub(crate) fn group_fields(
    group: Group,
    values: &dyn Fn(&str) -> Option<String>,
    errors: &[FieldError],
    ticks: &[DeletingSwitch],
    set: &dyn Fn(&str) -> bool,
) -> Markup {
    let defaults = stored_values(&Settings::default());
    let error = |name: &str| {
        errors
            .iter()
            .find(|e| e.field == name)
            .map(|e| e.message.as_str())
    };
    html! {
        @for field in group.fields() {
            @let value = match field.kind {
                Kind::Secret => None,
                _ => values(field.name),
            };
            (field_markup(field, value, defaults.get(field.name), error(field.name), set(field.name)))
            @for switch in ticks.iter().filter(|switch| switch.field() == field.name) {
                (tick_markup(*switch, values(tick_name(*switch)), error(tick_name(*switch))))
            }
        }
    }
}

/// The ids a control's `aria-describedby` names: those of its sentences, its note and its
/// message, when it has them.
fn described_by(ids: &[&Option<String>]) -> Option<String> {
    let ids: Vec<&str> = ids.iter().filter_map(|id| id.as_deref()).collect();
    (!ids.is_empty()).then(|| ids.join(" "))
}

fn field_markup(
    field: &Field,
    value: Option<String>,
    default: Option<&String>,
    error: Option<&str>,
    set: bool,
) -> Markup {
    let name = field.name;
    let value = value.unwrap_or_default();
    // What the field takes, or what its choices do, then its other sentences.
    let hint: Vec<String> = match field.kind {
        Kind::Language { takes, .. } => Some(takes()),
        Kind::Choice {
            says: Some(says), ..
        } => Some(says()),
        _ => None,
    }
    .into_iter()
    .chain(field.hint.iter().map(|s| s.to_string()))
    .collect();
    let note = match field.kind {
        Kind::Language { note, .. } => note(&value),
        _ => None,
    };
    let hint_id = (!hint.is_empty()).then(|| format!("{name}-hint"));
    let note_id = note.as_ref().map(|_| format!("{name}-note"));
    let error_id = error.map(|_| format!("{name}-error"));
    let described = described_by(&[&hint_id, &note_id, &error_id]);
    let invalid = error.map(|_| "true");
    let label = html! {
        label for=(name) {
            (field.label)
            @if let Some(default) = default.filter(|d| !d.is_empty()) {
                " " span.dim { "(default " (default) ")" }
            }
            @if matches!(field.kind, Kind::Secret) {
                " " span.state { @if set { "Set" } @else { "Not set" } }
            }
        }
    };
    html! {
        div.field {
            @match field.kind {
                Kind::Switch => {
                    label.check {
                        input type="checkbox" id=(name) name=(name) value="on"
                            checked[is_ticked(Some(&value))]
                            aria-describedby=[described] aria-invalid=[invalid];
                        " " (field.label)
                    }
                }
                Kind::Choice { choices, .. } => {
                    (label)
                    select id=(name) name=(name) aria-describedby=[described]
                        aria-invalid=[invalid] {
                        // A value the choices lack (a hand-edited record, or a form not sent from
                        // this page) stays chosen, so a save sends it back rather than another.
                        @if !value.is_empty() && !choices.contains(&value.as_str()) {
                            option value=(value) selected { (value) }
                        }
                        @for choice in choices {
                            option value=(choice) selected[*choice == value] { (choice) }
                        }
                    }
                }
                Kind::Provider => {
                    (label)
                    select id=(name) name=(name) aria-describedby=[described]
                        aria-invalid=[invalid] {
                        // With none stored, nothing is chosen until the admin chooses.
                        @if value.is_empty() {
                            option value="" selected { "Choose a provider" }
                        } @else if !PROVIDER_CHOICES.iter().any(|(choice, _)| *choice == value) {
                            option value=(value) selected { (value) }
                        }
                        @for (choice, shown) in PROVIDER_CHOICES {
                            option value=(choice) selected[choice == value] { (shown) }
                        }
                    }
                }
                Kind::Secret => {
                    (label)
                    input type="password" id=(name) name=(name) autocomplete="off"
                        aria-describedby=[described] aria-invalid=[invalid];
                }
                Kind::Number | Kind::Text | Kind::Language { .. } => {
                    (label)
                    input type="text" id=(name) name=(name) value=(value)
                        inputmode=[matches!(field.kind, Kind::Number).then_some("numeric")]
                        aria-describedby=[described] aria-invalid=[invalid];
                }
            }
            @if let Some(hint_id) = &hint_id {
                p.hint id=(hint_id) { (hint.join(" ")) }
            }
            @if let (Some(note), Some(note_id)) = (&note, &note_id) {
                p.caution id=(note_id) { (note) }
            }
            @if let (Some(error), Some(error_id)) = (error, &error_id) {
                p.problem id=(error_id) { (error) }
            }
        }
    }
}

fn tick_markup(switch: DeletingSwitch, value: Option<String>, error: Option<&str>) -> Markup {
    let name = tick_name(switch);
    let error_id = error.map(|_| format!("{name}-error"));
    html! {
        div.field.tick {
            label.check {
                input type="checkbox" id=(name) name=(name) value="on"
                    checked[is_ticked(value.as_deref())]
                    aria-describedby=[error_id.as_deref()]
                    aria-invalid=[error.map(|_| "true")];
                " " (tick_label(switch))
            }
            @if let (Some(error), Some(error_id)) = (error, &error_id) {
                p.problem id=(error_id) { (error) }
            }
        }
    }
}

/// A move the admin has still to confirm: the values the move would save, the id of the account
/// or the server they reach, which the move records, and how the service came to call it a move.
/// Held in memory only ([`PendingMoves`]): never stored, never logged, and its `Debug` shows no
/// secret and no id.
pub(crate) enum PendingChange {
    /// A move to another debrid account of the provider `kind`: the provider group's new values,
    /// and the account's id.
    Account {
        kind: ProviderKind,
        debrid: DebridSettings,
        account: String,
        basis: Basis,
    },
    /// A move to another Jellyfin server: the Jellyfin group's new values, and the server's id.
    Server {
        jellyfin: JellyfinSettings,
        server: String,
        basis: Basis,
    },
}

/// `"<redacted>"` for an id that is set, `"none"` for an empty one.
fn hidden(id: &str) -> &'static str {
    if id.is_empty() {
        "none"
    } else {
        "<redacted>"
    }
}

impl std::fmt::Debug for PendingChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // The record's own `Debug` of each group redacts its secrets.
            PendingChange::Account {
                kind,
                debrid,
                account,
                basis,
            } => f
                .debug_struct("Account")
                .field("kind", kind)
                .field("debrid", debrid)
                .field("account", &hidden(account))
                .field("basis", basis)
                .finish(),
            PendingChange::Server {
                jellyfin,
                server,
                basis,
            } => f
                .debug_struct("Server")
                .field("jellyfin", jellyfin)
                .field("server", &hidden(server))
                .field("basis", basis)
                .finish(),
        }
    }
}

/// One change held for its confirmation.
struct Held {
    user_id: String,
    at: tokio::time::Instant,
    change: PendingChange,
}

/// The moves waiting for an admin's confirmation, kept in memory on the UI service, so a restart
/// forgets them. Each is keyed by a random id, which is all its confirmation page carries, is
/// bound to the admin who made it, is used once, and is gone after [`CONFIRMATION_LIFETIME`]. An
/// admin holds one at a time. The lock is never held across an `.await`.
pub(crate) struct PendingMoves {
    held: std::sync::Mutex<HashMap<String, Held>>,
}

impl PendingMoves {
    pub(crate) fn new() -> Self {
        Self {
            held: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Held>> {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Hold `change` for the admin `user_id` from `now`, and give the id its confirmation sends.
    /// It replaces any change that admin held, and every change older than the lifetime goes.
    fn hold(&self, user_id: &str, change: PendingChange, now: tokio::time::Instant) -> String {
        let id = crate::auth::new_token();
        let mut held = self.lock();
        held.retain(|_, h| {
            h.user_id != user_id && now.saturating_duration_since(h.at) < CONFIRMATION_LIFETIME
        });
        held.insert(
            id.clone(),
            Held {
                user_id: user_id.to_string(),
                at: now,
                change,
            },
        );
        id
    }

    /// The change `id` names, taken out, when it is the admin `user_id`'s and was held less than
    /// the lifetime before `now`. `None` for an id that is unknown, used, expired or another
    /// admin's; another admin's stays held for its own. Every change older than the lifetime goes
    /// first, whoever sends the id.
    fn take(&self, id: &str, user_id: &str, now: tokio::time::Instant) -> Option<PendingChange> {
        let mut held = self.lock();
        held.retain(|_, h| now.saturating_duration_since(h.at) < CONFIRMATION_LIFETIME);
        if held.get(id)?.user_id != user_id {
            return None;
        }
        let held = held.remove(id)?;
        (now.saturating_duration_since(held.at) < CONFIRMATION_LIFETIME).then_some(held.change)
    }

    /// How many changes are held.
    #[cfg(test)]
    fn held(&self) -> usize {
        self.lock().len()
    }
}

/// Answer a request for this page.
pub(crate) async fn handle<B>(ctx: Ctx, req: Request<B>) -> Response<Body>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    if ctx.user.role != Role::Admin {
        return message(
            StatusCode::FORBIDDEN,
            Some(&ctx.user),
            "Admins only",
            html! { "Only an admin can change the settings. " a href="/ui/library" { "Go to the library." } },
        );
    }
    let path = req.uri().path().to_string();
    match req.method().clone() {
        Method::GET if path == SETTINGS => {
            let notice = notice(req.uri().query());
            show(&ctx, StatusCode::OK, notice, None).await
        }
        Method::POST if path == CONFIRM => match read_form(req.into_body(), MAX_FORM_BYTES).await {
            Ok(form) => confirm(&ctx, &form).await,
            Err(e) => form_error(e, Some(&ctx.user)),
        },
        Method::POST => {
            let Some(group) = path
                .strip_prefix("/ui/settings/")
                .and_then(Group::from_slug)
            else {
                return not_found(Some(&ctx.user));
            };
            match (
                read_form(req.into_body(), MAX_FORM_BYTES).await,
                group.saves(),
            ) {
                (Ok(form), Saves::Connection(connection)) => {
                    save_connection(&ctx, connection, &form).await
                }
                (Ok(form), Saves::Values(values)) => save(&ctx, values, &form).await,
                (Err(e), _) => form_error(e, Some(&ctx.user)),
            }
        }
        _ => not_found(Some(&ctx.user)),
    }
}

/// What the page says after a save or a confirmation, from the query its redirect carried:
/// `saved=<group>`, `unchanged=<group>`, `cleared=jellyfin` or `confirmation=gone`. Anything else
/// says nothing.
fn notice(query: Option<&str>) -> Option<String> {
    let query = Form::parse(query?.as_bytes()).ok()?;
    let group = |key: &str| query.get(key).and_then(Group::from_slug);
    if let Some(group) = group("saved") {
        return Some(group.saved().to_string());
    }
    if let Some(group) = group("unchanged") {
        return Some(format!(
            "Nothing in the {} settings was changed, so nothing was saved.",
            group.named()
        ));
    }
    if group("cleared") == Some(Group::Jellyfin) {
        return Some(
            "The Jellyfin connection is cleared, and the service no longer uses Jellyfin."
                .to_string(),
        );
    }
    (query.get("confirmation") == Some("gone")).then(|| CONFIRMATION_GONE.to_string())
}

/// `POST /ui/settings/{group}` for a group that is not a connection: read the group from the form
/// and put it in the record as it is stored now. The upgrades group's change also refuses a switch
/// that deletes which it turns on, off in the stored record and on in the form, without its tick.
async fn save(ctx: &Ctx, values: Values, form: &Form) -> Response<Body> {
    let get = |name: &str| form.get(name).map(str::to_string);
    let app = &ctx.app;
    let group = values.group();
    let result = match values {
        Values::Quality => {
            change_group(app, quality_from_form(&get), |s, quality| {
                s.quality = quality;
                Ok(())
            })
            .await
        }
        Values::Library => {
            change_group(app, library_from_form(&get), |s, library| {
                s.library = library;
                Ok(())
            })
            .await
        }
        Values::Upgrades => {
            change_group(app, upgrades_from_form(&get), |s, upgrades| {
                let ticked = |switch| is_ticked(form.get(tick_name(switch)));
                let refused: Vec<FieldError> = unticked(&s.upgrades, &upgrades, &ticked)
                    .into_iter()
                    .map(|switch| FieldError {
                        field: tick_name(switch),
                        message: TICK_NEEDED.to_string(),
                    })
                    .collect();
                if !refused.is_empty() {
                    return Err(refused);
                }
                s.upgrades = upgrades;
                Ok(())
            })
            .await
        }
        Values::Advanced => {
            change_group(app, advanced_from_form(&get), |s, advanced| {
                s.advanced = advanced;
                Ok(())
            })
            .await
        }
    };
    match result {
        Ok(()) => {
            info!("User {} saved the {} settings", ctx.user.id, group.slug());
            redirect(&format!("{SETTINGS}?saved={}", group.slug()))
        }
        Err(SettingsNotChanged::Refused(errors)) => {
            let refused = Refused {
                group,
                sent: form,
                errors: &errors,
                alert: None,
            };
            show(ctx, StatusCode::BAD_REQUEST, None, Some(refused)).await
        }
        Err(SettingsNotChanged::Failed(e)) => not_saved(ctx, group, &e),
    }
}

/// The answer when a save could not read or write the record, or build a client: nothing was
/// changed. The error goes to the log at warn; it holds no secret (`Connections::build` and the
/// store quote none).
fn not_saved(ctx: &Ctx, group: Group, e: &AppError) -> Response<Body> {
    warn!("The {} settings could not be saved: {e}", group.slug());
    message(
        StatusCode::INTERNAL_SERVER_ERROR,
        Some(&ctx.user),
        "Settings not saved",
        html! {
            "The settings could not be saved, and nothing was changed. Try again. "
            a href=(SETTINGS) { "Back to the settings." }
        },
    )
}

/// Put a group a form function read (`parsed`) into the record as it is stored now, through
/// `change`, which assigns it and may refuse (`AppState::change_settings`). A form the function
/// refused saves nothing.
async fn change_group<T>(
    app: &crate::app_state::AppState,
    parsed: Result<T, Vec<FieldError>>,
    change: impl FnOnce(&mut Settings, T) -> Result<(), Vec<FieldError>>,
) -> Result<(), SettingsNotChanged<Vec<FieldError>>> {
    match parsed {
        Ok(group) => app.change_settings(|s| change(s, group)).await,
        Err(errors) => Err(SettingsNotChanged::Refused(errors)),
    }
}

// ── the connections ──────────────────────────────────────────────────────────

/// How a connection's save ended.
enum Outcome {
    /// Saved; `cleared` for Jellyfin cleared.
    Saved { cleared: bool },
    /// The form changed nothing, so nothing was tested or saved.
    Unchanged,
    /// Refused with `status`: messages beside fields, and a sentence above the form when given.
    Refused {
        status: StatusCode,
        errors: Vec<FieldError>,
        alert: Option<String>,
    },
    /// A move, which the admin confirms first.
    Move(Box<PendingChange>),
    /// The record or the users could not be read, or the record written, or a client built.
    Failed(AppError),
}

impl Outcome {
    /// Values a form function refused (400).
    fn refused(errors: Vec<FieldError>) -> Self {
        Outcome::Refused {
            status: StatusCode::BAD_REQUEST,
            errors,
            alert: None,
        }
    }

    /// The record or the library changed while the connection was tested (409).
    fn changed() -> Self {
        Outcome::Refused {
            status: StatusCode::CONFLICT,
            errors: Vec::new(),
            alert: Some(CHANGED.to_string()),
        }
    }

    /// A failed test of the connection `tested` (decision 8 of the page): a value refused is said
    /// beside its field, or above Jellyfin's form, whose address and key are refused together
    /// (400); a service that could not be reached is said above the form (503). Neither sentence
    /// quotes an error, a token, a key or an address, and each names its connection.
    fn test_failed(tested: Tested, failure: ConnectionFailure) -> Self {
        info!(
            "A {} connection test failed: {failure}",
            tested.connection().group().slug()
        );
        let alert = |status, sentence: String| Outcome::Refused {
            status,
            errors: Vec::new(),
            alert: Some(sentence),
        };
        let unreachable = StatusCode::SERVICE_UNAVAILABLE;
        match (failure, tested) {
            (ConnectionFailure::Refused, Tested::Provider(kind)) => {
                Outcome::refused(vec![FieldError {
                    field: "token",
                    message: format!(
                        "That token cannot be used with {}, so nothing was saved. Check that it \
                         was copied in full.",
                        provider_label(kind)
                    ),
                }])
            }
            (ConnectionFailure::Refused, Tested::Tmdb) => Outcome::refused(vec![FieldError {
                field: "tmdb_api_key",
                message: "That key cannot be used with TMDB, so nothing was saved. Check that it \
                          was copied in full."
                    .to_string(),
            }]),
            (ConnectionFailure::Refused, Tested::Jellyfin) => alert(
                StatusCode::BAD_REQUEST,
                "That address and key cannot be used with Jellyfin, so nothing was saved. Check \
                 that the address starts with http:// or https:// and that the key was copied in \
                 full."
                    .to_string(),
            ),
            (ConnectionFailure::Unreachable, Tested::Provider(kind)) => alert(
                unreachable,
                format!(
                    "{} could not be reached, so the token could not be tested and nothing was \
                     saved. Try again later.",
                    provider_label(kind)
                ),
            ),
            (ConnectionFailure::Unreachable, Tested::Tmdb) => alert(
                unreachable,
                "TMDB could not be reached, so the key could not be tested and nothing was \
                 saved. Try again later."
                    .to_string(),
            ),
            (ConnectionFailure::Unreachable, Tested::Jellyfin) => alert(
                unreachable,
                "Jellyfin could not be reached at that address, so the connection could not be \
                 tested and nothing was saved. Check the address, or try again later."
                    .to_string(),
            ),
        }
    }
}

/// The connection a test that failed was of: the provider's with the provider it was for, TMDB's
/// or Jellyfin's.
#[derive(Debug, Clone, Copy)]
enum Tested {
    Provider(ProviderKind),
    Tmdb,
    Jellyfin,
}

impl Tested {
    fn connection(self) -> Connection {
        match self {
            Tested::Provider(_) => Connection::Debrid,
            Tested::Tmdb => Connection::Tmdb,
            Tested::Jellyfin => Connection::Jellyfin,
        }
    }
}

/// A connection save refused under the saves lock, or a move handed back for its confirmation.
enum Refusal {
    /// Values the form refused against the record as stored now, each beside its field (400).
    Fields(Vec<FieldError>),
    /// A rule refused the change, with the sentence shown above the form (400).
    Rule(&'static str),
    /// The record changed since the connection was tested, so the test is not of what would be
    /// saved (409).
    Changed,
    /// A move to another account or server, which saves nothing until the admin confirms it.
    Move(Box<PendingChange>),
}

/// The outcome of a connection's `change_settings`; `cleared` for a save that clears Jellyfin.
fn settled(result: Result<(), SettingsNotChanged<Refusal>>, cleared: bool) -> Outcome {
    match result {
        Ok(()) => Outcome::Saved { cleared },
        Err(SettingsNotChanged::Refused(Refusal::Fields(errors))) => Outcome::refused(errors),
        Err(SettingsNotChanged::Refused(Refusal::Rule(sentence))) => Outcome::Refused {
            status: StatusCode::BAD_REQUEST,
            errors: Vec::new(),
            alert: Some(sentence.to_string()),
        },
        Err(SettingsNotChanged::Refused(Refusal::Changed)) => Outcome::changed(),
        Err(SettingsNotChanged::Refused(Refusal::Move(change))) => Outcome::Move(change),
        Err(SettingsNotChanged::Failed(e)) => Outcome::Failed(e),
    }
}

/// `POST /ui/settings/{debrid,tmdb,jellyfin}`. In order: read the form; read the record and
/// refuse what the form shows to be wrong against it; test the connection, with no lock held;
/// then, under the saves lock, apply the form to the record as it is stored then, decide whether
/// it is the same account or server or a move, and save, recording the identity in the same save.
async fn save_connection(ctx: &Ctx, connection: Connection, form: &Form) -> Response<Body> {
    let group = connection.group();
    let stored = match crate::settings::load(&ctx.app.store).await {
        Ok(Some(stored)) => stored,
        Ok(None) => {
            let e = AppError::SettingsRecord("the database holds no settings record".to_string());
            return not_saved(ctx, group, &e);
        }
        Err(e) => return not_saved(ctx, group, &e),
    };
    let outcome = match connection {
        Connection::Debrid => debrid_save(ctx, form, &stored).await,
        Connection::Tmdb => tmdb_save(ctx, form, &stored).await,
        Connection::Jellyfin => jellyfin_save(ctx, form, &stored).await,
    };
    match outcome {
        Outcome::Saved { cleared } => {
            info!("User {} saved the {} settings", ctx.user.id, group.slug());
            let said = if cleared { "cleared" } else { "saved" };
            redirect(&format!("{SETTINGS}?{said}={}", group.slug()))
        }
        Outcome::Unchanged => redirect(&format!("{SETTINGS}?unchanged={}", group.slug())),
        Outcome::Refused {
            status,
            errors,
            alert,
        } => {
            let refused = Refused {
                group,
                sent: form,
                errors: &errors,
                alert: alert.as_deref(),
            };
            show(ctx, status, None, Some(refused)).await
        }
        Outcome::Move(change) => confirmation(ctx, *change),
        Outcome::Failed(e) => not_saved(ctx, group, &e),
    }
}

/// What the test of a new provider token found: the provider and the token it tested, the id of
/// the account the token belongs to, what the library holds against that account, and whether
/// that came from the account's listing (`listed`) or only from `Store::has_owned`.
struct TestedToken {
    kind: ProviderKind,
    token: String,
    account: String,
    library: LibraryIn,
    listed: bool,
}

/// The provider form's save, up to the decision under the lock ([`decide_debrid`]). Only a change
/// of the provider or the token is tested (decision 2 of the page), so that a provider that is down
/// does not stop an admin from correcting the release search.
async fn debrid_save(ctx: &Ctx, form: &Form, stored: &Settings) -> Outcome {
    let get = |name: &str| form.get(name).map(str::to_string);
    let parsed = match debrid_from_form(&get) {
        Ok(parsed) => parsed,
        Err(errors) => return Outcome::refused(errors),
    };
    let new = match parsed.apply(&stored.debrid) {
        Ok(new) => new,
        Err(errors) => return Outcome::refused(errors),
    };
    if new == stored.debrid {
        return Outcome::Unchanged;
    }
    let mut tested = None;
    if let Some((kind, token)) = new.connection() {
        if Some((kind, token.clone())) != stored.debrid.connection() {
            match test_token(ctx, stored, kind, &token).await {
                Ok(found) => tested = Some(found),
                Err(outcome) => return outcome,
            }
        }
    }
    // A library that was empty when it was looked at may have gained a copy while the token was
    // tested, and the change would then be a move: the admin saves again to be asked.
    if tested
        .as_ref()
        .is_some_and(|t| t.library == LibraryIn::Empty)
    {
        match ctx.app.store.has_owned().await {
            Ok(false) => {}
            Ok(true) => return Outcome::changed(),
            Err(e) => return Outcome::Failed(e),
        }
    }
    settled(
        ctx.app
            .change_settings(|s| decide_debrid(s, &parsed, tested.as_ref()))
            .await,
        false,
    )
}

/// Rule 12 and decision 5 of the page for the token `token` of `kind`, with no lock held: what the
/// library holds against its account, from its listing when `settings::listing_decides` says the
/// listing is read and from `Store::has_owned` otherwise, then the account it belongs to. A test
/// that fails is the outcome to answer with.
async fn test_token(
    ctx: &Ctx,
    stored: &Settings,
    kind: ProviderKind,
    token: &str,
) -> Result<TestedToken, Outcome> {
    let connections = &ctx.app.connections;
    let listed = listing_decides(&stored.identity, &stored.debrid, kind);
    let library = if listed {
        match connections.library_in(&ctx.app.store, kind, token).await {
            Ok(library) => library,
            Err(AppError::Connection(failure)) => {
                return Err(Outcome::test_failed(Tested::Provider(kind), failure))
            }
            Err(e) => return Err(Outcome::Failed(e)),
        }
    } else {
        match ctx.app.store.has_owned().await {
            Ok(false) => LibraryIn::Empty,
            // `debrid_change` reads no more than that the library holds a copy here; of the two
            // answers this one would be a move.
            Ok(true) => LibraryIn::NotHeldByNewAccount,
            Err(e) => return Err(Outcome::Failed(e)),
        }
    };
    let account = connections
        .test_debrid(kind, token)
        .await
        .map_err(|failure| Outcome::test_failed(Tested::Provider(kind), failure))?;
    Ok(TestedToken {
        kind,
        token: token.to_string(),
        account,
        library,
        listed,
    })
}

/// Under the saves lock: apply the provider form to the record as it is stored now (`s`). A
/// provider and token other than the record's must be the ones `tested` tested, or the record
/// changed meanwhile and nothing is saved; so must a record that the listing decides for, where the
/// test did not list the account. They are then the account the record holds, saved with the
/// account's id as the identity, or a move, which saves nothing and is handed back for the admin to
/// confirm (rule 14), inferred where the listing decided it.
fn decide_debrid(
    s: &mut Settings,
    form: &DebridForm,
    tested: Option<&TestedToken>,
) -> Result<(), Refusal> {
    let new = form.apply(&s.debrid).map_err(Refusal::Fields)?;
    let pair = new.connection();
    if pair != s.debrid.connection() {
        let Some(t) = tested.filter(|t| pair == Some((t.kind, t.token.clone()))) else {
            return Err(Refusal::Changed);
        };
        let listing_decides = listing_decides(&s.identity, &s.debrid, t.kind);
        if listing_decides && !t.listed {
            return Err(Refusal::Changed);
        }
        match debrid_change(&s.identity, &s.debrid, t.kind, &t.account, t.library) {
            DebridChange::Same => s.identity.debrid_account = Some(t.account.clone()),
            DebridChange::Move => {
                return Err(Refusal::Move(Box::new(PendingChange::Account {
                    kind: t.kind,
                    debrid: new,
                    account: t.account.clone(),
                    basis: if listing_decides {
                        Basis::Inferred
                    } else {
                        Basis::Known
                    },
                })))
            }
        }
    }
    s.debrid = new;
    Ok(())
}

/// The TMDB form's save: a key typed is tested (rule 12), and a blank one, or the stored one,
/// changes nothing.
async fn tmdb_save(ctx: &Ctx, form: &Form, stored: &Settings) -> Outcome {
    let Some(key) = tmdb_from_form(&|name| form.get(name).map(str::to_string)) else {
        return Outcome::Unchanged;
    };
    if stored.tmdb.api_key.as_deref().map(str::trim) == Some(key.as_str()) {
        return Outcome::Unchanged;
    }
    if let Err(failure) = ctx.app.connections.test_tmdb(&key).await {
        return Outcome::test_failed(Tested::Tmdb, failure);
    }
    settled(
        ctx.app
            .change_settings(|s| {
                s.tmdb.api_key = Some(key.clone());
                Ok(())
            })
            .await,
        false,
    )
}

/// What the test of a Jellyfin connection found: the values it tested, and the server's id.
struct TestedServer {
    values: JellyfinSettings,
    id: String,
}

/// The Jellyfin form's save, up to the decision under the lock ([`decide_jellyfin`]). A change of
/// any of the three values is tested (rule 12). With no server id stored and a connection set, the
/// present server's id is read once through the held client, recorded, and used for the decision
/// (decision 6 of the page). Whether an admin has no local password is read just before the save
/// (rule 17), since the function the save applies cannot await.
async fn jellyfin_save(ctx: &Ctx, form: &Form, stored: &Settings) -> Outcome {
    let parsed = match jellyfin_from_form(&|name| form.get(name).map(str::to_string)) {
        Ok(parsed) => parsed,
        Err(errors) => return Outcome::refused(errors),
    };
    let new = match parsed.apply(&stored.jellyfin) {
        Ok(new) => new,
        Err(errors) => return Outcome::refused(errors),
    };
    if new == stored.jellyfin {
        return Outcome::Unchanged;
    }
    let mut tested = None;
    if let Some(c) = new.connection() {
        match crate::connections::test_jellyfin(&c.url, &c.api_key, &c.mount_path).await {
            Ok(id) => {
                tested = Some(TestedServer {
                    values: new.clone(),
                    id,
                })
            }
            Err(failure) => return Outcome::test_failed(Tested::Jellyfin, failure),
        }
    }
    let mut present = None;
    if stored.identity.jellyfin_server.is_none() && stored.jellyfin.connection().is_some() {
        if let Some((client, id)) = ctx.app.connections.present_server_id().await {
            if let Err(e) = ctx
                .app
                .record_identity(None, Some((client, id.clone())))
                .await
            {
                warn!("Which Jellyfin server the address names could not be recorded: {e}");
            }
            present = Some(id);
        }
    }
    let no_password = match an_admin_has_no_password(&ctx.app.store).await {
        Ok(no_password) => no_password,
        Err(e) => return Outcome::Failed(e),
    };
    let cleared = parsed == JellyfinForm::Clear;
    settled(
        ctx.app
            .change_settings(|s| {
                decide_jellyfin(
                    s,
                    &parsed,
                    stored,
                    tested.as_ref(),
                    present.as_deref(),
                    no_password,
                )
            })
            .await,
        cleared,
    )
}

/// Whether an admin has no local password (rule 17), read from the store
/// (`Store::try_all_users`); a read that fails is the store's error.
async fn an_admin_has_no_password(store: &crate::store::Store) -> Result<bool, AppError> {
    Ok(store
        .try_all_users()
        .await?
        .iter()
        .any(|u| u.role == Role::Admin && u.password_hash.is_none()))
}

/// Under the saves lock: apply the Jellyfin form to the record as it is stored now (`s`), which
/// `read` was when the save began. New values must be the ones `tested` tested, or the record
/// changed meanwhile and nothing is saved. With no server id in the record, `present`, the id the
/// held client read just now, stands for it while the record's Jellyfin values are still those it
/// was read through. `settings::jellyfin_change` then decides: the same server is saved with its
/// id as the identity, and a clear keeps the id, so a server set later is still told from this
/// one; a move saves nothing and is handed back for the admin to confirm (rule 16); and rule 17's
/// refusal is the sentence to show.
fn decide_jellyfin(
    s: &mut Settings,
    form: &JellyfinForm,
    read: &Settings,
    tested: Option<&TestedServer>,
    present: Option<&str>,
    an_admin_has_no_password: bool,
) -> Result<(), Refusal> {
    let new = form.apply(&s.jellyfin).map_err(Refusal::Fields)?;
    if new == s.jellyfin {
        return Ok(());
    }
    let server = match form {
        JellyfinForm::Clear => None,
        JellyfinForm::Set { .. } => match tested.filter(|t| t.values == new) {
            Some(t) => Some(t.id.as_str()),
            None => return Err(Refusal::Changed),
        },
    };
    let mut identity = s.identity.clone();
    if identity.jellyfin_server.is_none() && s.jellyfin == read.jellyfin {
        identity.jellyfin_server = present.map(str::to_string);
    }
    let change = jellyfin_change(&identity, &s.jellyfin, server, an_admin_has_no_password);
    match (change, server) {
        (Err(sentence), _) => Err(Refusal::Rule(sentence)),
        (Ok(JellyfinChange::Move), Some(server)) => {
            Err(Refusal::Move(Box::new(PendingChange::Server {
                jellyfin: new,
                server: server.to_string(),
                basis: if identity.jellyfin_server.is_none() {
                    Basis::Inferred
                } else {
                    Basis::Known
                },
            })))
        }
        // A clear has no server to move to, and `jellyfin_change` lets one through as `Same`.
        (Ok(_), _) => {
            s.identity.jellyfin_server = server.map(str::to_string).or(identity.jellyfin_server);
            s.jellyfin = new;
            Ok(())
        }
    }
}

/// The page that asks the admin to confirm `change`, a move: what it is, what it does (rules 30
/// to 35 for an account, 37 to 43 for a server), a form that sends only the id the change is
/// held under, and a way back. Nothing has been saved.
fn confirmation(ctx: &Ctx, change: PendingChange) -> Response<Body> {
    let (heading, lead, points, go, stay) = match &change {
        PendingChange::Account { kind, basis, .. } => {
            let label = provider_label(*kind);
            (
                "Move the library to another account?",
                account_move_lead(label, *basis),
                account_move_points(label).to_vec(),
                "Move the library",
                "Keep the present account",
            )
        }
        PendingChange::Server { basis, .. } => (
            "Move to another Jellyfin server?",
            server_move_lead(*basis).to_string(),
            SERVER_MOVE_POINTS.map(str::to_string).to_vec(),
            "Move to this server",
            "Keep the present server",
        ),
    };
    info!(
        "User {} is asked to confirm a move to another {}",
        ctx.user.id,
        match change {
            PendingChange::Account { .. } => "debrid account",
            PendingChange::Server { .. } => "Jellyfin server",
        }
    );
    let id = ctx
        .moves
        .hold(&ctx.user.id, change, tokio::time::Instant::now());
    page(
        StatusCode::OK,
        layout(
            heading,
            Some(&ctx.user),
            Nav::Settings,
            html! {
                div.settings {
                    h1 { (heading) }
                    p { (lead) }
                    p { "When you confirm:" }
                    ul.move-points {
                        @for point in &points {
                            li { (point) }
                        }
                    }
                    form method="post" action=(CONFIRM) {
                        input type="hidden" name="move" value=(id);
                        button type="submit" { (go) }
                    }
                    p { a href=(SETTINGS) { (stay) } }
                }
            },
        ),
    )
}

/// `POST /ui/settings/confirm`: the admin confirms the move held under the form's `move` id. One
/// that is unknown, used, expired or another admin's is refused, and the admin is sent back to the
/// Settings page with a notice; nothing changes.
async fn confirm(ctx: &Ctx, form: &Form) -> Response<Body> {
    let now = tokio::time::Instant::now();
    let Some(change) = form
        .get("move")
        .and_then(|id| ctx.moves.take(id, &ctx.user.id, now))
    else {
        return redirect(&format!("{SETTINGS}?confirmation=gone"));
    };
    match change {
        change @ PendingChange::Account { .. } => start_account_move(ctx, change).await,
        change @ PendingChange::Server { .. } => start_server_move(ctx, change).await,
    }
}

/// Start the move to another debrid account that the admin confirmed (rules 30 to 36). Moving the
/// library is not built yet: this answers that it is not available, and nothing is saved.
async fn start_account_move(ctx: &Ctx, change: PendingChange) -> Response<Body> {
    drop(change);
    info!(
        "User {} confirmed a move to another debrid account, which is not available yet; nothing \
         was saved",
        ctx.user.id
    );
    message(
        StatusCode::NOT_IMPLEMENTED,
        Some(&ctx.user),
        "Move not available",
        html! { (ACCOUNT_MOVE_UNAVAILABLE) " " a href=(SETTINGS) { "Back to the settings." } },
    )
}

/// Start the move to another Jellyfin server that the admin confirmed (rules 37 to 44). It is not
/// built yet: this answers that it is not available, and nothing is saved.
async fn start_server_move(ctx: &Ctx, change: PendingChange) -> Response<Body> {
    drop(change);
    info!(
        "User {} confirmed a move to another Jellyfin server, which is not available yet; nothing \
         was saved",
        ctx.user.id
    );
    message(
        StatusCode::NOT_IMPLEMENTED,
        Some(&ctx.user),
        "Move not available",
        html! { (SERVER_MOVE_UNAVAILABLE) " " a href=(SETTINGS) { "Back to the settings." } },
    )
}

/// A form that was refused: its group, what it sent, why, and the sentence above its fields when
/// it is not [`REFUSED`].
struct Refused<'a> {
    group: Group,
    sent: &'a Form,
    errors: &'a [FieldError],
    alert: Option<&'a str>,
}

/// What the page says above a connection's form while what the record holds for it built no
/// client: a token, a release search or a Jellyfin connection that is set but cannot be used.
fn unusable(ctx: &Ctx, group: Group, stored: &Settings) -> Vec<&'static str> {
    let connections = &ctx.app.connections;
    let mut said = Vec::new();
    match group {
        Group::Debrid => {
            let token_set = secret_is_set(stored, "token");
            if token_set && connections.provider.get().is_none() {
                said.push(TOKEN_UNUSABLE);
            }
            let search_set =
                secret_is_set(stored, "scraper_addon_url") || stored.debrid.connection().is_some();
            if search_set && connections.scraper.get().is_none() {
                said.push(SEARCH_UNUSABLE);
            }
        }
        Group::Jellyfin
            if stored.jellyfin.connection().is_some() && connections.jellyfin.get().is_none() =>
        {
            said.push(JELLYFIN_UNUSABLE);
        }
        _ => {}
    }
    said
}

/// The page: the stored record's groups, each a form, or, for `refused`, that group with the
/// values its form sent, its secrets left out, and the messages beside them. `notice` says what
/// the last save did. A switch that deletes is drawn with its tick as [`ticks_to_draw`] says.
async fn show(
    ctx: &Ctx,
    status: StatusCode,
    notice: Option<String>,
    refused: Option<Refused<'_>>,
) -> Response<Body> {
    let stored = match crate::settings::load(&ctx.app.store).await {
        Ok(Some(stored)) => stored,
        Ok(None) => {
            warn!("The Settings page found no settings record in the database");
            return unreadable(ctx);
        }
        Err(e) => {
            warn!("The Settings page could not read the settings: {e}");
            return unreadable(ctx);
        }
    };
    let shown = stored_values(&stored);
    let from_record = |name: &str| shown.get(name).cloned();
    let set = secrets_set(&stored);
    let errors = refused.as_ref().map_or(&[][..], |r| r.errors);
    let ticks = ticks_to_draw(&stored.upgrades, errors);
    page(
        status,
        layout(
            "Settings",
            Some(&ctx.user),
            Nav::Settings,
            html! {
                div.settings {
                    h1 { "Settings" }
                    @if let Some(notice) = &notice {
                        p.notice role="status" { (notice) }
                    }
                    @for group in Group::ALL {
                        @let heading = format!("{}-heading", group.slug());
                        @let this = refused.as_ref().filter(|r| r.group == group);
                        section aria-labelledby=(heading) {
                            h2 id=(heading) { (group.heading()) }
                            @for caution in unusable(ctx, group, &stored) {
                                p.caution { (caution) }
                            }
                            @if let Some(r) = this {
                                p.problem role="alert" { (r.alert.unwrap_or(REFUSED)) }
                            }
                            form method="post" action=(format!("{SETTINGS}/{}", group.slug())) {
                                @match this {
                                    Some(r) => {
                                        (group_fields(
                                            group,
                                            &|name| r.sent.get(name).map(str::to_string),
                                            r.errors,
                                            &ticks,
                                            &set,
                                        ))
                                    }
                                    None => (group_fields(group, &from_record, &[], &ticks, &set)),
                                }
                                button type="submit" { (group.button()) }
                            }
                        }
                    }
                }
            },
        ),
    )
}

/// The answer when the settings record cannot be read. Nothing has been written.
fn unreadable(ctx: &Ctx) -> Response<Body> {
    message(
        StatusCode::SERVICE_UNAVAILABLE,
        Some(&ctx.user),
        "Settings unavailable",
        html! { "The settings could not be read. Try again. " a href="/ui/library" { "Go to the library." } },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::AppState;
    use crate::config::MaxResolution;
    use crate::settings::SETTINGS_KEY;
    use crate::store::Store;
    use crate::ui::test_support::*;
    use crate::ui::UiService;
    use crate::users::{Role, UserRecord};
    use crate::vfs::EpisodeNames;
    use hyper::StatusCode;
    use std::sync::Arc;

    /// The record the fixture stores: the test app's own connections (TorBox's token `tb` and the
    /// TMDB key `k`), so a save builds no new client, and every other value at its default.
    fn record() -> Settings {
        let mut s = Settings::default();
        s.debrid.provider = Some("torbox".into());
        s.debrid.token = Some("tb".into());
        s.tmdb.api_key = Some("k".into());
        s
    }

    /// [`record`] with every value other than its default: a release search address, a proxy, an
    /// interval and a Jellyfin connection beside the test app's token and TMDB key, and every
    /// value of the four other groups.
    fn everything_changed() -> Settings {
        let mut stored = record();
        stored.debrid.scraper_addon_url = Some("https://addon.example/manifest.json".into());
        stored.debrid.scraper_proxy_url = Some("http://proxy.lan:3128".into());
        stored.debrid.scraper_min_interval_ms = 2_500;
        stored.jellyfin.url = Some("http://jellyfin.lan:8096".into());
        stored.jellyfin.api_key = Some("jf-key".into());
        stored.jellyfin.rclone_mount_path = Some("/media".into());
        stored.quality.max_resolution = "720p".into();
        stored.quality.audio_language = "fra".into();
        stored.quality.subtitle_language = "en".into();
        stored.quality.prefer_hevc = false;
        stored.quality.prefer_hdr = true;
        stored.library.removal_delay_secs = 4567;
        stored.library.fetch_budget_per_run = 11;
        stored.library.episode_file_names = "original".into();
        stored.upgrades.upgrade_interval_secs = 0;
        stored.upgrades.upgrade_budget_per_tick = Some(77);
        stored.upgrades.upgrade_idle_secs = 45;
        stored.upgrades.dedup_remove_duplicates = false;
        stored.upgrades.allow_resolution_downgrade = true;
        stored.advanced.scan_interval_secs = 123;
        stored.advanced.watchlist_sync_interval_secs = 601;
        stored.advanced.episode_check_interval_secs = 3601;
        stored.advanced.jellyfin_sync_interval_secs = 61;
        stored.advanced.stall_timeout_secs = 1801;
        stored.advanced.acquire_dead_timeout_secs = 601;
        stored.advanced.max_acquire_attempts = 4;
        stored.advanced.cdn_first_read_mb = 12;
        let d = Settings::default();
        assert!(
            stored.debrid != d.debrid
                && stored.tmdb != d.tmdb
                && stored.jellyfin != d.jellyfin
                && stored.quality != d.quality
                && stored.library != d.library
                && stored.upgrades != d.upgrades
                && stored.advanced != d.advanced
        );
        stored
    }

    /// What the form posting to `action` sends as the page drew it, as a browser sends it: each
    /// text field with its value, each choice with its chosen option, and each ticked box with its
    /// value. Read from the page alone, so the names are the page's.
    fn sent_by(body: &str, action: &str) -> String {
        let start = body
            .find(&format!(r#"<form method="post" action="{action}""#))
            .unwrap_or_else(|| panic!("no form for {action}"));
        let form = &body[start..start + body[start..].find("</form>").unwrap()];
        let attr = |tag: &str, name: &str| {
            let marker = format!(r#" {name}=""#);
            let at = tag.find(&marker)? + marker.len();
            Some(tag[at..at + tag[at..].find('"')?].to_string())
        };
        let mut sent = form_urlencoded::Serializer::new(String::new());
        for (at, _) in form.match_indices("<input ") {
            let tag = &form[at..at + form[at..].find('>').unwrap()];
            let name = attr(tag, "name").unwrap();
            let value = attr(tag, "value").unwrap_or_default();
            let ticked = tag.contains(" checked");
            if attr(tag, "type").as_deref() != Some("checkbox") || ticked {
                sent.append_pair(&name, &value);
            }
        }
        for (at, _) in form.match_indices("<select ") {
            let tag_end = at + form[at..].find('>').unwrap();
            let name = attr(&form[at..tag_end], "name").unwrap();
            let close = at + form[at..].find("</select>").unwrap();
            let chosen = form[tag_end..close]
                .match_indices("<option ")
                .map(|(o, _)| {
                    &form[tag_end + o..tag_end + o + form[tag_end + o..].find('>').unwrap()]
                })
                .find(|option| option.contains(" selected"))
                .and_then(|option| attr(option, "value"))
                .unwrap_or_else(|| panic!("{name}: nothing chosen"));
            sent.append_pair(&name, &chosen);
        }
        sent.finish()
    }

    /// A UI after setup over `stored`, with one user, Alex: an admin signed in with `token`.
    struct Fixture {
        ui: UiService,
        store: Store,
        app: AppState,
        alex: UserRecord,
        token: String,
    }

    async fn fixture_with(stored: &Settings) -> Fixture {
        let f = before_setup(None).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        crate::settings::save(&f.store, stored).await.unwrap();
        let alex = person(&f.store, "Alex", Role::Admin).await;
        let token = session(&f.store, &alex).await;
        Fixture {
            ui: f.ui,
            store: f.store,
            app: f.app,
            alex,
            token,
        }
    }

    async fn fixture() -> Fixture {
        fixture_with(&record()).await
    }

    impl Fixture {
        async fn get(&self, path: &str) -> (StatusCode, String) {
            let resp = self.ui.handle(signed(get(path), &self.token)).await;
            (resp.status(), body_text(resp).await)
        }

        async fn post(&self, path: &str, form: &str) -> hyper::Response<Body> {
            self.ui.handle(signed(post(path, form), &self.token)).await
        }

        async fn stored(&self) -> Settings {
            crate::settings::load(&self.store).await.unwrap().unwrap()
        }
    }

    /// The tag of the form control named `name`, from its `<` to its `>`.
    fn control<'a>(body: &'a str, name: &str) -> &'a str {
        let at = body
            .find(&format!(r#"name="{name}""#))
            .unwrap_or_else(|| panic!("no control {name}: {body}"));
        let start = body[..at].rfind('<').unwrap();
        let end = at + body[at..].find('>').unwrap();
        &body[start..=end]
    }

    /// The options of the choice named `name`.
    fn options<'a>(body: &'a str, name: &str) -> &'a str {
        let tag = control(body, name);
        let start = body.find(tag).unwrap();
        let end = start + body[start..].find("</select>").unwrap();
        &body[start..end]
    }

    /// The block of the field named `name`: its label, control, sentence and message.
    fn block<'a>(body: &'a str, name: &str) -> &'a str {
        let tag = control(body, name);
        let at = body.find(tag).unwrap();
        let start = body[..at].rfind(r#"<div class="field"#).unwrap();
        let end = at + body[at..].find("</div>").unwrap();
        &body[start..end]
    }

    /// A whole upgrades form: the interval, the budget and idle time at their defaults, the two
    /// boxes, and the ticks named.
    fn upgrades_form(interval: &str, dedup: bool, downgrade: bool, ticks: &[&str]) -> String {
        let mut form = format!(
            "upgrade_interval_secs={interval}&upgrade_budget_per_tick=&upgrade_idle_secs=300"
        );
        if dedup {
            form.push_str("&dedup_remove_duplicates=on");
        }
        if downgrade {
            form.push_str("&allow_resolution_downgrade=on");
        }
        for tick in ticks {
            form.push_str(&format!("&{tick}=on"));
        }
        form
    }

    #[tokio::test]
    async fn a_signed_out_request_goes_to_sign_in_and_a_user_who_is_not_an_admin_is_refused() {
        let f = fixture().await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let jo_token = session(&f.store, &jo).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let config = f.app.config.get();
        let posts = [
            ("/ui/settings/quality", "max_resolution=720p"),
            ("/ui/settings/library", "removal_delay_secs=0"),
            ("/ui/settings/upgrades", "upgrade_interval_secs=0"),
            ("/ui/settings/advanced", "scan_interval_secs=10"),
            ("/ui/settings/debrid", "provider=torbox&token=tok-jo"),
            ("/ui/settings/tmdb", "tmdb_api_key=key-jo"),
            ("/ui/settings/jellyfin", "jellyfin_clear=on"),
            ("/ui/settings/confirm", "move=0123"),
        ];
        let resp = f.ui.handle(signed(get("/ui/settings"), &jo_token)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(body_text(resp).await.contains("Admins only"));
        for (path, form) in posts {
            let resp = f.ui.handle(signed(post(path, form), &jo_token)).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
        }
        // Without a session, a GET goes to sign-in and a POST answers 401, as on every page.
        let resp = f.ui.handle(get("/ui/settings")).await;
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Fsettings");
        for (path, form) in posts {
            let resp = f.ui.handle(post(path, form)).await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(Arc::ptr_eq(&f.app.config.get(), &config));
        // The role is read from the user record for each request, so an admin who is demoted
        // loses the page at once.
        let kim = person(&f.store, "Kim", Role::Admin).await;
        let kim_token = session(&f.store, &kim).await;
        let resp = f.ui.handle(signed(get("/ui/settings"), &kim_token)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        crate::users::set_role(&f.store, &kim.id, Role::User)
            .await
            .unwrap();
        let resp = f.ui.handle(signed(get("/ui/settings"), &kim_token)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_ne!(kim.id, f.alex.id);
    }

    #[tokio::test]
    async fn the_page_shows_each_groups_stored_values() {
        let f = fixture_with(&everything_changed()).await;
        let (status, body) = f.get("/ui/settings").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h1>Settings</h1>"), "{body}");
        for heading in ["Quality", "Library", "Upgrades and clean-up", "Advanced"] {
            assert!(body.contains(&format!(">{heading}</h2>")), "{heading}");
        }
        for (path, save) in [
            ("/ui/settings/quality", "Save quality"),
            ("/ui/settings/library", "Save library"),
            ("/ui/settings/upgrades", "Save upgrades and clean-up"),
            ("/ui/settings/advanced", "Save advanced"),
        ] {
            assert!(
                body.contains(&format!(r#"<form method="post" action="{path}""#)),
                "{path}"
            );
            assert!(body.contains(&format!(">{save}</button>")), "{save}");
        }
        assert!(options(&body, "max_resolution").contains(r#"<option value="720p" selected>"#));
        assert!(!options(&body, "max_resolution").contains(r#"value="1080p" selected"#));
        assert!(
            options(&body, "episode_file_names").contains(r#"<option value="original" selected>"#)
        );
        for (name, value) in [
            ("audio_language", "fra"),
            ("subtitle_language", "en"),
            ("removal_delay_secs", "4567"),
            ("fetch_budget_per_run", "11"),
            ("upgrade_interval_secs", "0"),
            ("upgrade_budget_per_tick", "77"),
            ("upgrade_idle_secs", "45"),
            ("scan_interval_secs", "123"),
            ("watchlist_sync_interval_secs", "601"),
            ("episode_check_interval_secs", "3601"),
            ("jellyfin_sync_interval_secs", "61"),
            ("stall_timeout_secs", "1801"),
            ("acquire_dead_timeout_secs", "601"),
            ("max_acquire_attempts", "4"),
            ("cdn_first_read_mb", "12"),
        ] {
            let tag = control(&body, name);
            assert!(
                tag.contains(&format!(r#"value="{value}""#)),
                "{name}: {tag}"
            );
            assert!(!tag.contains("aria-invalid"), "{name}: {tag}");
        }
        for (name, on) in [
            ("prefer_hevc", false),
            ("prefer_hdr", true),
            ("dedup_remove_duplicates", false),
            ("allow_resolution_downgrade", true),
        ] {
            let tag = control(&body, name);
            assert!(tag.contains(r#"type="checkbox""#), "{name}: {tag}");
            assert_eq!(tag.contains("checked"), on, "{name}: {tag}");
        }
        // Each field says its default beside its label.
        assert!(block(&body, "removal_delay_secs").contains("default 604800"));
        assert!(block(&body, "scan_interval_secs").contains("default 60"));
        assert!(block(&body, "max_resolution").contains("default 1080p"));
        // A budget with no limit shows an empty field.
        let f = fixture().await;
        let (_, body) = f.get("/ui/settings").await;
        assert!(control(&body, "upgrade_budget_per_tick").contains(r#"value="""#));
    }

    #[tokio::test]
    async fn a_valid_save_changes_the_record_and_the_running_configuration_and_says_so() {
        let f = fixture().await;
        let changed = f.app.config.changed();
        let before = f.stored().await;
        let provider = f.app.connections.provider.get().expect("a provider client");

        let resp = f
            .post(
                "/ui/settings/quality",
                "max_resolution=2160p&audio_language=ENG&subtitle_language=en&prefer_hdr=on",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/settings?saved=quality");
        let stored = f.stored().await;
        assert_eq!(
            stored.quality,
            crate::settings::QualitySettings {
                max_resolution: "2160p".into(),
                audio_language: "eng".into(),
                subtitle_language: "en".into(),
                prefer_hevc: false,
                prefer_hdr: true,
            }
        );
        assert_eq!(
            Settings {
                quality: before.quality.clone(),
                ..stored.clone()
            },
            before,
            "only the quality group changed"
        );
        let config = f.app.config.get();
        assert_eq!(
            config.acquisition.prefs.max_resolution,
            MaxResolution::P2160
        );
        assert!(config.acquisition.prefs.prefer_hdr && !config.acquisition.prefs.prefer_hevc);
        assert!(changed.has_changed().unwrap(), "the jobs are woken");
        let (status, body) = f.get(location(&resp)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(
                r#"<p class="notice" role="status">The quality settings are saved. They apply from the next run of each job.</p>"#
            ),
            "{body}"
        );

        let resp = f
            .post(
                "/ui/settings/library",
                "removal_delay_secs=3600&fetch_budget_per_run=10&episode_file_names=original",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=library");
        let stored = f.stored().await;
        assert_eq!(stored.library.removal_delay_secs, 3600);
        assert_eq!(stored.library.fetch_budget_per_run, 10);
        assert_eq!(stored.library.episode_file_names, "original");
        assert_eq!(
            stored.quality.max_resolution, "2160p",
            "the quality save is kept"
        );
        let config = f.app.config.get();
        assert_eq!(config.watchlist.removal_delay_secs, 3600);
        assert_eq!(config.episode_file_names, EpisodeNames::Original);
        let (_, body) = f.get("/ui/settings?saved=library").await;
        assert!(body.contains(
            "The library settings are saved. They apply from the next run of each job, and new \
             episode file names once nothing in the library has been read for the idle time."
        ));

        let resp = f
            .post(
                "/ui/settings/upgrades",
                "upgrade_interval_secs=3600&upgrade_budget_per_tick=40&upgrade_idle_secs=600\
                 &dedup_remove_duplicates=on",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=upgrades");
        let stored = f.stored().await;
        assert_eq!(stored.upgrades.upgrade_interval_secs, 3600);
        assert_eq!(stored.upgrades.upgrade_budget_per_tick, Some(40));
        assert_eq!(stored.upgrades.upgrade_idle_secs, 600);
        assert!(stored.upgrades.dedup_remove_duplicates);
        assert!(!stored.upgrades.allow_resolution_downgrade);
        let config = f.app.config.get();
        assert_eq!(config.upgrade.interval_secs, 3600);
        assert_eq!(config.upgrade.budget_per_tick, Some(40));
        let (_, body) = f.get("/ui/settings?saved=upgrades").await;
        assert!(body.contains(
            "The upgrade and clean-up settings are saved. They apply from the next run of each \
             job, and the interval from the next wait."
        ));

        let resp = f
            .post(
                "/ui/settings/advanced",
                "scan_interval_secs=120&watchlist_sync_interval_secs=600\
                 &episode_check_interval_secs=7200&jellyfin_sync_interval_secs=120\
                 &stall_timeout_secs=900&acquire_dead_timeout_secs=300&max_acquire_attempts=3\
                 &cdn_first_read_mb=12",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=advanced");
        let stored = f.stored().await;
        assert_eq!(
            stored.advanced,
            crate::settings::AdvancedSettings {
                scan_interval_secs: 120,
                watchlist_sync_interval_secs: 600,
                episode_check_interval_secs: 7200,
                jellyfin_sync_interval_secs: 120,
                stall_timeout_secs: 900,
                acquire_dead_timeout_secs: 300,
                max_acquire_attempts: 3,
                cdn_first_read_mb: 12,
            }
        );
        let config = f.app.config.get();
        assert_eq!(config.scan_interval_secs, 120);
        assert_eq!(config.cdn_first_read_bytes, 12 * 1024 * 1024);
        let (_, body) = f.get("/ui/settings?saved=advanced").await;
        assert!(body.contains(
            "The advanced settings are saved. They apply from the next run of each job, the \
             intervals from the next wait, and the first read's size from the next file opened."
        ));
        // The connections the record held are untouched, and so is the provider client.
        assert_eq!(stored.debrid, record().debrid);
        assert_eq!(stored.tmdb, record().tmdb);
        let after = f.app.connections.provider.get().expect("a provider client");
        assert!(Arc::ptr_eq(&after, &provider), "the same provider client");

        // The page shows next time what was stored.
        let (_, body) = f.get("/ui/settings").await;
        assert!(control(&body, "audio_language").contains(r#"value="eng""#));
        assert!(control(&body, "scan_interval_secs").contains(r#"value="120""#));
        // A query that names no group says nothing.
        let (_, body) = f.get("/ui/settings?saved=provider").await;
        assert!(!body.contains(r#"class="notice""#), "{body}");
    }

    #[tokio::test]
    async fn a_refused_value_answers_400_beside_its_field_keeps_the_typed_values_and_changes_nothing(
    ) {
        let f = fixture().await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let config = f.app.config.get();
        let changed = f.app.config.changed();

        let resp = f
            .post(
                "/ui/settings/advanced",
                "scan_interval_secs=9&watchlist_sync_interval_secs=1234\
                 &episode_check_interval_secs=7200&jellyfin_sync_interval_secs=120\
                 &stall_timeout_secs=900&acquire_dead_timeout_secs=300&max_acquire_attempts=3\
                 &cdn_first_read_mb=17",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        for (name, message) in [
            (
                "scan_interval_secs",
                "Type a whole number of seconds, 10 or more.",
            ),
            (
                "cdn_first_read_mb",
                "Type a whole number of MB, from 2 to 16.",
            ),
        ] {
            let field = block(&body, name);
            assert!(
                field.contains(&format!(
                    r#"<p class="problem" id="{name}-error">{message}</p>"#
                )),
                "{field}"
            );
            let tag = control(&body, name);
            assert!(tag.contains(r#"aria-invalid="true""#), "{tag}");
            assert!(tag.contains(&format!("{name}-error")), "{tag}");
        }
        assert!(control(&body, "scan_interval_secs").contains(r#"value="9""#));
        assert!(control(&body, "cdn_first_read_mb").contains(r#"value="17""#));
        let kept = control(&body, "watchlist_sync_interval_secs");
        assert!(kept.contains(r#"value="1234""#), "{kept}");
        assert!(!kept.contains("aria-invalid"), "{kept}");
        assert!(body.contains(r#"role="alert""#), "{body}");
        // The other groups show what is stored.
        assert!(control(&body, "removal_delay_secs").contains(r#"value="604800""#));
        assert!(options(&body, "max_resolution").contains(r#"<option value="1080p" selected>"#));
        // Nothing changed.
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(Arc::ptr_eq(&f.app.config.get(), &config));
        assert!(!changed.has_changed().unwrap());

        // A refused quality form keeps its boxes as they were sent, and its other values.
        let resp = f
            .post(
                "/ui/settings/quality",
                "max_resolution=720p&audio_language=english&subtitle_language=en&prefer_hdr=on",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(block(&body, "audio_language").contains(
            "Type original for the title's languages, or a language code such as en or eng."
        ));
        assert!(control(&body, "prefer_hdr").contains("checked"));
        assert!(!control(&body, "prefer_hevc").contains("checked"));
        assert!(options(&body, "max_resolution").contains(r#"<option value="720p" selected>"#));
        assert!(control(&body, "subtitle_language").contains(r#"value="en""#));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// Rule 9: a save that turns a switch that deletes on is refused without its tick, with the
    /// message beside the tick and nothing saved, and saved with it. The tick is drawn only
    /// while the switch is off in the stored record.
    #[tokio::test]
    async fn turning_on_a_switch_that_deletes_needs_its_tick() {
        let mut off = record();
        off.upgrades.upgrade_interval_secs = 0;
        off.upgrades.dedup_remove_duplicates = false;
        off.upgrades.allow_resolution_downgrade = false;
        for (switch, form, ticked) in [
            (
                DeletingSwitch::UpgradeEngine,
                upgrades_form("86400", false, false, &[]),
                upgrades_form("86400", false, false, &["upgrade_engine_read"]),
            ),
            (
                DeletingSwitch::RemoveDuplicates,
                upgrades_form("0", true, false, &[]),
                upgrades_form("0", true, false, &["dedup_remove_duplicates_read"]),
            ),
            (
                DeletingSwitch::ResolutionDowngrade,
                upgrades_form("0", false, true, &[]),
                upgrades_form("0", false, true, &["allow_resolution_downgrade_read"]),
            ),
        ] {
            let f = fixture_with(&off).await;
            let tick = tick_name(switch);
            let (_, body) = f.get("/ui/settings").await;
            assert!(
                control(&body, tick).contains(r#"type="checkbox""#),
                "{tick}"
            );
            let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
            let config = f.app.config.get();

            let resp = f.post("/ui/settings/upgrades", &form).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{switch:?}");
            let body = body_text(resp).await;
            assert!(
                block(&body, tick).contains(&format!(
                    r#"<p class="problem" id="{tick}-error">{TICK_NEEDED}</p>"#
                )),
                "{switch:?}: {body}"
            );
            assert!(control(&body, tick).contains(r#"aria-invalid="true""#));
            assert!(
                control(&body, switch.field()).contains(match switch {
                    DeletingSwitch::UpgradeEngine => r#"value="86400""#,
                    _ => "checked",
                }),
                "{switch:?}: the typed value is kept"
            );
            assert_eq!(
                f.store.raw_ui_setting_row(SETTINGS_KEY),
                before,
                "{switch:?}"
            );
            assert!(Arc::ptr_eq(&f.app.config.get(), &config), "{switch:?}");

            let resp = f.post("/ui/settings/upgrades", &ticked).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{switch:?}");
            assert!(switch.is_on(&f.stored().await.upgrades), "{switch:?}");
            let config = f.app.config.get();
            let running = match switch {
                DeletingSwitch::UpgradeEngine => config.upgrade.enabled(),
                DeletingSwitch::RemoveDuplicates => config.dedup_remove_duplicates,
                DeletingSwitch::ResolutionDowngrade => config.allow_resolution_downgrade,
            };
            assert!(running, "{switch:?} is on in the running configuration");
            let (_, body) = f.get("/ui/settings").await;
            assert!(!body.contains(tick), "{switch:?}: no tick once it is on");
        }
    }

    /// Rule 9: a save that leaves a switch that deletes on, or turns it off, needs no tick.
    #[tokio::test]
    async fn leaving_a_switch_that_deletes_on_or_turning_it_off_needs_no_tick() {
        let mut on = record();
        on.upgrades.upgrade_interval_secs = 86_400;
        on.upgrades.dedup_remove_duplicates = true;
        on.upgrades.allow_resolution_downgrade = true;
        let f = fixture_with(&on).await;
        let resp = f
            .post(
                "/ui/settings/upgrades",
                &upgrades_form("3600", true, true, &[]),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(f.stored().await.upgrades.upgrade_interval_secs, 3600);
        let resp = f
            .post(
                "/ui/settings/upgrades",
                &upgrades_form("off", false, false, &[]),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let stored = f.stored().await.upgrades;
        for switch in DeletingSwitch::ALL {
            assert!(!switch.is_on(&stored), "{switch:?}");
        }
        assert!(!f.app.config.get().upgrade.enabled());
    }

    /// The sentences of rules 9, 10 and 11 are on the page, each beside its field.
    #[tokio::test]
    async fn the_page_says_what_the_switches_delete_and_what_a_change_brings_forward() {
        let f = fixture().await;
        let (_, body) = f.get("/ui/settings").await;
        for (field, sentence) in [
            ("max_resolution", RESOLUTION_SENTENCE),
            ("audio_language", AUDIO_SENTENCE),
            ("subtitle_language", SUBTITLE_SENTENCE),
            ("removal_delay_secs", REMOVAL_DELAY_SENTENCE),
            ("episode_file_names", EPISODE_NAMES_SENTENCE),
            ("upgrade_interval_secs", UPGRADE_ENGINE_SENTENCE),
            ("dedup_remove_duplicates", DEDUP_SENTENCE),
            ("allow_resolution_downgrade", DOWNGRADE_SENTENCE),
        ] {
            let field_block = block(&body, field);
            assert!(field_block.contains(sentence), "{field}: {field_block}");
            assert!(
                control(&body, field).contains(&format!("{field}-hint")),
                "{field}: the sentence describes the field"
            );
        }
        // A change of audio language can delete a copy already in the library, through the
        // removal of duplicates and the upgrade engine; one of subtitle language through the
        // upgrade engine. Each says so, besides what it does to a copy being checked.
        assert!(
            AUDIO_SENTENCE.contains("Removing duplicates")
                && AUDIO_SENTENCE.contains("upgrade engine")
                && AUDIO_SENTENCE.contains("already in the library"),
            "{AUDIO_SENTENCE}"
        );
        assert!(
            SUBTITLE_SENTENCE.contains("upgrade engine")
                && SUBTITLE_SENTENCE.contains("still being checked"),
            "{SUBTITLE_SENTENCE}"
        );
        // With removing duplicates off, a second copy of the same release still goes.
        assert!(DEDUP_SENTENCE.contains("same release"), "{DEDUP_SENTENCE}");
        // The two fetch timeouts say what happens when they pass, and when no release is fetched
        // in its place.
        for field in ["stall_timeout_secs", "acquire_dead_timeout_secs"] {
            assert!(
                block(&body, field).contains(
                    "the copy is deleted, and another release is fetched in its place unless the \
                     title is leaving the library or first-start setup is not finished"
                ),
                "{field}"
            );
        }
        assert_page_wording(&body);
    }

    /// The page wording: "the library", never "torrent", "debrid" or "cached". The page may name
    /// the provider, so Real-Debrid's name, its value in the record, and the provider form's route
    /// and the heading id made from it, are the only places "debrid" appears.
    fn assert_page_wording(body: &str) {
        let lower = body
            .replace("Real-Debrid", "")
            .replace(r#"value="realdebrid""#, "")
            .replace(r#"action="/ui/settings/debrid""#, "")
            .replace(r#""debrid-heading""#, "")
            .to_ascii_lowercase();
        for word in ["torrent", "debrid", "cached"] {
            assert!(!lower.contains(word), "{word}: {body}");
        }
    }

    /// Every value the page shows is escaped: a typed one drawn again after a refusal, and a
    /// stored one, as a hand-edited record could hold.
    #[tokio::test]
    async fn every_value_the_page_shows_is_escaped() {
        let mut stored = record();
        stored.quality.subtitle_language = r#""><b>stored</b>"#.into();
        let f = fixture_with(&stored).await;
        let (_, body) = f.get("/ui/settings").await;
        assert!(!body.contains("<b>stored"), "{body}");
        assert!(
            body.contains("&quot;&gt;&lt;b&gt;stored&lt;/b&gt;"),
            "{body}"
        );

        let resp = f
            .post(
                "/ui/settings/quality",
                "audio_language=%3Cscript%3Ex%3C%2Fscript%3E&max_resolution=1080p",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(!body.contains("<script>x"), "{body}");
        assert!(
            control(&body, "audio_language").contains("&lt;script&gt;x&lt;/script&gt;"),
            "{body}"
        );
    }

    /// The navigation lists Settings after Finished titles for an admin, and not for a user.
    #[tokio::test]
    async fn the_navigation_shows_settings_to_an_admin_after_finished_titles() {
        let f = fixture().await;
        let (_, body) = f.get("/ui/settings").await;
        let finished = body.find(r#"href="/ui/finished""#).unwrap();
        let settings = body
            .find(r#"<a class="current" href="/ui/settings" aria-current="page">Settings</a>"#)
            .unwrap_or_else(|| panic!("{body}"));
        assert!(finished < settings);
        let (_, body) = f.get("/ui/library").await;
        assert!(
            body.contains(r#"<a href="/ui/settings">Settings</a>"#),
            "{body}"
        );
        let jo = person(&f.store, "Jo", Role::User).await;
        let jo_token = session(&f.store, &jo).await;
        let resp = f.ui.handle(signed(get("/ui/library"), &jo_token)).await;
        assert!(!body_text(resp).await.contains("/ui/settings"));
    }

    /// Each form sent back as the page drew it, over a record whose every value differs from its
    /// default, changes nothing: the page's field names, the record's and the form functions' are
    /// the same, so no save resets a field to its default or turns a box off. A connection's form
    /// says nothing was changed and tests nothing, since its secrets are drawn empty and an empty
    /// secret keeps the stored one.
    #[tokio::test]
    async fn sending_each_form_back_as_the_page_drew_it_changes_nothing() {
        let f = fixture_with(&everything_changed()).await;
        let fakes = Fakes::start(&f).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let (_, body) = f.get("/ui/settings").await;
        for group in Group::ALL {
            let action = format!("{SETTINGS}/{}", group.slug());
            let sent = sent_by(&body, &action);
            let resp = f.post(&action, &sent).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{action}: {sent}");
            if matches!(group.saves(), Saves::Connection(_)) {
                assert_eq!(
                    location(&resp),
                    format!("{SETTINGS}?unchanged={}", group.slug()),
                    "{sent}"
                );
            }
            assert_eq!(
                f.store.raw_ui_setting_row(SETTINGS_KEY),
                before,
                "{action} sent {sent}"
            );
        }
        assert!(fakes.provider.heads().is_empty());
        assert!(fakes.tmdb.requests().is_empty());
    }

    /// A language code the start-up warning would be about gets the warning's advice beside its
    /// field as a note, whether it is stored or typed; it is no refusal, and a code taken
    /// silently gets none.
    #[tokio::test]
    async fn a_language_code_the_service_warns_about_gets_a_note_beside_its_field() {
        let mut stored = record();
        stored.quality.audio_language = "haw".into();
        stored.quality.subtitle_language = "no".into();
        let f = fixture_with(&stored).await;
        let (status, body) = f.get("/ui/settings").await;
        assert_eq!(status, StatusCode::OK);
        for (field, value) in [("audio_language", "haw"), ("subtitle_language", "no")] {
            let note = match field {
                "audio_language" => crate::settings::audio_language_note(value),
                _ => crate::settings::subtitle_language_note(value),
            }
            .unwrap();
            assert!(
                block(&body, field).contains(&format!(
                    r#"<p class="caution" id="{field}-note">{note}</p>"#
                )),
                "{field}: {body}"
            );
            assert!(control(&body, field).contains(&format!("{field}-note")));
            assert!(!control(&body, field).contains("aria-invalid"));
        }
        // Typed into a form refused for another field.
        let resp = f
            .post(
                "/ui/settings/quality",
                "max_resolution=8k&audio_language=NA&subtitle_language=en",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            block(&body, "audio_language").contains("na is Nauruan"),
            "{body}"
        );
        assert!(
            !block(&body, "subtitle_language").contains("caution"),
            "{body}"
        );
        // Saved, it is kept as the variable kept it.
        let resp = f
            .post(
                "/ui/settings/quality",
                "max_resolution=1080p&audio_language=NA&subtitle_language=en",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(f.stored().await.quality.audio_language, "na");
    }

    /// A refused page draws a tick for each switch off in the record it read, and for each switch
    /// a refusal names, so a tick's message always has its tick, even after another save turned
    /// the switch on in between.
    #[test]
    fn a_tick_is_drawn_for_each_switch_off_and_each_switch_a_refusal_names() {
        use DeletingSwitch::{RemoveDuplicates, ResolutionDowngrade, UpgradeEngine};
        let on = record().upgrades;
        let mut on = on;
        on.upgrade_interval_secs = 86_400;
        on.dedup_remove_duplicates = true;
        on.allow_resolution_downgrade = true;
        assert!(ticks_to_draw(&on, &[]).is_empty());
        let named = [FieldError {
            field: tick_name(RemoveDuplicates),
            message: TICK_NEEDED.to_string(),
        }];
        assert_eq!(ticks_to_draw(&on, &named), vec![RemoveDuplicates]);
        let mut off = on.clone();
        off.upgrade_interval_secs = 0;
        off.allow_resolution_downgrade = false;
        assert_eq!(
            ticks_to_draw(&off, &[]),
            vec![UpgradeEngine, ResolutionDowngrade]
        );
        assert_eq!(
            ticks_to_draw(&off, &named),
            vec![UpgradeEngine, RemoveDuplicates, ResolutionDowngrade]
        );
        let out = group_fields(
            Group::Upgrades,
            &|_| None,
            &named,
            &ticks_to_draw(&on, &named),
            &|_| false,
        )
        .into_string();
        assert!(
            block(&out, tick_name(RemoveDuplicates)).contains(TICK_NEEDED),
            "{out}"
        );
    }

    /// `group_fields` draws one group's fields, with no form and no button around them, so setup
    /// can put them in a form of its own; it draws only the ticks it is given.
    #[test]
    fn group_fields_draws_one_groups_fields_with_no_form_and_no_save() {
        let stored = stored_values(&record());
        let values = |name: &str| stored.get(name).cloned();
        for (group, fields) in [
            (
                Group::Debrid,
                &[
                    "provider",
                    "token",
                    "scraper_addon_url",
                    "scraper_addon_url_clear",
                    "scraper_proxy_url",
                    "scraper_proxy_url_clear",
                    "scraper_min_interval_ms",
                ][..],
            ),
            (Group::Tmdb, &["tmdb_api_key"][..]),
            (
                Group::Jellyfin,
                &[
                    "jellyfin_url",
                    "jellyfin_api_key",
                    "jellyfin_rclone_mount_path",
                    "jellyfin_clear",
                ][..],
            ),
            (
                Group::Quality,
                &[
                    "max_resolution",
                    "audio_language",
                    "subtitle_language",
                    "prefer_hevc",
                    "prefer_hdr",
                ][..],
            ),
            (
                Group::Library,
                &[
                    "removal_delay_secs",
                    "fetch_budget_per_run",
                    "episode_file_names",
                ][..],
            ),
            (
                Group::Upgrades,
                &[
                    "upgrade_interval_secs",
                    "upgrade_budget_per_tick",
                    "upgrade_idle_secs",
                    "dedup_remove_duplicates",
                    "allow_resolution_downgrade",
                ][..],
            ),
            (
                Group::Advanced,
                &[
                    "scan_interval_secs",
                    "watchlist_sync_interval_secs",
                    "episode_check_interval_secs",
                    "jellyfin_sync_interval_secs",
                    "stall_timeout_secs",
                    "acquire_dead_timeout_secs",
                    "max_acquire_attempts",
                    "cdn_first_read_mb",
                ][..],
            ),
        ] {
            let out = group_fields(group, &values, &[], &[], &|_| false).into_string();
            assert!(!out.contains("<form") && !out.contains("<button"), "{out}");
            for field in fields {
                assert!(
                    out.contains(&format!(r#"name="{field}""#)),
                    "{group:?} {field}"
                );
            }
            assert!(!out.contains("_read\""), "{group:?}: no tick unless asked");
        }
        let out = group_fields(
            Group::Upgrades,
            &values,
            &[],
            &[DeletingSwitch::RemoveDuplicates],
            &|_| false,
        )
        .into_string();
        assert!(
            out.contains(r#"name="dedup_remove_duplicates_read""#),
            "{out}"
        );
        assert!(!out.contains("upgrade_engine_read"), "{out}");
    }

    /// While the record cannot be read the page says so, and a save changes nothing. A path the
    /// page does not have answers 404.
    #[tokio::test]
    async fn a_record_that_cannot_be_read_shows_no_settings_and_saves_nothing() {
        let f = fixture().await;
        f.store
            .put_raw_ui_setting_row(SETTINGS_KEY, b"not a record, from a later build");
        let (status, body) = f.get("/ui/settings").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body.contains("The settings could not be read. Try again."),
            "{body}"
        );
        let config = f.app.config.get();
        let resp = f.post("/ui/settings/library", "removal_delay_secs=1").await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body_text(resp)
            .await
            .contains("The settings could not be saved, and nothing was changed. Try again."));
        assert_eq!(
            f.store.raw_ui_setting_row(SETTINGS_KEY).as_deref(),
            Some(&b"not a record, from a later build"[..])
        );
        assert!(Arc::ptr_eq(&f.app.config.get(), &config));
        // A connection's save reads the record before it tests anything, so it sends nothing.
        let fakes = Fakes::start(&f).await;
        for (path, form) in [
            ("/ui/settings/debrid", "provider=torbox&token=tok-other"),
            ("/ui/settings/tmdb", "tmdb_api_key=key-good"),
            (
                "/ui/settings/jellyfin",
                "jellyfin_url=http://127.0.0.1:9&jellyfin_api_key=jf-key\
                 &jellyfin_rclone_mount_path=/media",
            ),
        ] {
            let resp = f.post(path, form).await;
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR, "{path}");
        }
        assert!(fakes.provider.heads().is_empty());
        assert!(fakes.tmdb.requests().is_empty());
        assert_eq!(
            f.store.raw_ui_setting_row(SETTINGS_KEY).as_deref(),
            Some(&b"not a record, from a later build"[..])
        );

        let f = fixture().await;
        for (method_get, path) in [
            (true, "/ui/settings/quality"),
            (true, "/ui/settings/debrid"),
            (true, "/ui/settings/confirm"),
            (false, "/ui/settings"),
            (false, "/ui/settings/provider"),
            (false, "/ui/settings/debrid/confirm"),
            (true, "/ui/settings/other"),
        ] {
            let status = if method_get {
                f.get(path).await.0
            } else {
                f.post(path, "").await.status()
            };
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
    }

    // ── the connections ──────────────────────────────────────────────────────

    use crate::settings::JELLYFIN_CHANGE_REFUSED;
    use crate::test_loopback::{routes, serve, serve_fn, Loopback, Reply, Step};

    /// The tokens the fake provider takes, each with the id of the account it belongs to. `tb`
    /// is the test app's own token, and `tok-rd-same` reads the same id at the other provider.
    const ACCOUNTS: [(&str, u64); 5] = [
        ("tb", 7_340_001),
        ("tok-same", 7_340_001),
        ("tok-other", 7_340_002),
        ("tok-rd", 7_340_003),
        ("tok-rd-same", 7_340_001),
    ];

    /// The account ids, which no response and no log line may hold.
    const ACCOUNT_IDS: [&str; 3] = ["7340001", "7340002", "7340003"];

    /// What the fake provider answers `req`, for either provider, on one loopback server: the
    /// account read by the token it carries ([`ACCOUNTS`], any other refused with a 401), and a
    /// listing of the copies `listed`.
    fn fake_provider(req: &str, listed: &[&str]) -> Reply {
        let target = req.split(' ').nth(1).unwrap_or_default();
        let account = ACCOUNTS
            .iter()
            .find(|(token, _)| req.contains(&format!("Bearer {token}\r\n")))
            .map(|(_, id)| *id);
        let Some(id) = account else {
            return Reply::json(
                401,
                r#"{"success":false,"error":"BAD_TOKEN","detail":"","data":null}"#,
            );
        };
        let first_page = target.contains("offset=0") || target.contains("page=1&");
        let shown: &[&str] = if first_page { listed } else { &[] };
        match target {
            "/user" => Reply::json(200, format!(r#"{{"id":{id},"username":"someone"}}"#)),
            "/user/me" => Reply::json(200, format!(r#"{{"success":true,"data":{{"id":{id}}}}}"#)),
            t if t.starts_with("/torrents/mylist") => {
                let items: Vec<String> = shown
                    .iter()
                    .enumerate()
                    .map(|(i, hash)| {
                        format!(
                            r#"{{"id":{},"hash":"{hash}","name":"r{i}","download_finished":true,"files":[]}}"#,
                            i + 1
                        )
                    })
                    .collect();
                Reply::json(
                    200,
                    format!(r#"{{"success":true,"data":[{}]}}"#, items.join(",")),
                )
            }
            t if t.starts_with("/torrents?") => {
                let items: Vec<String> = shown
                    .iter()
                    .enumerate()
                    .map(|(i, hash)| {
                        format!(r#"{{"id":"R{i}","hash":"{hash}","filename":"r{i}","status":"downloaded"}}"#)
                    })
                    .collect();
                Reply::json(200, format!("[{}]", items.join(",")))
            }
            _ => Reply::json(404, "{}"),
        }
    }

    /// The fake services a connection's save reaches in place of the real ones: a provider
    /// ([`fake_provider`]) and TMDB, which takes the key `key-good`, answers `key-busy` with a 503
    /// and refuses any other.
    struct Fakes {
        provider: Loopback,
        tmdb: routes::Server,
    }

    impl Fakes {
        /// The fakes, with a listing of no copy, and the fixture's connections sent to them.
        async fn start(f: &Fixture) -> Fakes {
            Fakes::listing(f, &[]).await
        }

        /// The fakes, with a listing of `listed`.
        async fn listing(f: &Fixture, listed: &'static [&'static str]) -> Fakes {
            let provider = serve_fn(move |req| fake_provider(req, listed)).await;
            Fakes::with_provider(f, provider).await
        }

        /// The fakes, with `provider` as the provider.
        async fn with_provider(f: &Fixture, provider: Loopback) -> Fakes {
            let tmdb = routes::spawn(vec![
                (
                    "/authentication?api_key=key-good",
                    routes::Reply::json(r#"{"success":true,"status_code":1}"#),
                ),
                (
                    "/authentication?api_key=key-busy",
                    routes::Reply::status(503).header("Retry-After", "0"),
                ),
            ])
            .await;
            f.app
                .connections
                .send_to(Some(&provider.base), Some(&tmdb.base_url));
            Fakes { provider, tmdb }
        }
    }

    /// A fake Jellyfin server whose id is `id`. It takes the keys `jf-key` and `jf-new`, refuses
    /// any other with a 401, lists one user and gives its information, and answers any other read
    /// with an empty list.
    async fn fake_jellyfin_server(id: &'static str) -> Loopback {
        serve_fn(move |req| {
            if !(req.contains("Token=\"jf-key\"") || req.contains("Token=\"jf-new\"")) {
                return Reply::json(401, "{}");
            }
            match req.split(' ').nth(1).unwrap_or_default() {
                "/Users" => Reply::json(200, r#"[{"Name":"sam","Id":"jf-sam"}]"#),
                "/System/Info" => {
                    Reply::json(200, format!(r#"{{"ServerName":"home","Id":"{id}"}}"#))
                }
                _ => Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#),
            }
        })
        .await
    }

    /// [`record`] with the account its token `tb` belongs to recorded as its identity.
    fn connected() -> Settings {
        let mut s = record();
        s.identity.debrid_account = Some("7340001".into());
        s
    }

    /// [`connected`] with Jellyfin at `server`, with the key `jf-key` and the folder `/media`,
    /// and `server_id` recorded as its identity when given.
    fn with_jellyfin(server: &Loopback, server_id: Option<&str>) -> Settings {
        let mut s = connected();
        s.jellyfin.url = Some(server.base.clone());
        s.jellyfin.api_key = Some("jf-key".into());
        s.jellyfin.rclone_mount_path = Some("/media".into());
        s.identity.jellyfin_server = server_id.map(str::to_string);
        s
    }

    /// A Jellyfin client for `server`, as the holder holds it while the record names that server.
    fn jellyfin_client_for(server: &Loopback) -> Arc<crate::jellyfin_client::JellyfinClient> {
        Arc::new(
            crate::jellyfin_client::JellyfinClient::new(
                server.base.clone(),
                "jf-key".into(),
                "/media".into(),
            )
            .unwrap(),
        )
    }

    /// The Jellyfin form for `server`, with `key` typed.
    fn jellyfin_form(server: &str, key: &str) -> String {
        format!("jellyfin_url={server}&jellyfin_api_key={key}&jellyfin_rclone_mount_path=%2Fmedia")
    }

    /// A copy of a film in the library, as an owned record for `hash`.
    async fn own(store: &Store, hash: &str) {
        let record = crate::store::OwnedRecord {
            request: crate::store::AcquireRequest {
                imdb_id: "tt0000001".into(),
                tmdb_id: 1,
                kind: crate::scraper::MediaKind::Movie,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: None,
                metadata: crate::vfs::MediaMetadata {
                    title: "Film".into(),
                    year: Some("2001".into()),
                    media_type: crate::vfs::MediaType::Movie,
                    external_id: Some("tmdb:1".into()),
                },
            },
            provenance: crate::store::Provenance { entries: vec![] },
            added_at: 0,
            status: crate::store::OwnedStatus::Verified,
            provides: vec![],
            quality: None,
        };
        store.put_owned(hash.to_string(), record).await.unwrap();
    }

    /// The id the confirmation on `body` sends.
    fn move_id(body: &str) -> String {
        let marker = r#"name="move" value=""#;
        let at = body
            .find(marker)
            .unwrap_or_else(|| panic!("no move id: {body}"))
            + marker.len();
        body[at..at + body[at..].find('"').unwrap()].to_string()
    }

    /// The form that confirms the move on `body`.
    fn confirmation_form(body: &str) -> &str {
        let start = body
            .find(&format!(r#"<form method="post" action="{CONFIRM}""#))
            .unwrap_or_else(|| panic!("no confirmation form: {body}"));
        &body[start..start + body[start..].find("</form>").unwrap()]
    }

    /// The sentence above a refused form.
    fn alert(body: &str) -> &str {
        let marker = r#"<p class="problem" role="alert">"#;
        let at = body
            .find(marker)
            .unwrap_or_else(|| panic!("no alert: {body}"))
            + marker.len();
        &body[at..at + body[at..].find("</p>").unwrap()]
    }

    /// Rule 8 and review focus 4: no response holds a secret, stored or typed, nor an account or a
    /// server id: not the plain page, nor a page drawn after a valid save, a refused one or a move
    /// to confirm; nor does a log line. Each secret field says "Set" or "Not set" instead.
    #[tokio::test]
    async fn no_response_or_log_line_holds_a_stored_or_a_typed_secret() {
        let jellyfin = fake_jellyfin_server("5e7ver-1d").await;
        let mut stored = with_jellyfin(&jellyfin, Some("5e7ver-1d"));
        stored.debrid.token = Some("tok-same".into());
        stored.debrid.scraper_addon_url =
            Some("https://addon.example/torbox=addon-st0red/manifest.json".into());
        stored.debrid.scraper_proxy_url = Some("http://user:pr0xy-st0red@proxy.lan:3128".into());
        stored.tmdb.api_key = Some("tmdb-st0red".into());
        stored.jellyfin.api_key = Some("jf-key".into());
        let f = fixture_with(&stored).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&jellyfin)));
        let _fakes = Fakes::start(&f).await;
        let secrets = [
            "tok-same",
            "addon-st0red",
            "pr0xy-st0red",
            "tmdb-st0red",
            "jf-key",
            "5e7ver-1d",
            "tok-unknown",
            "addon-typ3d",
            "tmdb-typ3d",
            "jf-typ3d",
            "tok-other",
        ];
        let holds_none = |what: &str, body: &str| {
            for secret in secrets.iter().chain(&ACCOUNT_IDS) {
                assert!(!body.contains(secret), "{what}: {secret}: {body}");
            }
        };
        let (_, logs) = crate::test_log::capture_async(tracing::Level::TRACE, async {
            let (status, body) = f.get("/ui/settings").await;
            assert_eq!(status, StatusCode::OK);
            holds_none("the page", &body);
            for field in [
                "token",
                "scraper_addon_url",
                "scraper_proxy_url",
                "tmdb_api_key",
                "jellyfin_api_key",
            ] {
                assert!(block(&body, field).contains(">Set<"), "{field}: {body}");
                let tag = control(&body, field);
                assert!(tag.contains(r#"type="password""#), "{tag}");
                assert!(!tag.contains("value="), "{tag}");
            }
            // The address and the folder Jellyfin reads are no secrets, and are shown.
            assert!(control(&body, "jellyfin_url").contains(&jellyfin.base));

            // Refused: a token the provider turns down, typed with the address again.
            let resp = f
                .post(
                    "/ui/settings/debrid",
                    "provider=torbox&token=tok-unknown\
                     &scraper_addon_url=https://addon.example/torbox=addon-typ3d/manifest.json",
                )
                .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            holds_none("a refused token", &body_text(resp).await);
            let resp = f.post("/ui/settings/tmdb", "tmdb_api_key=tmdb-typ3d").await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            holds_none("a refused key", &body_text(resp).await);
            let resp = f
                .post(
                    "/ui/settings/jellyfin",
                    &jellyfin_form(&jellyfin.base, "jf-typ3d"),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            holds_none("a refused Jellyfin key", &body_text(resp).await);

            // A move to confirm: a token for another account, with the library holding a copy.
            own(&f.store, "aaaa").await;
            let resp = f
                .post(
                    "/ui/settings/debrid",
                    "provider=torbox&token=tok-other&scraper_addon_url_clear=on",
                )
                .await;
            assert_eq!(resp.status(), StatusCode::OK);
            holds_none("a move to confirm", &body_text(resp).await);

            // Saved: the same account's token, with the address typed again.
            let resp = f
                .post(
                    "/ui/settings/debrid",
                    "provider=torbox&token=tb\
                     &scraper_addon_url=https://addon.example/torbox=addon-typ3d/manifest.json",
                )
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            let (_, body) = f.get(location(&resp)).await;
            holds_none("the page after a save", &body);
            assert!(body.contains(r#"class="notice""#), "{body}");
        })
        .await;
        holds_none("the log", &logs);

        // With none stored, each says "Not set".
        let f = fixture_with(&Settings::default()).await;
        let (_, body) = f.get("/ui/settings").await;
        for field in [
            "token",
            "scraper_addon_url",
            "scraper_proxy_url",
            "tmdb_api_key",
            "jellyfin_api_key",
        ] {
            assert!(block(&body, field).contains(">Not set<"), "{field}: {body}");
        }
    }

    /// Rule 8: a blank secret field keeps the stored secret, and a save that changes only the
    /// release search's interval tests nothing (decision 2); the clear boxes remove the address,
    /// the proxy and the Jellyfin connection, which keeps the server's id. A form sent with
    /// nothing changed saves nothing and says so.
    #[tokio::test]
    async fn a_blank_secret_keeps_the_stored_one_and_a_clear_removes_an_optional_one() {
        let jellyfin = fake_jellyfin_server("srv-a").await;
        let mut stored = with_jellyfin(&jellyfin, Some("srv-a"));
        stored.debrid.scraper_addon_url = Some("https://addon.example/manifest.json".into());
        stored.debrid.scraper_proxy_url = Some("http://proxy.lan:3128".into());
        let f = fixture_with(&stored).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&jellyfin)));
        let fakes = Fakes::start(&f).await;

        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&token=&scraper_addon_url=&scraper_proxy_url=\
                 &scraper_min_interval_ms=2500",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let now = f.stored().await;
        assert_eq!(
            now.debrid,
            crate::settings::DebridSettings {
                scraper_min_interval_ms: 2_500,
                ..stored.debrid.clone()
            }
        );
        assert!(fakes.provider.heads().is_empty(), "nothing was tested");

        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&scraper_addon_url_clear=on&scraper_proxy_url_clear=on\
                 &scraper_min_interval_ms=2500",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let now = f.stored().await;
        assert_eq!(now.debrid.scraper_addon_url, None);
        assert_eq!(now.debrid.scraper_proxy_url, None);
        assert_eq!(now.debrid.token.as_deref(), Some("tb"));
        assert!(fakes.provider.heads().is_empty(), "nothing was tested");

        // Nothing changed: the notice says so, and nothing is tested.
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        for (path, form, named) in [
            (
                "/ui/settings/debrid",
                "provider=torbox&token=&scraper_min_interval_ms=2500",
                "provider and release search",
            ),
            ("/ui/settings/tmdb", "tmdb_api_key=", "TMDB"),
            ("/ui/settings/tmdb", "tmdb_api_key=k", "TMDB"),
            (
                "/ui/settings/jellyfin",
                &jellyfin_form(&jellyfin.base, ""),
                "Jellyfin",
            ),
        ] {
            let resp = f.post(path, form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path} {form}");
            let (_, body) = f.get(location(&resp)).await;
            assert!(
                body.contains(&format!(
                    "Nothing in the {named} settings was changed, so nothing was saved."
                )),
                "{path} {form}: {body}"
            );
        }
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(fakes.provider.heads().is_empty() && fakes.tmdb.requests().is_empty());
        assert_eq!(jellyfin.heads().len(), 0, "Jellyfin was not tested");

        // A clear removes the three Jellyfin values and keeps the server's id.
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &format!("jellyfin_clear=on&{}", jellyfin_form(&jellyfin.base, "")),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?cleared=jellyfin");
        let now = f.stored().await;
        assert_eq!(now.jellyfin, crate::settings::JellyfinSettings::default());
        assert_eq!(now.identity.jellyfin_server.as_deref(), Some("srv-a"));
        assert!(
            f.app.jellyfin_client.get().is_none(),
            "Jellyfin is no longer used"
        );
        let (_, body) = f.get(location(&resp)).await;
        assert!(
            body.contains(
                "The Jellyfin connection is cleared, and the service no longer uses Jellyfin."
            ),
            "{body}"
        );
    }

    /// Rule 12: a token, a key or a Jellyfin connection that fails its test saves nothing, and the
    /// page says why in a sentence that names the connection and holds nothing typed (decision 8).
    #[tokio::test]
    async fn a_connection_that_fails_its_test_saves_nothing_and_says_why() {
        let jellyfin = fake_jellyfin_server("srv-b").await;
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let config = f.app.config.get();
        let provider = f.app.connections.provider.get().unwrap();

        for (provider_name, label) in [("torbox", "TorBox"), ("realdebrid", "Real-Debrid")] {
            let resp = f
                .post(
                    "/ui/settings/debrid",
                    &format!(
                        "provider={provider_name}&token=tok-unknown&scraper_min_interval_ms=3000"
                    ),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{label}");
            let body = body_text(resp).await;
            assert!(
                block(&body, "token").contains(&format!(
                    r#"<p class="problem" id="token-error">That token cannot be used with {label}, so nothing was saved. Check that it was copied in full.</p>"#
                )),
                "{label}: {body}"
            );
            assert_eq!(alert(&body), REFUSED);
            assert!(control(&body, "scraper_min_interval_ms").contains(r#"value="3000""#));
            assert!(options(&body, "provider")
                .contains(&format!(r#"<option value="{provider_name}" selected>"#)));
        }

        let resp = f.post("/ui/settings/tmdb", "tmdb_api_key=key-bad").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            block(&body, "tmdb_api_key").contains(
                "That key cannot be used with TMDB, so nothing was saved. Check that it was \
                 copied in full."
            ),
            "{body}"
        );

        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&jellyfin.base, "jf-wrong"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert_eq!(
            alert(&body),
            "That address and key cannot be used with Jellyfin, so nothing was saved. Check \
             that the address starts with http:// or https:// and that the key was copied in \
             full."
        );
        assert!(
            control(&body, "jellyfin_url").contains(&jellyfin.base),
            "kept"
        );
        assert!(!control(&body, "jellyfin_api_key").contains("value="));
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form("jellyfin.lan:8096", "jf-key"),
            )
            .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "an address with no scheme"
        );

        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(Arc::ptr_eq(&f.app.config.get(), &config));
        assert!(Arc::ptr_eq(
            &f.app.connections.provider.get().unwrap(),
            &provider
        ));
    }

    /// Review focus 5: a provider that cannot be reached during the token's test, or during the
    /// listing of its account, saves nothing and says the provider could not be reached; TMDB and
    /// Jellyfin the same. Each answers 503.
    #[tokio::test]
    async fn a_service_that_cannot_be_reached_saves_nothing_and_says_so() {
        let f = fixture_with(&connected()).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let unreachable = "TorBox could not be reached, so the token could not be tested and \
                           nothing was saved. Try again later.";
        let down = serve(Vec::new(), Some(Step::json(503, "{}"))).await;
        let closed = serve(Vec::new(), None).await;
        for provider in [down, closed] {
            let _fakes = Fakes::with_provider(&f, provider).await;
            let resp = f
                .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
                .await;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(alert(&body_text(resp).await), unreachable);
        }

        let resp = f.post("/ui/settings/tmdb", "tmdb_api_key=key-busy").await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            alert(&body_text(resp).await),
            "TMDB could not be reached, so the key could not be tested and nothing was saved. \
             Try again later."
        );
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form("http://127.0.0.1:9", "jf-key"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            alert(&body_text(resp).await),
            "Jellyfin could not be reached at that address, so the connection could not be \
             tested and nothing was saved. Check the address, or try again later."
        );
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// Review focus 5: a provider that takes the connection and never answers saves nothing, and
    /// the page answers within the test's bound; one whose account is read and whose listing then
    /// fails (the record holds no account, so the listing decides) saves nothing either.
    #[tokio::test(start_paused = true)]
    async fn a_provider_that_does_not_answer_saves_nothing_within_the_tests_bound() {
        let f = fixture_with(&connected()).await;
        let hang = serve(Vec::new(), Some(Step::HangUntilClosed)).await;
        let _fakes = Fakes::with_provider(&f, hang).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let started = tokio::time::Instant::now();
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert!(
            started.elapsed() <= crate::connections::TEST_BOUND + std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(alert(&body_text(resp).await).starts_with("TorBox could not be reached"));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let f = fixture_with(&record()).await;
        own(&f.store, "aaaa").await;
        let listing_down = serve_fn(|req| {
            if req.contains("/torrents/mylist") {
                Reply::json(503, "{}")
            } else {
                fake_provider(req, &[])
            }
        })
        .await;
        let fakes = Fakes::with_provider(&f, listing_down).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(alert(&body_text(resp).await).starts_with("TorBox could not be reached"));
        assert!(
            fakes
                .provider
                .heads()
                .iter()
                .any(|h| h.contains("/torrents/mylist")),
            "the listing was asked"
        );
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// Rule 14: a token for another account while the library holds a copy is not saved. The
    /// page answers with a confirmation that says what a move does (rules 30 to 35), whose form
    /// carries only the id of the change held in memory, and no response holds the token. The
    /// same token while the library is empty is saved at once, with its account recorded.
    #[tokio::test]
    async fn a_token_for_another_account_asks_to_confirm_a_move_while_the_library_holds_a_copy() {
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        own(&f.store, "aaaa").await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let config = f.app.config.get();
        let provider = f.app.connections.provider.get().unwrap();
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(
            body.contains("<h1>Move the library to another account?</h1>"),
            "{body}"
        );
        assert!(
            body.contains(&account_move_lead("TorBox", Basis::Known)),
            "{body}"
        );
        for point in account_move_points("TorBox") {
            assert!(
                body.contains(&format!("<li>{point}</li>")),
                "{point}: {body}"
            );
        }
        let form = confirmation_form(&body);
        assert_eq!(form.matches("<input ").count(), 1, "{form}");
        assert!(form.contains(r#"<input type="hidden" name="move" value=""#));
        assert_eq!(move_id(&body).len(), 64);
        assert!(body.contains(r#"href="/ui/settings""#), "a way back");
        assert!(!body.contains("tok-other"), "{body}");
        assert_page_wording(&body);
        assert_eq!(
            f.store.raw_ui_setting_row(SETTINGS_KEY),
            before,
            "nothing saved"
        );
        assert!(Arc::ptr_eq(&f.app.config.get(), &config));
        assert!(Arc::ptr_eq(
            &f.app.connections.provider.get().unwrap(),
            &provider
        ));

        // With an empty library there is nothing to move.
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let stored = f.stored().await;
        assert_eq!(stored.debrid.token.as_deref(), Some("tok-other"));
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("7340002"));
        let (_, body) = f.get(location(&resp)).await;
        assert!(
            body.contains(
                "The provider and release search settings are saved and in use from now."
            ),
            "{body}"
        );
    }

    /// Rule 14 and review focus 5: a token for the account the record holds is saved as any other
    /// value, with no confirmation, while the library holds a copy. With no account stored, the
    /// new token's listing decides: one that holds the library's copies is the same account, and
    /// one that does not is a move.
    #[tokio::test]
    async fn a_token_for_the_same_account_is_saved_as_any_other_value() {
        let f = fixture_with(&connected()).await;
        let fakes = Fakes::start(&f).await;
        own(&f.store, "aaaa").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-same")
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let stored = f.stored().await;
        assert_eq!(stored.debrid.token.as_deref(), Some("tok-same"));
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("7340001"));
        assert!(
            !fakes
                .provider
                .heads()
                .iter()
                .any(|h| h.contains("/torrents")),
            "an account stored: the listing is not asked"
        );

        let f = fixture_with(&record()).await;
        let fakes = Fakes::listing(&f, &["AAAA", "bbbb"]).await;
        own(&f.store, "aaaa").await;
        own(&f.store, "bbbb").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-same")
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        assert_eq!(
            f.stored().await.identity.debrid_account.as_deref(),
            Some("7340001")
        );
        assert!(fakes
            .provider
            .heads()
            .iter()
            .any(|h| h.contains("/torrents/mylist")));

        let f = fixture_with(&record()).await;
        let _fakes = Fakes::listing(&f, &["cccc"]).await;
        own(&f.store, "aaaa").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-same")
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_text(resp)
            .await
            .contains("<h1>Move the library to another account?</h1>"));
        assert_eq!(f.stored().await.debrid.token.as_deref(), Some("tb"));
    }

    /// The provider can be chosen at any time, and the other provider is a move like any other,
    /// even when its account has the same id. Choosing it needs its token. With an empty library
    /// it is saved, and the provider client is the other provider's.
    #[tokio::test]
    async fn the_provider_can_be_chosen_at_any_time_and_the_other_one_is_a_move() {
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        own(&f.store, "aaaa").await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        for token in ["tok-rd", "tok-rd-same"] {
            let resp = f
                .post(
                    "/ui/settings/debrid",
                    &format!("provider=realdebrid&token={token}"),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::OK, "{token}");
            let body = body_text(resp).await;
            assert!(
                body.contains(&account_move_lead("Real-Debrid", Basis::Known)),
                "{body}"
            );
        }
        let resp = f.post("/ui/settings/debrid", "provider=realdebrid").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(block(&body_text(resp).await, "token").contains(
            "Type the Real-Debrid token. The token that is set is for another provider."
        ));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        let resp = f
            .post("/ui/settings/debrid", "provider=realdebrid&token=tok-rd")
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let stored = f.stored().await;
        assert_eq!(stored.debrid.provider.as_deref(), Some("realdebrid"));
        assert_eq!(stored.debrid.token.as_deref(), Some("tok-rd"));
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("7340003"));
        assert_eq!(f.app.provider.name(), "real-debrid");
    }

    /// Until moving to another account is built, confirming answers that it is not available,
    /// and saves nothing. A confirmation is the admin's who asked for it and is used once: one
    /// that is unknown, used or another admin's is refused, and leads back to the Settings page.
    #[tokio::test]
    async fn confirming_a_move_answers_that_it_is_not_available_and_saves_nothing() {
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        own(&f.store, "aaaa").await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let config = f.app.config.get();
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        let id = move_id(&body_text(resp).await);

        let kim = person(&f.store, "Kim", Role::Admin).await;
        let kim_token = session(&f.store, &kim).await;
        let resp =
            f.ui.handle(signed(post(CONFIRM, &format!("move={id}")), &kim_token))
                .await;
        assert_eq!(location(&resp), "/ui/settings?confirmation=gone");
        let (_, body) = f.get(location(&resp)).await;
        assert!(body.contains(CONFIRMATION_GONE), "{body}");

        let resp = f.post(CONFIRM, &format!("move={id}")).await;
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
        let body = body_text(resp).await;
        assert!(body.contains(ACCOUNT_MOVE_UNAVAILABLE), "{body}");
        assert!(body.contains(r#"href="/ui/settings""#));
        assert_eq!(
            f.store.raw_ui_setting_row(SETTINGS_KEY),
            before,
            "nothing saved"
        );
        assert!(Arc::ptr_eq(&f.app.config.get(), &config));

        for form in [format!("move={id}"), "move=0123".to_string(), String::new()] {
            let resp = f.post(CONFIRM, &form).await;
            assert_eq!(location(&resp), "/ui/settings?confirmation=gone", "{form}");
        }
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// Decision 7: a change waiting for its confirmation is held in memory, bound to the admin who
    /// made it, usable once, for ten minutes; an admin holds one at a time. Its `Debug` holds no
    /// secret and no id.
    #[test]
    fn a_move_waits_for_its_admins_confirmation_once_and_for_ten_minutes() {
        let moves = PendingMoves::new();
        let now = tokio::time::Instant::now();
        let change = || PendingChange::Account {
            kind: crate::provider::ProviderKind::TorBox,
            debrid: crate::settings::DebridSettings {
                provider: Some("torbox".into()),
                token: Some("tok-held".into()),
                ..Default::default()
            },
            account: "acct-held".into(),
            basis: Basis::Known,
        };
        let id = moves.hold("alex", change(), now);
        assert!(moves.take(&id, "kim", now).is_none(), "another admin's");
        let minute = std::time::Duration::from_secs(60);
        assert!(moves.take(&id, "alex", now + 9 * minute).is_some());
        assert!(moves.take(&id, "alex", now + 9 * minute).is_none(), "used");
        let late = moves.hold("alex", change(), now);
        assert!(
            moves.take(&late, "alex", now + 10 * minute).is_none(),
            "expired"
        );
        assert!(moves.take("not-an-id", "alex", now).is_none());
        let first = moves.hold("alex", change(), now);
        let second = moves.hold("alex", change(), now);
        assert_ne!(first, second);
        assert!(moves.take(&first, "alex", now).is_none(), "replaced");
        assert!(moves.take(&second, "alex", now).is_some());
        let shown = format!("{:?}", change());
        assert!(
            !shown.contains("tok-held") && !shown.contains("acct-held"),
            "{shown}"
        );
        let server = PendingChange::Server {
            jellyfin: crate::settings::JellyfinSettings {
                url: Some("http://jellyfin:8096".into()),
                api_key: Some("jf-held".into()),
                rclone_mount_path: Some("/media".into()),
            },
            server: "srv-held".into(),
            basis: Basis::Inferred,
        };
        let shown = format!("{server:?}");
        assert!(
            !shown.contains("jf-held") && !shown.contains("srv-held"),
            "{shown}"
        );
    }

    /// Rule 15: a new token while a release search address is set is refused until the address is
    /// typed again or cleared, before anything is tested; and a proxy address that cannot be used
    /// is refused with a message that does not hold it.
    #[tokio::test]
    async fn a_new_token_with_a_release_search_address_set_needs_the_address_again_or_cleared() {
        let mut stored = connected();
        stored.debrid.scraper_addon_url =
            Some("https://addon.example/torbox=tb/manifest.json".into());
        let f = fixture_with(&stored).await;
        let fakes = Fakes::start(&f).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-same")
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            block(&body, "scraper_addon_url").contains(
                "The address can hold the old token, so a new token needs the address typed \
                 again, or Clear ticked."
            ),
            "{body}"
        );
        assert!(fakes.provider.heads().is_empty(), "nothing was tested");
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&token=tok-same\
                 &scraper_addon_url=https://addon.example/torbox=tok-same/manifest.json",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        assert_eq!(
            f.app.scraper.base_url().as_deref(),
            Some("https://addon.example/torbox=tok-same"),
            "the release search uses the new address at once"
        );

        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&token=tb&scraper_addon_url_clear=on",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        assert_eq!(f.stored().await.debrid.scraper_addon_url, None);
        assert_eq!(
            f.app.scraper.base_url().as_deref(),
            Some("https://torrentio.strem.fun/torbox=tb")
        );

        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&scraper_proxy_url=socks5://user:pa55word@proxy.lan:1080",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            block(&body, "scraper_proxy_url").contains(
                "Type an http or https proxy address, such as http://user:password@host:3128, \
                 or tick Clear. A socks proxy cannot be used."
            ),
            "{body}"
        );
        assert!(
            !body.contains("pa55word") && !body.contains("proxy.lan"),
            "{body}"
        );
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// Rule 16: an address and key for another Jellyfin server are not saved; the page answers
    /// with a confirmation that says what a move does (rules 37 to 43), and confirming answers that
    /// the move is not available yet and saves nothing. The same server at another address is
    /// saved as any other value.
    #[tokio::test]
    async fn another_jellyfin_server_asks_to_confirm_a_move_that_is_not_available_yet() {
        let a = fake_jellyfin_server("4f1c9e2a7b3d4e5f8a9b0c1d2e3f4a5b").await;
        let b = fake_jellyfin_server("99999999999999999999999999999999").await;
        let a_again = fake_jellyfin_server("4F1C9E2A-7B3D-4E5F-8A9B-0C1D2E3F4A5B").await;
        let f = fixture_with(&with_jellyfin(&a, Some("4f1c9e2a7b3d4e5f8a9b0c1d2e3f4a5b"))).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let client = f.app.jellyfin_client.get().unwrap();

        let resp = f
            .post("/ui/settings/jellyfin", &jellyfin_form(&b.base, "jf-new"))
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(
            body.contains("<h1>Move to another Jellyfin server?</h1>"),
            "{body}"
        );
        assert!(body.contains(server_move_lead(Basis::Known)), "{body}");
        for point in SERVER_MOVE_POINTS {
            assert!(
                body.contains(&format!("<li>{point}</li>")),
                "{point}: {body}"
            );
        }
        assert_eq!(confirmation_form(&body).matches("<input ").count(), 1);
        assert!(
            !body.contains("jf-new") && !body.contains("99999999"),
            "{body}"
        );
        assert_page_wording(&body);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(Arc::ptr_eq(&f.app.jellyfin_client.get().unwrap(), &client));

        let resp = f.post(CONFIRM, &format!("move={}", move_id(&body))).await;
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
        assert!(body_text(resp).await.contains(SERVER_MOVE_UNAVAILABLE));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(Arc::ptr_eq(&f.app.jellyfin_client.get().unwrap(), &client));

        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&a_again.base, "jf-key"),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        let stored = f.stored().await;
        assert_eq!(stored.jellyfin.url.as_deref(), Some(a_again.base.as_str()));
        assert_eq!(stored.jellyfin.api_key.as_deref(), Some("jf-key"));
    }

    /// Rule 17: clearing Jellyfin, or moving it to another server, while an admin has no local
    /// password is refused with the rule's sentence, and nothing is saved; the same server at a
    /// new address is still saved, and so is a save that does not touch Jellyfin.
    #[tokio::test]
    async fn clearing_or_moving_jellyfin_while_an_admin_has_no_password_is_refused() {
        let a = fake_jellyfin_server("srv-a").await;
        let b = fake_jellyfin_server("srv-b").await;
        let a_again = fake_jellyfin_server("srv-a").await;
        let f = fixture_with(&with_jellyfin(&a, Some("srv-a"))).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        let _fakes = Fakes::start(&f).await;
        crate::users::add_user(
            &f.store,
            crate::users::NewUser {
                name: "Sam".into(),
                role: Role::Admin,
                password: None,
                jellyfin: Some(("jf-sam".into(), "sam".into())),
            },
            1,
        )
        .await
        .unwrap();
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        for form in [
            format!("jellyfin_clear=on&{}", jellyfin_form(&a.base, "")),
            jellyfin_form(&b.base, "jf-new"),
        ] {
            let resp = f.post("/ui/settings/jellyfin", &form).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{form}");
            assert_eq!(
                alert(&body_text(resp).await),
                JELLYFIN_CHANGE_REFUSED,
                "{form}"
            );
            assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before, "{form}");
        }
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&a_again.base, "jf-key"),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&scraper_min_interval_ms=4000",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
    }

    /// Rule 20: a saved connection is in use at once, with no restart: the next call through
    /// `app.provider` reaches the new provider, the Jellyfin holder holds a client for the new
    /// server, and TMDB has the key.
    #[tokio::test]
    async fn a_saved_connection_is_in_use_at_once() {
        let jellyfin = fake_jellyfin_server("srv-a").await;
        let f = fixture_with(&record()).await;
        let fakes = Fakes::start(&f).await;
        let mut no_key = record();
        no_key.tmdb.api_key = None;
        crate::settings::save(&f.store, &no_key).await.unwrap();
        f.app.tmdb_client.set_api_key(None);
        assert!(!f.app.connections.ready());

        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let asked = fakes.provider.heads().len();
        f.app.provider.get_torrents().await.unwrap();
        let heads = fakes.provider.heads();
        assert!(heads.len() > asked, "the listing reached the new provider");
        assert!(
            heads[asked..]
                .iter()
                .all(|h| h.contains("Bearer tok-other\r\n") && h.contains("/torrents/mylist")),
            "{heads:?}"
        );

        let resp = f.post("/ui/settings/tmdb", "tmdb_api_key=key-good").await;
        assert_eq!(location(&resp), "/ui/settings?saved=tmdb");
        assert!(f.app.tmdb_client.has_api_key() && f.app.connections.ready());
        let (_, body) = f.get(location(&resp)).await;
        assert!(
            body.contains("The TMDB key is saved and in use from now."),
            "{body}"
        );

        assert!(f.app.jellyfin_client.get().is_none());
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&jellyfin.base, "jf-key"),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        let asked = jellyfin.heads().len();
        let users = f.app.jellyfin_client.get().unwrap().users().await.unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(
            jellyfin.heads().len(),
            asked + 1,
            "the read reached the new server"
        );
        assert_eq!(
            f.stored().await.identity.jellyfin_server.as_deref(),
            Some("srv-a")
        );
    }

    /// Decision 6: with no server id stored and a Jellyfin connection set, the present server's
    /// id is read through the held client first, recorded, and used for the decision, so the same
    /// server at a new address is saved. When that server does not answer, the decision runs with
    /// none stored, and a new server is a move.
    #[tokio::test]
    async fn with_no_server_stored_the_present_server_is_read_first() {
        let a = fake_jellyfin_server("srv-a").await;
        let a_again = fake_jellyfin_server("SRV-A").await;
        let f = fixture_with(&with_jellyfin(&a, None)).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&a_again.base, "jf-key"),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        assert!(a.heads().iter().any(|h| h.starts_with("GET /System/Info ")));
        let stored = f.stored().await;
        assert_eq!(stored.jellyfin.url.as_deref(), Some(a_again.base.as_str()));
        assert!(stored.identity.jellyfin_server.is_some());

        let gone = serve(Vec::new(), None).await;
        let b = fake_jellyfin_server("srv-b").await;
        let f = fixture_with(&with_jellyfin(&gone, None)).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&gone)));
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/jellyfin", &jellyfin_form(&b.base, "jf-key"))
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_text(resp)
            .await
            .contains("<h1>Move to another Jellyfin server?</h1>"));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// The library gaining a copy while a token was tested over an empty library saves nothing:
    /// the save would otherwise move the library with no confirmation. Nor is a provider and
    /// token saved that no test was made for, as when another save changed the record meanwhile.
    #[tokio::test]
    async fn a_change_made_while_a_connection_was_tested_saves_nothing() {
        let f = fixture_with(&connected()).await;
        let store = f.store.clone();
        let fills = serve_fn(move |req| {
            if req.starts_with("GET /user/me ") {
                store.put_raw_owned_row("aaaa", b"a copy the scan just added");
            }
            fake_provider(req, &[])
        })
        .await;
        let _fakes = Fakes::with_provider(&f, fills).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(alert(&body_text(resp).await), CHANGED);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let form = debrid_from_form(&|name: &str| match name {
            "provider" => Some("torbox".into()),
            "token" => Some("tok-other".into()),
            _ => None,
        })
        .unwrap();
        let tested = TestedToken {
            kind: crate::provider::ProviderKind::TorBox,
            token: "tok-else".into(),
            account: "7340002".into(),
            library: LibraryIn::Empty,
            listed: false,
        };
        for tested in [None, Some(&tested)] {
            let mut s = connected();
            assert!(matches!(
                decide_debrid(&mut s, &form, tested),
                Err(Refusal::Changed)
            ));
            assert_eq!(s, connected());
        }
        let jellyfin_form = jellyfin_from_form(&|name: &str| match name {
            "jellyfin_url" => Some("http://new:8096".into()),
            "jellyfin_api_key" => Some("jf-key".into()),
            "jellyfin_rclone_mount_path" => Some("/media".into()),
            _ => None,
        })
        .unwrap();
        let other = TestedServer {
            values: crate::settings::JellyfinSettings {
                url: Some("http://other:8096".into()),
                ..Default::default()
            },
            id: "srv".into(),
        };
        let mut s = connected();
        let read = s.clone();
        assert!(matches!(
            decide_jellyfin(&mut s, &jellyfin_form, &read, Some(&other), None, false),
            Err(Refusal::Changed)
        ));
        assert_eq!(s, read);
    }

    /// Decision 3: a stored token, release search or Jellyfin connection that no client could
    /// be built from is set but cannot be used, and the page says so in its group.
    #[tokio::test]
    async fn a_stored_connection_that_cannot_be_used_says_so() {
        let f = fixture_with(&everything_changed()).await;
        let (_, body) = f.get("/ui/settings").await;
        for sentence in [TOKEN_UNUSABLE, SEARCH_UNUSABLE] {
            assert!(!body.contains(sentence), "{sentence}");
        }
        assert!(body.contains(JELLYFIN_UNUSABLE), "the holder has no client");
        f.app.connections.provider.set(None);
        f.app.connections.scraper.set(None);
        f.app.connections.jellyfin.set(Some(Arc::new(
            crate::jellyfin_client::JellyfinClient::new(
                "http://jellyfin.lan:8096".into(),
                "jf-key".into(),
                "/media".into(),
            )
            .unwrap(),
        )));
        let (_, body) = f.get("/ui/settings").await;
        let section = |slug: &str| {
            let start = body
                .find(&format!(r#"aria-labelledby="{slug}-heading""#))
                .unwrap();
            &body[start..start + body[start..].find("</section>").unwrap()]
        };
        assert!(section("debrid").contains(TOKEN_UNUSABLE), "{body}");
        assert!(section("debrid").contains(SEARCH_UNUSABLE), "{body}");
        assert!(!section("jellyfin").contains(JELLYFIN_UNUSABLE), "{body}");
    }

    /// Rule 16: a new Jellyfin address with the key left blank is refused beside the key before
    /// anything is tested, so neither address gets a request and nothing is saved. The same address
    /// with another folder still saves, keeping the key, and a new address with the key typed is
    /// tested and decided.
    #[tokio::test]
    async fn a_new_jellyfin_address_with_the_key_left_blank_sends_the_key_nowhere() {
        let a = fake_jellyfin_server("srv-a").await;
        let elsewhere = fake_jellyfin_server("srv-a").await;
        let f = fixture_with(&with_jellyfin(&a, Some("srv-a"))).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/jellyfin", &jellyfin_form(&elsewhere.base, ""))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            block(&body, "jellyfin_api_key").contains(
                "Type the key again: the key that is set would otherwise be sent to the new \
                 address."
            ),
            "{body}"
        );
        assert!(elsewhere.heads().is_empty() && a.heads().is_empty());
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &format!(
                    "jellyfin_url={}&jellyfin_api_key=&jellyfin_rclone_mount_path=%2Fmnt",
                    a.base
                ),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        let stored = f.stored().await;
        assert_eq!(stored.jellyfin.rclone_mount_path.as_deref(), Some("/mnt"));
        assert_eq!(stored.jellyfin.api_key.as_deref(), Some("jf-key"));

        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&elsewhere.base, "jf-key"),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        assert!(elsewhere
            .heads()
            .iter()
            .any(|h| h.starts_with("GET /System/Info ")));
        assert_eq!(
            f.stored().await.jellyfin.url.as_deref(),
            Some(elsewhere.base.as_str())
        );
    }

    /// Rule 15: a new proxy while the stored release search address is a plain http one, and the
    /// save keeps it, is refused beside the address before anything is tested, and nothing is
    /// saved; the page shows neither address. Typed again, it is saved.
    #[tokio::test]
    async fn a_new_proxy_with_a_plain_http_release_search_address_kept_is_refused() {
        let mut stored = connected();
        stored.debrid.scraper_addon_url = Some("http://search.lan:7000/torbox=tb".into());
        let f = fixture_with(&stored).await;
        let fakes = Fakes::start(&f).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&scraper_proxy_url=http://proxy.lan:3128",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            block(&body, "scraper_addon_url").contains(
                "The address is not an https address, so a new proxy would see it in full: a new \
                 proxy needs the address typed again, or Clear ticked."
            ),
            "{body}"
        );
        assert!(
            !body.contains("search.lan") && !body.contains("proxy.lan"),
            "{body}"
        );
        assert!(fakes.provider.heads().is_empty());
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&scraper_proxy_url=http://proxy.lan:3128\
                 &scraper_addon_url=http://search.lan:7000/torbox=tb",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        assert_eq!(
            f.stored().await.debrid.scraper_proxy_url.as_deref(),
            Some("http://proxy.lan:3128")
        );
    }

    /// The lead of a confirmation is true in every case that reaches it: where the service only
    /// infers a move, it says what it found. With no account recorded and a new account that lists
    /// half of the library's copies or fewer, and with no server recorded and a present server
    /// that does not answer, the page says so, and not that the token or the address is for
    /// another account or server.
    #[tokio::test]
    async fn a_confirmation_says_what_the_service_found_where_it_infers_a_move() {
        let f = fixture_with(&record()).await;
        let _fakes = Fakes::listing(&f, &["cccc"]).await;
        own(&f.store, "aaaa").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-same")
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(
            body.contains(&account_move_lead("TorBox", Basis::Inferred)),
            "{body}"
        );
        assert!(!body.contains(&account_move_lead("TorBox", Basis::Known)));
        assert!(
            !body.contains("This token belongs to another account"),
            "{body}"
        );

        let gone = serve(Vec::new(), None).await;
        let b = fake_jellyfin_server("srv-b").await;
        let f = fixture_with(&with_jellyfin(&gone, None)).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&gone)));
        let resp = f
            .post("/ui/settings/jellyfin", &jellyfin_form(&b.base, "jf-key"))
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(body.contains(server_move_lead(Basis::Inferred)), "{body}");
        assert!(!body.contains("lead to another Jellyfin server"), "{body}");
        for lead in [
            account_move_lead("TorBox", Basis::Inferred),
            server_move_lead(Basis::Inferred).to_string(),
        ] {
            assert!(
                !lead.chars().any(|c| c.is_ascii_digit()),
                "no id and no count: {lead}"
            );
        }
    }

    /// Decision 7: a held change whose ten minutes are over is dropped by the next form either
    /// admin sends that holds or takes one, so a token outlives its ten minutes only while nobody
    /// sends either form.
    #[test]
    fn an_expired_move_is_dropped_when_any_confirmation_is_taken() {
        let moves = PendingMoves::new();
        let now = tokio::time::Instant::now();
        let minute = Duration::from_secs(60);
        let change = || PendingChange::Server {
            jellyfin: crate::settings::JellyfinSettings::default(),
            server: "srv".into(),
            basis: Basis::Known,
        };
        moves.hold("alex", change(), now);
        let kim = moves.hold("kim", change(), now + 5 * minute);
        assert_eq!(moves.held(), 2);
        assert!(moves.take("not-an-id", "kim", now + 10 * minute).is_none());
        assert_eq!(moves.held(), 1, "Alex's expired change is gone");
        assert!(moves.take(&kim, "kim", now + 10 * minute).is_some());
        assert_eq!(moves.held(), 0);
    }

    /// Decision 6: the present server's id stands for the stored one only while the record's
    /// Jellyfin values are still those it was read through. Once another save changed them, the
    /// decision runs with no id stored, and a new server is a move the service only infers.
    #[test]
    fn the_present_servers_id_is_used_only_while_the_record_is_as_it_was_read() {
        let values = |url: &str| crate::settings::JellyfinSettings {
            url: Some(url.into()),
            api_key: Some("jf-key".into()),
            rclone_mount_path: Some("/media".into()),
        };
        let form = jellyfin_from_form(&|name: &str| match name {
            "jellyfin_url" => Some("http://new:8096".into()),
            "jellyfin_api_key" => Some("jf-key".into()),
            "jellyfin_rclone_mount_path" => Some("/media".into()),
            _ => None,
        })
        .unwrap();
        let tested = TestedServer {
            values: values("http://new:8096"),
            id: "srv-a".into(),
        };
        let mut read = connected();
        read.jellyfin = values("http://old:8096");

        let mut s = read.clone();
        assert!(decide_jellyfin(&mut s, &form, &read, Some(&tested), Some("srv-a"), false).is_ok());
        assert_eq!(
            s.jellyfin,
            values("http://new:8096"),
            "the same server: saved"
        );

        let mut s = read.clone();
        s.jellyfin = values("http://changed:8096");
        let before = s.clone();
        match decide_jellyfin(&mut s, &form, &read, Some(&tested), Some("srv-a"), false) {
            Err(Refusal::Move(change)) => {
                assert!(
                    matches!(
                        *change,
                        PendingChange::Server {
                            basis: Basis::Inferred,
                            ..
                        }
                    ),
                    "{change:?}"
                )
            }
            _ => panic!("the present id was used though the record changed"),
        }
        assert_eq!(s, before);
    }
}
