//! The admin's Settings page: every group of the settings record, each a form with its own Save
//! (rule 6 of the settings design). The three connections come first, the provider with its token
//! and the release search, the TMDB key and Jellyfin, then quality, the points of the kinds of
//! release, the library, upgrades and clean-up, and the advanced values.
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
//!
//! A save of the points that reaches copies in the library is asked about first too ([`points`]).

use super::{form_error, home_link, message, not_found};
use crate::account_move::{is_shown, MoveState};
use crate::app_state::SettingsNotChanged;
use crate::config::bool_word;
use crate::error::AppError;
use crate::settings::{
    advanced_from_form, audio_language_note, audio_language_takes, episode_names_text,
    library_from_form, quality_from_form, subtitle_language_note, subtitle_language_takes,
    unticked, upgrades_from_form, DeletingSwitch, FieldError, QualitySettings, Settings,
    UpgradeSettings, EPISODE_NAMES_CHOICES, PROVIDER_CHOICES, RESOLUTION_CHOICES,
};
use crate::ui::html::{layout, Nav, Notice};
use crate::ui::http::{page, read_form, redirect, Form, MAX_FORM_BYTES};
use crate::ui::Ctx;
use crate::users::Role;
use crate::vfs::EpisodeNames;
use dav_server::body::Body;
use hyper::{Method, Request, Response, StatusCode};
use maud::{html, Markup};
use std::collections::HashMap;
use tracing::{info, warn};

mod connections;
mod points;

/// For setup's tests of the sentence above a connection that cannot be used.
#[cfg(test)]
pub(crate) use connections::TOKEN_UNUSABLE;
use connections::{confirm, save_connection, CONFIRM, CONFIRMATION_GONE};
pub(crate) use connections::{
    connection_outcome, test_stored, unusable, Outcome, PendingChange, PendingMoves, Saver,
    SETUP_LIBRARY_BUSY, SETUP_SYNC_BUSY,
};
use points::{DRAWN, STEP};

/// The page.
const SETTINGS: &str = "/ui/settings";

/// The words of the link back to the page.
const BACK_TO_SETTINGS: &str = "Back to the settings.";

/// Where an admin dismisses the line of a finished move to another debrid account.
const MOVE_SEEN: &str = "/ui/settings/move-seen";

/// Rule 10, beside the resolution limit, with rule 26 of the points design.
pub(crate) const RESOLUTION_SENTENCE: &str = "It limits what DMM fetches. When you raise it, the \
     upgrade engine can replace copies with ones of a higher resolution, and deletes the copies it \
     replaces. When you lower it, the copies you have above the new limit are still compared by \
     their points, so they stay until a release within the limit scores enough more. To have them \
     replaced, set their resolution to Never under the points.";
/// Rule 10, beside the audio language, with rules 14 and 29 of the unread-files design: a change
/// reaches the copies the library has once a day has passed.
pub(crate) const AUDIO_SENTENCE: &str = "A change also applies to the copies the library \
     already has, a day after you make it. Until then no copy is replaced or removed as a \
     duplicate, so you can put it back. After that, the upgrade engine replaces the copies whose \
     sound is not in the new language. It replaces at most 20 copies a run, whatever the reason. \
     Each copy still being checked is checked against the new language at once, and one that fails \
     is deleted.";
/// Rule 10, beside the subtitle language, with rules 14, 24 and 29 of the unread-files design.
pub(crate) const SUBTITLE_SENTENCE: &str = "A change also applies to the copies the library \
     already has, a day after you make it. Until then no copy is replaced or removed as a \
     duplicate, so you can put it back. After that, the upgrade engine replaces the copies without \
     subtitles in the new language when it finds a release that has them, with as many points and no \
     worse a source. It replaces at most 20 copies a run, whatever the reason. Each copy still being \
     checked is checked against the new language at once, and one that fails is deleted.";
/// Rule 10, beside the removal delay.
pub(crate) const REMOVAL_DELAY_SENTENCE: &str = "A title on no list leaves the library this long \
     after its last entry came off. Shortening it brings forward the removal of every title \
     already leaving.";
/// Rule 10, beside the stall timeout, which deletes copies added at the debrid service as
/// removing duplicates does.
pub(crate) const STALL_TIMEOUT_SENTENCE: &str = "A change can bring a deletion forward. The stall \
     timeout is how long a copy may go with nothing of it arriving at the debrid service. A copy that is still \
     arriving, however slowly, is left alone. When the time passes, the copy is deleted and \
     another release is fetched in its place. A copy added at the debrid service can be deleted \
     too. Shortening it brings forward the deletion of every copy of which nothing is arriving.";
/// Rule 11, beside the episode file names.
pub(crate) const EPISODE_NAMES_SENTENCE: &str = "Changing it renames every episode file, and a \
     media server then reads the library again. The files are renamed once nothing in the library \
     has been read for the idle time under upgrades and clean-up.";
/// Rule 9, beside the upgrade interval, which turns the upgrade engine on.
pub(crate) const UPGRADE_ENGINE_SENTENCE: &str = "Every interval, the upgrade engine looks for \
     better releases of the titles in the library. When it finds one, it puts it in place and \
     deletes the copy it replaces, and a copy added at the debrid service can be replaced too. \
     It also gathers a show's single episodes into a whole season and deletes the single \
     episodes. It changes a copy only once that copy has not been read for the idle time below.";
/// Rule 9, beside the removal of duplicates.
pub(crate) const DEDUP_SENTENCE: &str = "When the library holds a title more than once, this \
     deletes the extra copies: it keeps the best copy of a film, and for a show the copies that \
     between them hold every episode. A copy added at the debrid service can be deleted too. \
     Off, the copies it would delete are only listed in the log, though a second copy of the very \
     same release is deleted either way.";

/// What a save that turns on a switch that deletes, without its tick, says beside the tick.
pub(crate) const TICK_NEEDED: &str = "Tick the box to say you have read what this deletes.";

/// What a refused form says above its fields.
const REFUSED: &str =
    "Nothing in this group was saved. The message beside each marked field says why.";

/// Beside the debrid service's token.
const TOKEN_HINT: &str = "Leave it empty to keep the token that is set. While the library holds \
     a copy, a token for another account, or for the other debrid service, moves the library \
     there, and you are asked to confirm that first.";
/// Beside the release search address.
const ADDON_HINT: &str = "A Stremio addon's address, such as \
     https://addon.example/manifest.json. With none, the default release search is used with the \
     token. The address can hold the token, so it is never shown. Leave it empty to keep the one \
     that is set.";
/// Beside the release search's proxy.
const PROXY_HINT: &str = "An http or https proxy that release searches go through, such as \
     http://user:password@host:3128. It is never shown. Leave it empty to keep the one that is \
     set. When the release search address set is not an https address, a new proxy needs that \
     address typed again, since the proxy would see it in full.";
/// Beside the TMDB key.
const TMDB_HINT: &str = "Leave it empty to keep the key that is set.";
/// Beside Jellyfin's address.
const JELLYFIN_URL_HINT: &str = "Jellyfin's address, such as http://jellyfin:8096. An address \
     and key for another Jellyfin server move DMM there, and you are asked to confirm that first.";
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

/// Beside the debrid service's token on setup's connections screen, where a token for another
/// account is saved with no confirmation.
const SETUP_TOKEN_HINT: &str = "Leave it empty to keep the token that is set. A token for \
     another account, or for the other debrid service, is saved at once: the library is then read \
     from that account, and the choices made on the existing library step are made again.";
/// Beside Jellyfin's address on setup's connections screen, where another server is saved with no
/// confirmation.
const SETUP_JELLYFIN_URL_HINT: &str = "Jellyfin's address, such as http://jellyfin:8096. An \
     address and key for another Jellyfin server are saved at once, and every link to a Jellyfin \
     account is taken away, so the users are linked again on the users step.";
/// Beside the resolution limit on setup's settings screen, which has no points: as
/// [`RESOLUTION_SENTENCE`], but for where they are.
const SETUP_RESOLUTION_HINT: &str = "It limits what DMM fetches. When you raise it, the \
     upgrade engine can replace copies with ones of a higher resolution, and deletes the copies it \
     replaces. When you lower it, the copies you have above the new limit are still compared by \
     their points, so they stay until a release within the limit scores enough more. To have them \
     replaced, set their resolution to Never under the points on the Settings page, after setup.";
/// Beside the box that clears the Jellyfin connection, on setup's connections screen.
const SETUP_JELLYFIN_CLEAR_HINT: &str = "Jellyfin is then no longer told about changes or read \
     for what users have watched, and every link to a Jellyfin account is taken away.";

/// Where a group's fields are drawn ([`group_fields`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    /// The Settings page, where a move to another account or server waits for a confirmation.
    Page,
    /// First-start setup, where it is saved at once.
    Setup,
}

/// The sentences under `field` where it is drawn: in setup, those of the three fields whose
/// sentences speak of a confirmation or of signing in say what setup does instead, and that of the
/// resolution limit says where the points are.
fn hint_in(field: &Field, place: Place) -> &'static [&'static str] {
    match (place, field.name) {
        (Place::Setup, "token") => &[SETUP_TOKEN_HINT],
        (Place::Setup, "jellyfin_url") => &[SETUP_JELLYFIN_URL_HINT],
        (Place::Setup, "jellyfin_clear") => &[SETUP_JELLYFIN_CLEAR_HINT],
        (Place::Setup, "max_resolution") => &[SETUP_RESOLUTION_HINT],
        _ => field.hint,
    }
}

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

/// What each episode naming does, named as the record stores them. The original naming gives an
/// episode file a person corrected to an episode its name does not give the canonical name
/// (rule 14 of the re-match design).
fn episode_names_say() -> String {
    let canonical = episode_names_text(EpisodeNames::Canonical);
    format!(
        "{canonical} names each episode file from the episode it holds, such as Show (2010) - \
         S01E02.mkv, and {} keeps the file's own name, except an episode file someone corrected \
         to an episode its name does not give, which gets the {canonical} name.",
        episode_names_text(EpisodeNames::Original)
    )
}

const DEBRID: [Field; 7] = [
    Field {
        name: "provider",
        label: "Debrid service",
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

const QUALITY: [Field; 3] = [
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
];

/// The one field of the points group that is not a kind's. The kinds stand above it in tables
/// ([`points::tables`]).
const POINTS: [Field; 1] = [Field {
    name: STEP,
    label: "Replace a copy when another scores at least this much more",
    kind: Kind::Number,
    hint: &[],
}];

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

const UPGRADES: [Field; 4] = [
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
            STALL_TIMEOUT_SENTENCE,
            "No other release is fetched for a title that is leaving the library, or before \
             first-start setup is finished. A copy stays when its title's details are \
             incomplete, and a copy that was ready to watch stays until first-start setup is \
             finished.",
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
    Points,
    Library,
    Upgrades,
    Advanced,
}

impl Group {
    pub(crate) const ALL: [Group; 8] = [
        Group::Debrid,
        Group::Tmdb,
        Group::Jellyfin,
        Group::Quality,
        Group::Points,
        Group::Library,
        Group::Upgrades,
        Group::Advanced,
    ];

    /// The last part of the group's save route, `/ui/settings/{slug}`, and of its notice's query.
    pub(crate) fn slug(self) -> &'static str {
        match self {
            Group::Debrid => "debrid",
            Group::Tmdb => "tmdb",
            Group::Jellyfin => "jellyfin",
            Group::Quality => "quality",
            Group::Points => "points",
            Group::Library => "library",
            Group::Upgrades => "upgrades",
            Group::Advanced => "advanced",
        }
    }

    fn from_slug(slug: &str) -> Option<Group> {
        Group::ALL.into_iter().find(|group| group.slug() == slug)
    }

    pub(crate) fn heading(self) -> &'static str {
        match self {
            Group::Debrid => "Debrid service and release search",
            Group::Tmdb => "TMDB",
            Group::Jellyfin => "Jellyfin",
            Group::Quality => "Quality",
            Group::Points => "Points",
            Group::Library => "Library",
            Group::Upgrades => "Upgrades and clean-up",
            Group::Advanced => "Advanced",
        }
    }

    /// The group's name in a sentence.
    fn named(self) -> &'static str {
        match self {
            Group::Debrid => "debrid service and release search",
            Group::Tmdb => "TMDB",
            Group::Jellyfin => "Jellyfin",
            Group::Quality => "quality",
            Group::Points => "points",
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

    /// What the group's Save says while the save waits (finding 6): a connection's save can test the
    /// connection first (rule 12), and "Saving…" is true also of one that tests nothing, as a save of
    /// the release search alone, a TMDB key left as it is or a Jellyfin connection cleared. A save
    /// of values waits on nothing, so says nothing.
    fn busy(self) -> Option<&'static str> {
        matches!(self.saves(), Saves::Connection(_)).then_some("Saving…")
    }

    /// What a save of the group is: a connection's, tested before it is saved (rule 12), one of the
    /// points, which can ask first, or a save of values.
    fn saves(self) -> Saves {
        match self {
            Group::Debrid => Saves::Connection(Connection::Debrid),
            Group::Tmdb => Saves::Connection(Connection::Tmdb),
            Group::Jellyfin => Saves::Connection(Connection::Jellyfin),
            Group::Quality => Saves::Values(Values::Quality),
            Group::Points => Saves::Points,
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
            Group::Points => &POINTS,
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
                "The debrid service and release search settings are saved and in use from now."
            }
            Group::Tmdb => "The TMDB key is saved and in use from now.",
            Group::Jellyfin => "The Jellyfin settings are saved and in use from now.",
            Group::Quality => {
                "The quality settings are saved. They apply from the next run of each job."
            }
            Group::Points => {
                "The points are saved. They apply to what DMM fetches from now, and to the copies \
                 in the library in a day."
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
    /// The points, which ask first when copies change ([`points::save`]).
    Points,
    Values(Values),
}

/// A connection's group, whose save tests the connection first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Connection {
    Debrid,
    Tmdb,
    Jellyfin,
}

impl Connection {
    pub(crate) const ALL: [Connection; 3] =
        [Connection::Debrid, Connection::Tmdb, Connection::Jellyfin];

    pub(crate) fn group(self) -> Group {
        match self {
            Connection::Debrid => Group::Debrid,
            Connection::Tmdb => Group::Tmdb,
            Connection::Jellyfin => Group::Jellyfin,
        }
    }
}

/// One of the four groups that are neither a connection nor the points.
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
    }
}

/// The switches whose tick a page draws: each that is off in `stored`, the record the page reads,
/// and each whose tick a refusal in `errors` names. A save is refused against the record as it is
/// under the saves lock and the page then reads it again, so a switch another save turned on in
/// between still gets the tick its message sits beside.
pub(crate) fn ticks_to_draw(
    stored: &UpgradeSettings,
    errors: &[FieldError],
) -> Vec<DeletingSwitch> {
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
    }
}

/// The value groups, whose forms carry the fingerprint of the group as it was drawn.
pub(crate) const VALUE_GROUPS: [Group; 5] = [
    Group::Quality,
    Group::Points,
    Group::Library,
    Group::Upgrades,
    Group::Advanced,
];

/// The hidden field of a value group's form that holds the group's fingerprint as the form was
/// drawn ([`fingerprint`]); `None` for a connection's group.
pub(crate) fn drawn_field(group: Group) -> Option<&'static str> {
    match group {
        Group::Quality => Some("quality_drawn"),
        Group::Points => Some(DRAWN),
        Group::Library => Some("library_drawn"),
        Group::Upgrades => Some("upgrades_drawn"),
        Group::Advanced => Some("advanced_drawn"),
        Group::Debrid | Group::Tmdb | Group::Jellyfin => None,
    }
}

/// The fingerprint of value group `group` in the record `s`: a hash of the group's stored form,
/// as 16 hex digits, which a form carries in its [`drawn_field`] so a save can tell whether the
/// group changed after the form was drawn. The quality group is hashed without its two switches,
/// which its form does not show and which follow the points. No value group holds a secret. `None`
/// for a connection's group.
pub(crate) fn fingerprint(group: Group, s: &Settings) -> Option<String> {
    group_text(group, s).map(|text| fingerprint_of(&text))
}

/// What [`fingerprint`] hashes: the group as the record holds it.
fn group_text(group: Group, s: &Settings) -> Option<String> {
    let text = match group {
        Group::Quality => serde_json::to_string(&QualitySettings {
            prefer_hevc: false,
            prefer_hdr: false,
            ..s.quality.clone()
        }),
        Group::Points => serde_json::to_string(&s.points),
        Group::Library => serde_json::to_string(&s.library),
        Group::Upgrades => serde_json::to_string(&s.upgrades),
        Group::Advanced => serde_json::to_string(&s.advanced),
        Group::Debrid | Group::Tmdb | Group::Jellyfin => return None,
    };
    text.ok()
}

fn fingerprint_of(text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Whether `drawn` is the fingerprint a build before 23 December 2026 gave the upgrades group of
/// `s`, whose last field was then the switch for copies above the highest resolution. A page left
/// open over the update carries one.
fn drawn_with_the_old_switch(drawn: &str, s: &Settings) -> bool {
    let text = group_text(Group::Upgrades, s).unwrap_or_default();
    let fields = text.strip_suffix('}').unwrap_or_default();
    [false, true].into_iter().any(|switch| {
        drawn
            == fingerprint_of(&format!(
                r#"{fields},"allow_resolution_downgrade":{switch}}}"#
            ))
    })
}

/// Whether a form of value group `group` that carried the fingerprint `drawn` was drawn from
/// another state of the group than the record `s` holds now, asked under the saves lock. A form
/// that carries none, as one built by hand or left open from a build before the fingerprint,
/// counts as such a form too, since nothing shows which state it was drawn from; the saves ask
/// [`carries_no_fingerprint`] first, to say which it was. A connection's group has no
/// fingerprint, and its forms keep their own check.
pub(crate) fn drawn_stale(group: Group, drawn: Option<&str>, s: &Settings) -> bool {
    let as_before = |drawn| group == Group::Upgrades && drawn_with_the_old_switch(drawn, s);
    drawn != fingerprint(group, s).as_deref() && !drawn.is_some_and(as_before)
}

/// Whether a value group's form carried no fingerprint, or an empty one: a form sent with none
/// carries an empty one once it is refused for a value and drawn again. Such a form is refused
/// with [`UNMARKED_FORM`] rather than [`STALE_FORM`], since nothing shows that the group changed
/// after it was drawn.
pub(crate) fn carries_no_fingerprint(drawn: Option<&str>) -> bool {
    drawn.is_none_or(str::is_empty)
}

/// Whether a checkbox's value is a ticked box.
pub(crate) fn is_ticked(value: Option<&str>) -> bool {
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
    values.extend(points::form_values(&s.points.clone().unwrap_or_default()));
    if u.dedup_remove_duplicates {
        values.insert("dedup_remove_duplicates", "on".to_string());
    }
    for group in VALUE_GROUPS {
        if let (Some(name), Some(drawn)) = (drawn_field(group), fingerprint(group, s)) {
            values.insert(name, drawn);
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
/// form of its own. They sit in one `div.setting-fields`, the class the stylesheet's field rules
/// hang off, so the Settings page and setup draw a field alike: each field with its label and
/// default, the value `values` gives for it, its
/// sentences as `place` says them ([`hint_in`]), the note a language code the service warns about
/// calls for, and the message `errors` holds for it, beside it. A secret's field never shows a
/// value, whatever `values` gives, and says instead whether `set` reports one stored. A field with
/// a message is marked `aria-invalid`, and its `aria-describedby` names its sentences, its note
/// and its message. After each switch in `ticks` that this group holds comes its tick, which says
/// the admin has read what the switch deletes. A value group ends with a hidden field that holds
/// the value `values` gives for its [`drawn_field`], the group's fingerprint as it was drawn. Every
/// value is escaped by `maud`.
pub(crate) fn group_fields(
    group: Group,
    values: &dyn Fn(&str) -> Option<String>,
    errors: &[FieldError],
    ticks: &[DeletingSwitch],
    set: &dyn Fn(&str) -> bool,
    place: Place,
) -> Markup {
    let defaults = stored_values(&Settings::default());
    let error = |name: &str| {
        errors
            .iter()
            .find(|e| e.field == name)
            .map(|e| e.message.as_str())
    };
    // One block, of the class whose rules give a field its width, its badge, its caution note and
    // its mark when refused, on the Settings page and on setup's screens alike (finding 22).
    html! {
        div.setting-fields {
            @if group == Group::Points {
                (points::tables(values, &error))
            }
            @for field in group.fields() {
                @let value = match field.kind {
                    Kind::Secret => None,
                    _ => values(field.name),
                };
                (field_markup(
                    field,
                    hint_in(field, place),
                    value,
                    defaults.get(field.name),
                    error(field.name),
                    set(field.name),
                ))
                @for switch in ticks.iter().filter(|switch| switch.field() == field.name) {
                    (tick_markup(*switch, values(tick_name(*switch)), error(tick_name(*switch))))
                }
            }
            @if let Some(name) = drawn_field(group) {
                input type="hidden" name=(name) value=(values(name).unwrap_or_default());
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
    sentences: &[&str],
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
    .chain(sentences.iter().map(|s| s.to_string()))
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
                            option value="" selected { "Choose a debrid service" }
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
            html! { "Only an admin can change the settings. " (home_link()) },
        );
    }
    let path = req.uri().path().to_string();
    match req.method().clone() {
        Method::GET if path == SETTINGS => {
            show(&ctx, StatusCode::OK, req.uri().query(), None).await
        }
        Method::POST if path == CONFIRM => {
            let session = crate::ui::http::cookie(req.headers(), crate::ui::SESSION_COOKIE)
                .map(str::to_string);
            match read_form(req.into_body(), MAX_FORM_BYTES).await {
                Ok(form) => confirm(&ctx, &form, session.as_deref()).await,
                Err(e) => form_error(e, Some(&ctx.user), SETTINGS, BACK_TO_SETTINGS),
            }
        }
        Method::POST if path == MOVE_SEEN => dismiss_move(&ctx).await,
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
                (Ok(form), Saves::Points) => points::save(&ctx, &form).await,
                (Ok(form), Saves::Values(values)) => save(&ctx, values, &form).await,
                (Err(e), _) => form_error(e, Some(&ctx.user), SETTINGS, BACK_TO_SETTINGS),
            }
        }
        _ => not_found(Some(&ctx.user)),
    }
}

/// What the page says after a save or a confirmation, from the query its redirect carried:
/// `saved=<group>` or `cleared=jellyfin`, which say that it was done, or `unchanged=<group>` or
/// `confirmation=gone`, which say that nothing changed. Anything else says nothing. A cleared
/// Jellyfin is said only while `stored`, the record the page draws, holds no Jellyfin connection,
/// so an address made by hand cannot say so while Jellyfin is set up.
fn notice(query: Option<&str>, stored: &Settings) -> Option<Notice> {
    let query = Form::parse(query?.as_bytes()).ok()?;
    let group = |key: &str| query.get(key).and_then(Group::from_slug);
    if let Some(group) = group("saved") {
        return Some(Notice::worked(group.saved()));
    }
    if let Some(group) = group("unchanged") {
        return Some(Notice::plain(format!(
            "Nothing in the {} settings was changed, so nothing was saved.",
            group.named()
        )));
    }
    if group("cleared") == Some(Group::Jellyfin) {
        if stored.jellyfin.connection().is_some() {
            return None;
        }
        return Some(Notice::worked(
            "The Jellyfin connection is cleared, and DMM no longer uses Jellyfin.",
        ));
    }
    (query.get("confirmation") == Some("gone")).then(|| Notice::plain(CONFIRMATION_GONE))
}

/// `POST /ui/settings/{group}` for a group that is not a connection: read the group from the form
/// and put it in the record as it is stored now. The upgrades group's change also refuses a switch
/// that deletes which it turns on, off in the stored record and on in the form, without its tick.
/// A form drawn before another save of its group ([`drawn_stale`]) saves nothing: the page answers
/// 409 with [`STALE_FORM`] above the group as it is now, so a save never puts back what another
/// changed. A form that carries no fingerprint ([`carries_no_fingerprint`]) is refused the same
/// way, under [`UNMARKED_FORM`].
async fn save(ctx: &Ctx, values: Values, form: &Form) -> Response<Body> {
    let get = |name: &str| form.get(name).map(str::to_string);
    let app = &ctx.app;
    let group = values.group();
    let drawn = drawn_field(group)
        .and_then(|name| form.get(name))
        .map(str::to_string);
    let result = match values {
        Values::Quality => {
            change_group(app, group, drawn, quality_from_form(&get), |s, quality| {
                quality.put_in(&mut s.quality);
                Ok(())
            })
            .await
        }
        Values::Library => {
            change_group(app, group, drawn, library_from_form(&get), |s, library| {
                s.library = library;
                Ok(())
            })
            .await
        }
        Values::Upgrades => {
            // The save runs in a task of its own, so its change owns what it reads of the form.
            let ticks: Vec<DeletingSwitch> = DeletingSwitch::ALL
                .into_iter()
                .filter(|switch| is_ticked(form.get(tick_name(*switch))))
                .collect();
            change_group(
                app,
                group,
                drawn,
                upgrades_from_form(&get),
                move |s, upgrades| {
                    let ticked = |switch| ticks.contains(&switch);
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
                },
            )
            .await
        }
        Values::Advanced => {
            change_group(
                app,
                group,
                drawn,
                advanced_from_form(&get),
                |s, advanced| {
                    s.advanced = advanced;
                    Ok(())
                },
            )
            .await
        }
    };
    match result {
        Ok(()) => saved(ctx, group),
        Err(SettingsNotChanged::Refused(refusal)) => refused(ctx, group, form, refusal).await,
        Err(SettingsNotChanged::Failed(e)) => not_saved(ctx, group, &e),
    }
}

/// The answer to a save of `group` that went through.
fn saved(ctx: &Ctx, group: Group) -> Response<Body> {
    info!("User {} saved the {} settings", ctx.user.id, group.slug());
    redirect(&format!("{SETTINGS}?saved={}", group.slug()))
}

/// The answer to `form`, sent for value group `group`, that saved nothing for `refusal`.
async fn refused(ctx: &Ctx, group: Group, form: &Form, refusal: GroupRefusal) -> Response<Body> {
    match refusal {
        GroupRefusal::Fields(errors) => {
            let refused = Refused {
                group,
                sent: Some(form),
                errors: &errors,
                alert: None,
            };
            show(ctx, StatusCode::BAD_REQUEST, None, Some(refused)).await
        }
        GroupRefusal::Unchanged => redirect(&format!("{SETTINGS}?unchanged={}", group.slug())),
        GroupRefusal::Stale | GroupRefusal::Unmarked => {
            let (what, alert) = match refusal {
                GroupRefusal::Unmarked => ("that carried no fingerprint", UNMARKED_FORM),
                _ => ("drawn before another save of it", STALE_FORM),
            };
            info!(
                "User {} sent a {} form {what}; nothing was saved",
                ctx.user.id,
                group.slug()
            );
            let refused = Refused {
                group,
                sent: None,
                errors: &[],
                alert: Some(alert),
            };
            show(ctx, StatusCode::CONFLICT, None, Some(refused)).await
        }
    }
}

/// Above a value group's form that was drawn before another save of the group (B-M7 of the final
/// review), drawn again as the group is now. A form drawn by a build whose group was made up
/// otherwise looks the same, so the sentence names both causes.
pub(crate) const STALE_FORM: &str = "After this form was drawn, these settings were changed in \
     another tab or by another admin, or DMM was updated, so nothing was saved. The settings are \
     shown as they are now: look at them again and save once more.";

/// Above a value group's form that carried no fingerprint (M5 of round 1), drawn again as the
/// group is now.
pub(crate) const UNMARKED_FORM: &str = "This form carried no mark of when it was drawn, as a \
     form left open from an earlier version of this page does, so nothing was saved. The settings \
     are shown as they are now: look at them again and save once more.";

/// Why a value group's save saved nothing.
pub(crate) enum GroupRefusal {
    /// Values the form refused, each beside its field (400).
    Fields(Vec<FieldError>),
    /// The form was drawn before another save of its group ([`drawn_stale`], 409).
    Stale,
    /// The form carried no fingerprint, or an empty one ([`carries_no_fingerprint`], 409).
    Unmarked,
    /// The form's values would leave the record as it is, so nothing is written and the page says
    /// that nothing was changed.
    Unchanged,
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

/// Put value group `group`, as a form function read it (`parsed`), into the record as it is
/// stored now, through `change`, which assigns it and may refuse (`AppState::change_settings`).
/// Under the saves lock the group's fingerprint is worked out again from the record, and a form
/// whose `drawn` fingerprint differs from it was drawn before another save of the group, so it
/// saves nothing ([`GroupRefusal::Stale`]); so does a form with none ([`GroupRefusal::Unmarked`]).
/// A form the function refused saves nothing either.
async fn change_group<T: Send + 'static>(
    app: &crate::app_state::AppState,
    group: Group,
    drawn: Option<String>,
    parsed: Result<T, Vec<FieldError>>,
    change: impl FnOnce(&mut Settings, T) -> Result<(), Vec<FieldError>> + Send + 'static,
) -> Result<(), SettingsNotChanged<GroupRefusal>> {
    match parsed {
        Ok(values) => {
            app.change_settings(move |s| {
                if carries_no_fingerprint(drawn.as_deref()) {
                    return Err(GroupRefusal::Unmarked);
                }
                if drawn_stale(group, drawn.as_deref(), s) {
                    return Err(GroupRefusal::Stale);
                }
                let before = s.clone();
                change(s, values).map_err(GroupRefusal::Fields)?;
                if *s == before {
                    return Err(GroupRefusal::Unchanged);
                }
                Ok(())
            })
            .await
        }
        Err(errors) => Err(SettingsNotChanged::Refused(GroupRefusal::Fields(errors))),
    }
}

/// A form that was refused: its group, what it sent (`None` to draw the group as it is stored now,
/// as for a form drawn before another save of it), why, and the sentence above its fields when it
/// is not [`REFUSED`].
struct Refused<'a> {
    group: Group,
    sent: Option<&'a Form>,
    errors: &'a [FieldError],
    alert: Option<&'a str>,
}

/// The page: the stored record's groups, each a form, or, for `refused`, that group with the
/// values its form sent, its secrets left out, and the messages beside them, or as it is stored
/// when the refusal sent none. `query`, the page's own query, says what the last save did
/// ([`notice`], judged against the record the page draws). A switch that deletes is drawn with its
/// tick as [`ticks_to_draw`] says.
async fn show(
    ctx: &Ctx,
    status: StatusCode,
    query: Option<&str>,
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
    let notice = notice(query, &stored);
    let shown = stored_values(&stored);
    let from_record = |name: &str| shown.get(name).cloned();
    let set = secrets_set(&stored);
    let errors = refused.as_ref().map_or(&[][..], |r| r.errors);
    let ticks = ticks_to_draw(&stored.upgrades, errors);
    let moving = match crate::account_move::load_state(&ctx.app.store).await {
        Ok(state) => state.as_ref().and_then(move_line),
        Err(e) => {
            warn!("The Settings page could not read how far the account move has got: {e}");
            None
        }
    };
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
                        (notice)
                    }
                    @if let Some(moving) = &moving {
                        (moving)
                    }
                    @for group in Group::ALL {
                        @let heading = format!("{}-heading", group.slug());
                        @let this = refused.as_ref().filter(|r| r.group == group);
                        section aria-labelledby=(heading) {
                            h2 id=(heading) { (group.heading()) }
                            @if group == Group::Points {
                                p.hint { (points::LEAD) }
                            }
                            @for caution in unusable(&ctx.app.connections, group, &stored) {
                                p.caution { (caution) }
                            }
                            @if let Some(r) = this {
                                p.problem role="alert" { (r.alert.unwrap_or(REFUSED)) }
                            }
                            form method="post" action=(format!("{SETTINGS}/{}", group.slug()))
                                data-busy=[group.busy()] {
                                @match this.and_then(|r| r.sent.map(|sent| (r, sent))) {
                                    Some((r, sent)) => {
                                        (group_fields(
                                            group,
                                            &|name| sent.get(name).map(str::to_string),
                                            r.errors,
                                            &ticks,
                                            &set,
                                            Place::Page,
                                        ))
                                    }
                                    None => (group_fields(
                                        group,
                                        &from_record,
                                        &[],
                                        &ticks,
                                        &set,
                                        Place::Page,
                                    )),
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

/// The line that says how far a move to another debrid account has got (rule 36): how many
/// releases were brought over, how many given up and how many still wait, and for a finished move
/// a button that dismisses the line. `None` for no move, or one dismissed.
fn move_line(state: &MoveState) -> Option<Markup> {
    if !is_shown(state) {
        return None;
    }
    let (brought, given_up, waiting) = (state.brought_over, state.given_up, state.waiting.len());
    Some(if waiting > 0 {
        html! {
            p.notice role="status" id="move" {
                (format!("The library is moving to the new account: {brought} brought over, \
                          {given_up} given up and {waiting} still waiting."))
            }
        }
    } else {
        html! {
            p.notice role="status" id="move" {
                (format!("The library has moved to the new account: {brought} brought over and \
                          {given_up} given up. A listed title whose release was given up is \
                          searched for as any title the library lacks."))
            }
            form.dismiss method="post" action=(MOVE_SEEN) {
                button type="submit" { "Dismiss" }
            }
        }
    })
}

/// `POST /ui/settings/move-seen`: dismiss the line of a finished move
/// (`account_move::dismiss_finished`) and go back to the page. A move still running keeps its
/// line.
async fn dismiss_move(ctx: &Ctx) -> Response<Body> {
    match crate::account_move::dismiss_finished(&ctx.app).await {
        Ok(_) => redirect(SETTINGS),
        Err(e) => {
            warn!("The line of the finished move could not be dismissed: {e}");
            message(
                StatusCode::INTERNAL_SERVER_ERROR,
                Some(&ctx.user),
                "Not dismissed",
                html! {
                    "The line could not be dismissed. Try again. "
                    a href=(SETTINGS) { "Back to the settings." }
                },
            )
        }
    }
}

/// The answer when the settings record cannot be read. Nothing has been written.
fn unreadable(ctx: &Ctx) -> Response<Body> {
    message(
        StatusCode::SERVICE_UNAVAILABLE,
        Some(&ctx.user),
        "Settings unavailable",
        html! { "The settings could not be read. Try again. " (home_link()) },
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
    pub(super) fn record() -> Settings {
        let mut s = Settings::default();
        s.debrid.provider = Some("torbox".into());
        s.debrid.token = Some("tb".into());
        s.tmdb.api_key = Some("k".into());
        s
    }

    /// [`record`] with every value other than its default: a release search address, a proxy, an
    /// interval and a Jellyfin connection beside the test app's token and TMDB key, and every
    /// value of the four other groups.
    pub(super) fn everything_changed() -> Settings {
        let mut stored = record();
        stored.debrid.scraper_addon_url = Some("https://addon.example/manifest.json".into());
        stored.debrid.scraper_proxy_url = Some("http://proxy.lan:3128".into());
        stored.debrid.scraper_min_interval_ms = 2_500;
        stored.jellyfin.url = Some("http://jellyfin.lan:8096".into());
        stored.jellyfin.api_key = Some("jf-key".into());
        stored.jellyfin.rclone_mount_path = Some("/media".into());
        stored = stored.with_points(crate::points::Points {
            step: 45,
            ..crate::points::Points::seeded(false, true)
        });
        stored.quality.max_resolution = "720p".into();
        stored.quality.audio_language = "fra".into();
        stored.quality.subtitle_language = "en".into();
        stored.library.removal_delay_secs = 4567;
        stored.library.fetch_budget_per_run = 11;
        stored.library.episode_file_names = "original".into();
        stored.upgrades.upgrade_interval_secs = 0;
        stored.upgrades.upgrade_budget_per_tick = Some(77);
        stored.upgrades.upgrade_idle_secs = 45;
        stored.upgrades.dedup_remove_duplicates = false;
        stored.advanced.scan_interval_secs = 123;
        stored.advanced.watchlist_sync_interval_secs = 601;
        stored.advanced.episode_check_interval_secs = 3601;
        stored.advanced.jellyfin_sync_interval_secs = 61;
        stored.advanced.stall_timeout_secs = 3601;
        stored.advanced.acquire_dead_timeout_secs = 601;
        stored.advanced.max_acquire_attempts = 4;
        stored.advanced.cdn_first_read_mb = 12;
        let d = Settings::default();
        assert!(
            stored.debrid != d.debrid
                && stored.tmdb != d.tmdb
                && stored.jellyfin != d.jellyfin
                && stored.quality != d.quality
                && stored.points != d.points
                && stored.library != d.library
                && stored.upgrades != d.upgrades
                && stored.advanced != d.advanced
        );
        stored
    }

    /// What the form posting to `action` sends as the page drew it, as a browser sends it: each
    /// text field with its value, each choice with its chosen option, and each ticked box with its
    /// value. Read from the page alone, so the names are the page's.
    pub(super) fn sent_by(body: &str, action: &str) -> String {
        let start = body
            .find(&format!(r#"<form method="post" action="{action}""#))
            .unwrap_or_else(|| panic!("no form for {action}"));
        let form = &body[start..start + body[start..].find("</form>").unwrap()];
        let attr = |tag: &str, name: &str| {
            let marker = format!(r#" {name}=""#);
            let at = tag.find(&marker)? + marker.len();
            let value = &tag[at..at + tag[at..].find('"')?];
            Some(value.replace("&quot;", "\"").replace("&amp;", "&"))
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
    pub(super) struct Fixture {
        pub(super) ui: UiService,
        pub(super) store: Store,
        pub(super) app: AppState,
        pub(super) alex: UserRecord,
        pub(super) token: String,
    }

    pub(super) async fn fixture_with(stored: &Settings) -> Fixture {
        fixture_on(Store::in_memory(), stored).await
    }

    /// [`fixture_with`] over `store`.
    pub(super) async fn fixture_on(store: Store, stored: &Settings) -> Fixture {
        let f = before_setup_on(store, None).await;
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

    pub(super) async fn fixture() -> Fixture {
        fixture_with(&record()).await
    }

    /// Finding 6: a save of a connection can test it before it saves (rule 12), so the form of each
    /// connection carries the words its button shows while it waits, "Saving…", which is true also
    /// of a save that tests nothing (round 1, W-I2); a save of values waits on nothing and carries
    /// none, and nor does signing out.
    #[tokio::test]
    async fn a_connections_save_says_it_is_saving_and_a_save_of_values_says_nothing() {
        let f = fixture_with(&everything_changed()).await;
        let (_, body) = f.get(SETTINGS).await;
        let mut want = vec![("/ui/signout".to_string(), None)];
        for group in Group::ALL {
            let words =
                matches!(group.saves(), Saves::Connection(_)).then(|| "Saving…".to_string());
            want.push((format!("{SETTINGS}/{}", group.slug()), words));
        }
        assert_eq!(busy_words(&body), want);
        assert_eq!(
            want.iter().filter(|(_, w)| w.is_some()).count(),
            3,
            "the debrid service, TMDB and Jellyfin"
        );
    }

    impl Fixture {
        pub(super) async fn get(&self, path: &str) -> (StatusCode, String) {
            let resp = self.ui.handle(signed(get(path), &self.token)).await;
            (resp.status(), body_text(resp).await)
        }

        pub(super) async fn post(&self, path: &str, form: &str) -> hyper::Response<Body> {
            self.ui.handle(signed(post(path, form), &self.token)).await
        }

        /// Post `form` to a value group's `action` as a browser sends it from the page drawn now:
        /// with the fingerprint that the page's form for `action` carries in its hidden field
        /// ([`drawn_field`]), read from the page.
        pub(super) async fn post_as_drawn(
            &self,
            action: &str,
            form: &str,
        ) -> hyper::Response<Body> {
            let (_, page) = self.get(SETTINGS).await;
            let name = action
                .strip_prefix(&format!("{SETTINGS}/"))
                .and_then(Group::from_slug)
                .and_then(drawn_field)
                .unwrap_or_else(|| panic!("{action} is no value group's form"));
            let drawn = form_urlencoded::parse(sent_by(&page, action).as_bytes())
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.into_owned())
                .unwrap_or_else(|| panic!("the page's {action} form carries no {name}"));
            let mut sent = form_urlencoded::Serializer::new(form.to_string());
            sent.append_pair(name, &drawn);
            self.post(action, &sent.finish()).await
        }

        pub(super) async fn stored(&self) -> Settings {
            crate::settings::load(&self.store).await.unwrap().unwrap()
        }
    }

    /// The tag of the form control named `name`, from its `<` to its `>`.
    pub(super) fn control<'a>(body: &'a str, name: &str) -> &'a str {
        let at = body
            .find(&format!(r#"name="{name}""#))
            .unwrap_or_else(|| panic!("no control {name}: {body}"));
        let start = body[..at].rfind('<').unwrap();
        let end = at + body[at..].find('>').unwrap();
        &body[start..=end]
    }

    /// The options of the choice named `name`.
    pub(super) fn options<'a>(body: &'a str, name: &str) -> &'a str {
        let tag = control(body, name);
        let start = body.find(tag).unwrap();
        let end = start + body[start..].find("</select>").unwrap();
        &body[start..end]
    }

    /// The block of the field named `name`: its label, control, sentence and message.
    pub(super) fn block<'a>(body: &'a str, name: &str) -> &'a str {
        let tag = control(body, name);
        let at = body.find(tag).unwrap();
        let start = body[..at].rfind(r#"<div class="field"#).unwrap();
        let end = at + body[at..].find("</div>").unwrap();
        &body[start..end]
    }

    /// A whole upgrades form: the interval, the budget and idle time at their defaults, the box, and
    /// the ticks named.
    fn upgrades_form(interval: &str, dedup: bool, ticks: &[&str]) -> String {
        let mut form = format!(
            "upgrade_interval_secs={interval}&upgrade_budget_per_tick=&upgrade_idle_secs=300"
        );
        if dedup {
            form.push_str("&dedup_remove_duplicates=on");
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
        // A finished move nobody has dismissed: only an admin may dismiss it.
        use crate::account_move::{save_state, MOVE_KEY};
        let finished = MoveState {
            brought_over: 4,
            ..MoveState::default()
        };
        save_state(&f.store, &finished).await.unwrap();
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let move_before = f.store.raw_ui_setting_row(MOVE_KEY);
        let config = f.app.config.get();
        let posts = [
            ("/ui/settings/quality", "max_resolution=720p"),
            ("/ui/settings/points", "points_step=5"),
            ("/ui/settings/library", "removal_delay_secs=0"),
            ("/ui/settings/upgrades", "upgrade_interval_secs=0"),
            ("/ui/settings/advanced", "scan_interval_secs=10"),
            ("/ui/settings/debrid", "provider=torbox&token=tok-jo"),
            ("/ui/settings/tmdb", "tmdb_api_key=key-jo"),
            ("/ui/settings/jellyfin", "jellyfin_clear=on"),
            ("/ui/settings/confirm", "move=0123"),
            (MOVE_SEEN, ""),
        ];
        let resp = f.ui.handle(signed(get("/ui/settings"), &jo_token)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = body_text(resp).await;
        assert!(body.contains("Admins only"), "{body}");
        // The refusal leads to the user's own watchlist (finding 16).
        assert!(
            body.contains(
                r#"Only an admin can change the settings. <a href="/ui/watchlist">Go to your watchlist.</a>"#
            ),
            "{body}"
        );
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
        assert_eq!(
            f.store.raw_ui_setting_row(MOVE_KEY),
            move_before,
            "the finished move is not dismissed"
        );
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
        for heading in [
            "Quality",
            "Points",
            "Library",
            "Upgrades and clean-up",
            "Advanced",
        ] {
            assert!(body.contains(&format!(">{heading}</h2>")), "{heading}");
        }
        for (path, save) in [
            ("/ui/settings/quality", "Save quality"),
            ("/ui/settings/points", "Save points"),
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
            ("points_hevc", "0"),
            ("points_hlg", "4"),
            ("points_step", "45"),
            ("removal_delay_secs", "4567"),
            ("fetch_budget_per_run", "11"),
            ("upgrade_interval_secs", "0"),
            ("upgrade_budget_per_tick", "77"),
            ("upgrade_idle_secs", "45"),
            ("scan_interval_secs", "123"),
            ("watchlist_sync_interval_secs", "601"),
            ("episode_check_interval_secs", "3601"),
            ("jellyfin_sync_interval_secs", "61"),
            ("stall_timeout_secs", "3601"),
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
        let tag = control(&body, "dedup_remove_duplicates");
        assert!(tag.contains(r#"type="checkbox""#), "{tag}");
        assert!(!tag.contains("checked"), "{tag}");
        // Each field says its default beside its label.
        assert!(block(&body, "removal_delay_secs").contains("default 604800"));
        assert!(block(&body, "scan_interval_secs").contains("default 60"));
        assert!(block(&body, "max_resolution").contains("default 1080p"));
        // A budget with no limit shows an empty field.
        let f = fixture().await;
        let (_, body) = f.get("/ui/settings").await;
        assert!(control(&body, "upgrade_budget_per_tick").contains(r#"value="""#));
    }

    /// A form that cannot be read says so and leads back to the Settings page, and saves nothing.
    #[tokio::test]
    async fn a_form_that_cannot_be_read_says_so_and_leads_back_to_the_settings() {
        let f = fixture().await;
        let before = f.stored().await;
        for path in ["/ui/settings/quality", "/ui/settings/tmdb"] {
            let resp = f.post(path, "audio_language=%FF").await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
            let body = body_text(resp).await;
            assert!(
                body.contains(
                    r#"The form sent could not be read. <a href="/ui/settings">Back to the settings.</a>"#
                ),
                "{path}: {body}"
            );
        }
        assert_eq!(f.stored().await, before);
    }

    /// The first group calls TorBox or Real-Debrid the debrid service, and names the two where the
    /// admin chooses one. Its sentences say DMM for the program.
    #[tokio::test]
    async fn the_debrid_service_group_says_debrid_service_and_names_the_two() {
        let f = fixture_with(&Settings::default()).await;
        let (_, body) = f.get("/ui/settings").await;
        assert!(
            body.contains(r#"<h2 id="debrid-heading">Debrid service and release search</h2>"#),
            "{body}"
        );
        assert!(
            body.contains(">Save debrid service and release search</button>"),
            "{body}"
        );
        assert!(
            block(&body, "provider").contains(r#"<label for="provider">Debrid service"#),
            "{body}"
        );
        let choices = options(&body, "provider");
        for option in [
            r#"<option value="" selected>Choose a debrid service</option>"#,
            ">Real-Debrid</option>",
            ">TorBox</option>",
        ] {
            assert!(choices.contains(option), "{option}: {choices}");
        }
        assert!(
            block(&body, "token").contains(
                "Leave it empty to keep the token that is set. While the library holds a copy, a \
                 token for another account, or for the other debrid service, moves the library \
                 there, and you are asked to confirm that first."
            ),
            "{body}"
        );
        assert!(
            block(&body, "jellyfin_url").contains(
                "An address and key for another Jellyfin server move DMM there, and you are asked \
                 to confirm that first."
            ),
            "{body}"
        );
        // A copy someone added at the debrid service is named so where a switch can delete it.
        assert!(
            block(&body, "upgrade_interval_secs")
                .contains("a copy added at the debrid service can be replaced too."),
            "{body}"
        );
        assert!(
            block(&body, "dedup_remove_duplicates")
                .contains("A copy added at the debrid service can be deleted too."),
            "{body}"
        );
        assert_page_wording(&body);
    }

    /// Finding 42 of the follow-up leaves the Settings page as it was: its way back names no card,
    /// and its notice stands under its heading.
    #[tokio::test]
    async fn the_settings_pages_notice_stands_under_its_heading_and_its_way_back_names_no_card() {
        let f = fixture().await;
        let form = "max_resolution=2160p&audio_language=ENG&subtitle_language=en";
        let resp = f.post_as_drawn("/ui/settings/quality", form).await;
        let to = location(&resp).to_string();
        assert_eq!(to, "/ui/settings?saved=quality");
        let (_, body) = f.get(&to).await;
        assert!(
            body.contains(r#"<h1>Settings</h1><p class="notice good" role="status">"#),
            "{body}"
        );
        assert!(!body.contains(r#"id="card-"#), "{body}");
    }

    /// Fix round 1: a save of values that would leave the record as it is writes nothing, wakes
    /// no job, and the page says plainly that nothing was changed, as a save of a connection does.
    #[tokio::test]
    async fn a_save_of_values_that_changes_nothing_says_so_and_writes_nothing() {
        let f = fixture().await;
        let form = "max_resolution=2160p&audio_language=ENG&subtitle_language=en";
        let resp = f.post_as_drawn("/ui/settings/quality", form).await;
        assert_eq!(location(&resp), "/ui/settings?saved=quality");
        let before = f.stored().await;
        let changed = f.app.config.changed();
        let resp = f.post_as_drawn("/ui/settings/quality", form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/settings?unchanged=quality");
        assert_eq!(f.stored().await, before);
        assert!(!changed.has_changed().unwrap(), "no job is woken");
        let (_, body) = f.get(location(&resp)).await;
        assert!(
            body.contains(
                r#"<p class="notice" role="status">Nothing in the quality settings was changed, so nothing was saved.</p>"#
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_valid_save_changes_the_record_and_the_running_configuration_and_says_so() {
        let f = fixture().await;
        let changed = f.app.config.changed();
        let before = f.stored().await;
        let provider = f.app.connections.provider.get().expect("a provider client");

        let resp = f
            .post_as_drawn(
                "/ui/settings/quality",
                "max_resolution=2160p&audio_language=ENG&subtitle_language=en",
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
                ..before.quality.clone()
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
        assert_eq!(
            Some(&config.acquisition.prefs.points),
            before.points.as_ref()
        );
        assert!(changed.has_changed().unwrap(), "the jobs are woken");
        let (status, body) = f.get(location(&resp)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(
                r#"<p class="notice good" role="status">The quality settings are saved. They apply from the next run of each job.</p>"#
            ),
            "{body}"
        );

        let resp = f
            .post_as_drawn(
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
            .post_as_drawn(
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
        let config = f.app.config.get();
        assert_eq!(config.upgrade.interval_secs, 3600);
        assert_eq!(config.upgrade.budget_per_tick, Some(40));
        let (_, body) = f.get("/ui/settings?saved=upgrades").await;
        assert!(body.contains(
            "The upgrade and clean-up settings are saved. They apply from the next run of each \
             job, and the interval from the next wait."
        ));

        let resp = f
            .post_as_drawn(
                "/ui/settings/advanced",
                "scan_interval_secs=120&watchlist_sync_interval_secs=600\
                 &episode_check_interval_secs=7200&jellyfin_sync_interval_secs=120\
                 &stall_timeout_secs=7200&acquire_dead_timeout_secs=300&max_acquire_attempts=3\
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
                stall_timeout_secs: 7200,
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
        assert!(!body.contains(r#"class="notice"#), "{body}");
    }

    /// Fix round 2: "The Jellyfin connection is cleared" is drawn only while the stored record holds
    /// no Jellyfin connection, so an address made by hand cannot say so while Jellyfin is set up.
    #[tokio::test]
    async fn a_cleared_jellyfin_is_said_only_while_the_record_holds_no_jellyfin_connection() {
        let words = "The Jellyfin connection is cleared, and DMM no longer uses Jellyfin.";
        let f = fixture_with(&everything_changed()).await;
        let (status, body) = f.get("/ui/settings?cleared=jellyfin").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains(words), "{body}");
        let f = fixture().await;
        let (status, body) = f.get("/ui/settings?cleared=jellyfin").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(words), "{body}");
    }

    /// Finding 19: a notice that what the admin did was done, a save or a cleared connection, is
    /// in the good colour; one that says nothing was changed is plain.
    #[test]
    fn a_notice_that_something_worked_is_in_the_good_colour() {
        let drawn = |query: &str| {
            maud::Render::render(&notice(Some(query), &record()).expect(query)).into_string()
        };
        for (query, starts) in [
            (
                "saved=quality",
                r#"<p class="notice good" role="status">The quality settings are saved."#,
            ),
            (
                "cleared=jellyfin",
                r#"<p class="notice good" role="status">The Jellyfin connection is cleared"#,
            ),
            (
                "unchanged=quality",
                r#"<p class="notice" role="status">Nothing in the quality settings was changed"#,
            ),
            (
                "confirmation=gone",
                r#"<p class="notice" role="status">That confirmation can no longer be used"#,
            ),
        ] {
            let out = drawn(query);
            assert!(out.starts_with(starts), "{query}: {out}");
        }
    }

    /// Finding 22: the fields of each group sit in `setting-fields`, the class whose rules give a
    /// field its width, its "Set" badge, its caution note and its mark when refused, which setup's
    /// connections and settings screens carry too, since they draw their fields with
    /// [`group_fields`]. Its Save stays outside, in the group's form.
    #[tokio::test]
    async fn each_groups_fields_sit_in_the_class_setup_shares() {
        let f = fixture().await;
        let (_, body) = f.get("/ui/settings").await;
        assert_eq!(
            body.matches(r#"<div class="setting-fields">"#).count(),
            Group::ALL.len(),
            "{body}"
        );
        assert!(
            body.contains(r#"<form method="post" action="/ui/settings/tmdb" data-busy="Saving…"><div class="setting-fields"><div class="field">"#),
            "{body}"
        );
        assert!(
            body.contains(r#"</div></div><button type="submit">Save TMDB key</button></form>"#),
            "{body}"
        );
    }

    /// Finding 13: each Save on the Settings page is plain, so the page has no filled button.
    #[tokio::test]
    async fn every_save_on_the_settings_page_is_plain() {
        let f = fixture().await;
        let (_, body) = f.get("/ui/settings").await;
        assert!(body.contains(">Save advanced</button>"), "{body}");
        assert_eq!(filled_buttons(&body), Vec::<String>::new(), "{body}");
    }

    #[tokio::test]
    async fn a_refused_value_answers_400_beside_its_field_keeps_the_typed_values_and_changes_nothing(
    ) {
        let f = fixture().await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let config = f.app.config.get();
        let changed = f.app.config.changed();

        let resp = f
            .post_as_drawn(
                "/ui/settings/advanced",
                "scan_interval_secs=9&watchlist_sync_interval_secs=1234\
                 &episode_check_interval_secs=7200&jellyfin_sync_interval_secs=120\
                 &stall_timeout_secs=1800&acquire_dead_timeout_secs=300&max_acquire_attempts=3\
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
            // A copy must be stuck for an hour at least before it is replaced.
            (
                "stall_timeout_secs",
                "Type a whole number of seconds, 3600 or more.",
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

        // A refused quality form keeps its other values.
        let resp = f
            .post_as_drawn(
                "/ui/settings/quality",
                "max_resolution=720p&audio_language=english&subtitle_language=en",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(block(&body, "audio_language").contains(
            "Type original for the title's languages, or a language code such as en or eng."
        ));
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
        for (switch, form, ticked) in [
            (
                DeletingSwitch::UpgradeEngine,
                upgrades_form("86400", false, &[]),
                upgrades_form("86400", false, &["upgrade_engine_read"]),
            ),
            (
                DeletingSwitch::RemoveDuplicates,
                upgrades_form("0", true, &[]),
                upgrades_form("0", true, &["dedup_remove_duplicates_read"]),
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

            let resp = f.post_as_drawn("/ui/settings/upgrades", &form).await;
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

            let resp = f.post_as_drawn("/ui/settings/upgrades", &ticked).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{switch:?}");
            assert!(switch.is_on(&f.stored().await.upgrades), "{switch:?}");
            let config = f.app.config.get();
            let running = match switch {
                DeletingSwitch::UpgradeEngine => config.upgrade.enabled(),
                DeletingSwitch::RemoveDuplicates => config.dedup_remove_duplicates,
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
        let f = fixture_with(&on).await;
        let resp = f
            .post_as_drawn("/ui/settings/upgrades", &upgrades_form("3600", true, &[]))
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(f.stored().await.upgrades.upgrade_interval_secs, 3600);
        let resp = f
            .post_as_drawn("/ui/settings/upgrades", &upgrades_form("off", false, &[]))
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let stored = f.stored().await.upgrades;
        for switch in DeletingSwitch::ALL {
            assert!(!switch.is_on(&stored), "{switch:?}");
        }
        assert!(!f.app.config.get().upgrade.enabled());
    }

    /// Rule 26 of the points design: a page the build before drew still shows the switch for copies
    /// above the highest resolution, sends it when it is ticked, and marks the group with a
    /// fingerprint that counts it. The form saves, without the switch. One drawn from other values
    /// is refused as before.
    #[tokio::test]
    async fn a_form_drawn_while_there_was_a_switch_for_copies_above_the_limit_saves() {
        use std::hash::{Hash, Hasher};
        // The group as that build stored it, with every other value at its default.
        let drawn = |interval: u64, switch: bool| {
            let stored = format!(
                r#"{{"upgrade_interval_secs":{interval},"upgrade_budget_per_tick":null,"upgrade_idle_secs":300,"dedup_remove_duplicates":true,"allow_resolution_downgrade":{switch}}}"#
            );
            let mut hasher = std::hash::DefaultHasher::new();
            stored.hash(&mut hasher);
            format!("{:016x}", hasher.finish())
        };
        for (interval, was_on, saves) in [
            (86_400, false, true),
            (86_400, true, true),
            (3_600, false, false),
        ] {
            let f = fixture().await;
            let form = format!(
                "{}&allow_resolution_downgrade=on&allow_resolution_downgrade_read=on&upgrades_drawn={}",
                upgrades_form("7200", true, &[]),
                drawn(interval, was_on)
            );
            let resp = f.post("/ui/settings/upgrades", &form).await;
            let case = format!("{interval} {was_on}");
            let stored = f.stored().await.upgrades;
            if saves {
                assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{case}");
                assert_eq!(stored.upgrade_interval_secs, 7_200, "{case}");
                let row = f.store.raw_ui_setting_row(SETTINGS_KEY);
                assert!(!format!("{row:?}").contains("downgrade"), "{case}");
            } else {
                assert_eq!(resp.status(), StatusCode::CONFLICT, "{case}");
                assert_eq!(stored.upgrade_interval_secs, 86_400, "{case}");
            }
        }
        let (_, page) = fixture().await.get("/ui/settings").await;
        assert!(!page.contains("allow_resolution_downgrade"));
    }

    /// A quality form the build before drew carries a fingerprint that counts the two switches for
    /// HEVC and HDR. It saves nothing, since it may carry a tick this build cannot store, and the
    /// sentence above it is true though nobody changed the settings.
    #[tokio::test]
    async fn a_quality_form_drawn_before_an_update_is_told_of_the_update() {
        let f = fixture().await;
        let stored = f.stored().await.quality;
        // As that build hashed it.
        let drawn = fingerprint_of(&serde_json::to_string(&stored).unwrap());
        let (_, page) = f.get("/ui/settings").await;
        let form = sent_by(&page, "/ui/settings/quality");
        let form = with_value(&form, "quality_drawn", &drawn);
        let resp = f.post("/ui/settings/quality", &form).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_text(resp).await;
        assert!(body.contains(STALE_FORM), "{body}");
        assert!(STALE_FORM.contains("or DMM was updated"), "{STALE_FORM}");
        assert_eq!(f.stored().await.quality, stored);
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
            ("stall_timeout_secs", STALL_TIMEOUT_SENTENCE),
            ("episode_file_names", EPISODE_NAMES_SENTENCE),
            ("upgrade_interval_secs", UPGRADE_ENGINE_SENTENCE),
            ("dedup_remove_duplicates", DEDUP_SENTENCE),
        ] {
            let field_block = block(&body, field);
            assert!(field_block.contains(sentence), "{field}: {field_block}");
            assert!(
                control(&body, field).contains(&format!("{field}-hint")),
                "{field}: the sentence describes the field"
            );
        }
        // A change of either language reaches the copies the library already has, a day later,
        // through the removal of duplicates and the upgrade engine. Each says so, besides what it
        // does to a copy being checked.
        for sentence in [AUDIO_SENTENCE, SUBTITLE_SENTENCE] {
            assert!(
                sentence.contains("removed as a duplicate")
                    && sentence.contains("upgrade engine")
                    && sentence.contains("the library already has")
                    && sentence.contains("still being checked"),
                "{sentence}"
            );
        }
        // With removing duplicates off, a second copy of the same release still goes.
        assert!(DEDUP_SENTENCE.contains("same release"), "{DEDUP_SENTENCE}");
        // The original naming keeps a file's own name except for an episode file a person
        // corrected to an episode its name does not give, which is served under the name DMM
        // writes.
        assert!(
            block(&body, "episode_file_names").contains(
                "and original keeps the file's own name, except an episode file someone \
                 corrected to an episode its name does not give, which gets the canonical name."
            ),
            "{}",
            block(&body, "episode_file_names")
        );
        // The dead fetch timeout says what happens when it passes, and when no release is fetched
        // in its place.
        assert!(
            block(&body, "acquire_dead_timeout_secs").contains(
                "the copy is deleted, and another release is fetched in its place unless the \
                 title is leaving the library or first-start setup is not finished"
            ),
            "{}",
            block(&body, "acquire_dead_timeout_secs")
        );
        // The stall timeout times a copy of which nothing arrives, leaves a slow one alone, and
        // names both cases in which no release is fetched and both in which the copy stays. Like
        // the other fields that can delete, it says that a change can bring a deletion forward
        // and that a copy added at the debrid service can be deleted too (rule 10).
        assert!(
            block(&body, "stall_timeout_secs").contains(
                "A change can bring a deletion forward. The stall timeout is how long a copy may \
                 go with nothing of it arriving at the debrid service. A copy that is still arriving, however \
                 slowly, is left alone. When the time passes, the copy is deleted and another \
                 release is fetched in its place. A copy added at the debrid service can be \
                 deleted too. Shortening it brings forward the deletion of every copy of which \
                 nothing is arriving. No other release is fetched for a title that is leaving the library, or \
                 before first-start setup is finished. A copy stays when its title's details are \
                 incomplete, and a copy that was ready to watch stays until first-start setup is \
                 finished."
            ),
            "{}",
            block(&body, "stall_timeout_secs")
        );
        assert_page_wording(&body);
    }

    /// Rules 14 and 29 of the unread-files design: each language field says that a change reaches
    /// the copies the library already has, a day later, and what it does to a copy still being
    /// checked. The 20 copies of a run count every replacement (rule 28 of the points design).
    #[tokio::test]
    async fn the_language_fields_say_a_change_reaches_the_copies_the_library_has() {
        let f = fixture().await;
        let (_, body) = f.get("/ui/settings").await;
        for (field, sentence) in [
            (
                "audio_language",
                "A change also applies to the copies the library already has, a day after you \
                 make it. Until then no copy is replaced or removed as a duplicate, so you can \
                 put it back. After that, the upgrade engine replaces the copies whose sound is \
                 not in the new language. It replaces at most 20 copies a run, whatever the \
                 reason. Each copy still being checked is checked against the new language at \
                 once, and one that fails is deleted.",
            ),
            (
                "subtitle_language",
                "A change also applies to the copies the library already has, a day after you \
                 make it. Until then no copy is replaced or removed as a duplicate, so you can \
                 put it back. After that, the upgrade engine replaces the copies without \
                 subtitles in the new language when it finds a release that has them, with as many \
                 points and no worse a source. It replaces at most 20 copies a run, whatever the \
                 reason. Each copy still being checked is checked against the new language at \
                 once, and one that fails is deleted.",
            ),
        ] {
            let field_block = block(&body, field);
            assert!(field_block.contains(sentence), "{field}: {field_block}");
        }
    }

    /// The page wording: "the library", never "torrent", "debrid" or "cached". The page may name
    /// the debrid service, so Real-Debrid's name, "debrid service", its value in the record, and
    /// the debrid service form's route and the heading id made from it, are the only places
    /// "debrid" appears. What a person reads keeps to the words of every page
    /// ([`crate::ui::html::wording`]).
    pub(super) fn assert_page_wording(body: &str) {
        let lower = body
            .replace("Real-Debrid", "")
            .replace(r#"value="realdebrid""#, "")
            .replace(r#"action="/ui/settings/debrid""#, "")
            .replace(r#""debrid-heading""#, "")
            .to_ascii_lowercase()
            .replace("debrid service", "");
        for word in ["torrent", "debrid", "cached"] {
            assert!(!lower.contains(word), "{word}: {body}");
        }
        use crate::ui::html::wording::{assert_wording_naming, SETTINGS_NAMES};
        assert_wording_naming(body, SETTINGS_NAMES);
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
            .post_as_drawn(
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
            .post_as_drawn(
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
            .post_as_drawn(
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
        use DeletingSwitch::{RemoveDuplicates, UpgradeEngine};
        let on = record().upgrades;
        let mut on = on;
        on.upgrade_interval_secs = 86_400;
        on.dedup_remove_duplicates = true;
        assert!(ticks_to_draw(&on, &[]).is_empty());
        let named = [FieldError {
            field: tick_name(RemoveDuplicates),
            message: TICK_NEEDED.to_string(),
        }];
        assert_eq!(ticks_to_draw(&on, &named), vec![RemoveDuplicates]);
        let mut off = on.clone();
        off.upgrade_interval_secs = 0;
        assert_eq!(ticks_to_draw(&off, &[]), vec![UpgradeEngine]);
        assert_eq!(
            ticks_to_draw(&off, &named),
            vec![UpgradeEngine, RemoveDuplicates]
        );
        let out = group_fields(
            Group::Upgrades,
            &|_| None,
            &named,
            &ticks_to_draw(&on, &named),
            &|_| false,
            Place::Page,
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
                &["max_resolution", "audio_language", "subtitle_language"][..],
            ),
            (
                Group::Points,
                &[
                    "points_p2160",
                    "never_p2160",
                    "points_dolby_vision_only",
                    "never_dolby_vision_only",
                    "points_step",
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
            let out = group_fields(group, &values, &[], &[], &|_| false, Place::Page).into_string();
            assert!(!out.contains("<form") && !out.contains("<button"), "{out}");
            // One block, of the class the field rules hang off (finding 22).
            assert!(
                out.starts_with(r#"<div class="setting-fields">"#) && out.ends_with("</div>"),
                "{out}"
            );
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
            Place::Page,
        )
        .into_string();
        assert!(
            out.contains(r#"name="dedup_remove_duplicates_read""#),
            "{out}"
        );
        assert!(!out.contains("upgrade_engine_read"), "{out}");
    }

    /// Decision 3 of Task 10: drawn for setup, the three fields whose sentences speak of a
    /// confirmation or of signing in say what setup does instead, and every other field keeps the
    /// page's sentences.
    #[test]
    fn group_fields_in_setup_say_what_setup_does_with_another_account_or_server() {
        let draw = |group, place| {
            group_fields(group, &|_| None, &[], &[], &|_| false, place).into_string()
        };
        for (group, field, page, setup) in [
            (Group::Debrid, "token", TOKEN_HINT, SETUP_TOKEN_HINT),
            (
                Group::Jellyfin,
                "jellyfin_url",
                JELLYFIN_URL_HINT,
                SETUP_JELLYFIN_URL_HINT,
            ),
            (
                Group::Jellyfin,
                "jellyfin_clear",
                JELLYFIN_CLEAR_HINT,
                SETUP_JELLYFIN_CLEAR_HINT,
            ),
            (
                Group::Quality,
                "max_resolution",
                RESOLUTION_SENTENCE,
                "so they stay until a release within the limit scores enough more. To have them \
                 replaced, set their resolution to Never under the points on the Settings page, \
                 after setup.",
            ),
        ] {
            let on_page = draw(group, Place::Page);
            let in_setup = draw(group, Place::Setup);
            assert!(block(&on_page, field).contains(page), "{on_page}");
            assert!(block(&in_setup, field).contains(setup), "{in_setup}");
            assert!(!in_setup.contains(page), "{in_setup}");
            assert!(!in_setup.contains("confirm"), "{in_setup}");
        }
        assert!(draw(Group::Debrid, Place::Setup).contains(ADDON_HINT));
        assert_eq!(
            draw(Group::Upgrades, Place::Setup),
            draw(Group::Upgrades, Place::Page)
        );
        // The token's sentence in setup, in its words.
        assert!(block(&draw(Group::Debrid, Place::Setup), "token").contains(
            "Leave it empty to keep the token that is set. A token for another account, or for \
             the other debrid service, is saved at once: the library is then read from that \
             account, and the choices made on the existing library step are made again."
        ));
    }

    /// `form`, a sent form, with the field `name` set to `value`.
    fn with_value(form: &str, name: &str, value: &str) -> String {
        let mut sent = form_urlencoded::Serializer::new(String::new());
        for (n, v) in form_urlencoded::parse(form.as_bytes()) {
            sent.append_pair(&n, if n == name { value } else { &v });
        }
        sent.finish()
    }

    /// `form`, a sent form, without the field `name`.
    pub(super) fn without(form: &str, name: &str) -> String {
        let mut sent = form_urlencoded::Serializer::new(String::new());
        for (n, v) in form_urlencoded::parse(form.as_bytes()).filter(|(n, _)| n != name) {
            sent.append_pair(&n, &v);
        }
        sent.finish()
    }

    /// R2 of the residual review: a value group's form that carries no fingerprint, as one built by
    /// hand or left open from a build before the fingerprint, is refused as a form drawn before
    /// another save of its group is. Nothing is saved, the page answers 409 with its own sentence
    /// ([`UNMARKED_FORM`]), and the group is drawn as it is now with its fingerprint, so the page's
    /// own form sent again goes through. A fingerprint sent empty is refused the same way.
    #[tokio::test]
    async fn a_form_with_no_fingerprint_saves_nothing() {
        let f = fixture().await;
        for (group, field, value, fingerprint_sent) in [
            ("library", "removal_delay_secs", "60", None),
            ("quality", "max_resolution", "720p", None),
            ("points", "points_step", "45", None),
            ("advanced", "scan_interval_secs", "120", Some("")),
        ] {
            let action = format!("/ui/settings/{group}");
            let name = format!("{group}_drawn");
            let (_, page) = f.get("/ui/settings").await;
            let drawn = with_value(&sent_by(&page, &action), field, value);
            let sent = match fingerprint_sent {
                None => without(&drawn, &name),
                Some(sent) => with_value(&drawn, &name, sent),
            };
            let carried = form_urlencoded::parse(sent.as_bytes())
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.into_owned());
            assert_eq!(carried.as_deref(), fingerprint_sent, "{sent}");
            let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
            let config = f.app.config.get();

            let (resp, logs) =
                crate::test_log::capture_async(tracing::Level::INFO, f.post(&action, &sent)).await;

            assert_eq!(resp.status(), StatusCode::CONFLICT, "{group}");
            let body = body_text(resp).await;
            // M5 of round 1: the page and the log say the form carried no fingerprint, not that
            // the settings changed after it was drawn.
            assert!(body.contains(UNMARKED_FORM), "{group}: {body}");
            assert!(!body.contains(STALE_FORM), "{group}: {body}");
            assert!(
                logs.contains(&format!("sent a {group} form that carried no fingerprint")),
                "{group}: {logs}"
            );
            assert!(
                !logs.contains("drawn before another save"),
                "{group}: {logs}"
            );
            assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before, "{group}");
            assert!(Arc::ptr_eq(&f.app.config.get(), &config), "{group}");
            let stored = f.stored().await;
            let now = Group::from_slug(group)
                .and_then(|g| fingerprint(g, &stored))
                .unwrap();
            let again = sent_by(&body, &action);
            assert!(
                again.contains(&format!("{name}={now}")),
                "{group}: the group is drawn with its fingerprint: {again}"
            );

            let resp = f.post(&action, &with_value(&again, field, value)).await;
            assert_eq!(location(&resp), format!("/ui/settings?saved={group}"));
            assert_eq!(stored_values(&f.stored().await)[field], value, "{group}");
        }
    }

    /// B-M7 of the final review: each value group's form carries the fingerprint of the group as
    /// it was drawn. A library form and a quality form drawn before another save of their group
    /// (from another tab) are refused with 409 and save nothing, and the page draws the group as it
    /// is now under the sentence that says so. A form drawn after the other save goes through, and
    /// a save of one group leaves another group's form good: a quality form drawn before a library
    /// save and sent after it is saved, so the fingerprint is the group's and not the record's.
    #[tokio::test]
    async fn a_form_drawn_before_another_save_of_its_group_saves_nothing() {
        let f = fixture().await;
        let (_, page) = f.get("/ui/settings").await;
        for (group, field, stale_value, other_value) in [
            ("library", "removal_delay_secs", "60", "120"),
            ("quality", "max_resolution", "720p", "2160p"),
            ("points", "points_step", "45", "50"),
        ] {
            let action = format!("/ui/settings/{group}");
            let saved = format!("/ui/settings?saved={group}");
            let drawn = sent_by(&page, &action);
            assert!(drawn.contains(&format!("{group}_drawn=")), "{drawn}");
            let (_, fresh) = f.get("/ui/settings").await;
            let other = with_value(&sent_by(&fresh, &action), field, other_value);
            assert_eq!(location(&f.post(&action, &other).await), saved);
            let between = f.store.raw_ui_setting_row(SETTINGS_KEY);
            let config = f.app.config.get();

            let resp = f
                .post(&action, &with_value(&drawn, field, stale_value))
                .await;

            assert_eq!(resp.status(), StatusCode::CONFLICT, "{group}");
            let body = body_text(resp).await;
            assert!(body.contains(STALE_FORM), "{body}");
            assert!(
                sent_by(&body, &action).contains(&format!("{field}={other_value}")),
                "the group as it is now: {body}"
            );
            assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), between, "{group}");
            assert!(Arc::ptr_eq(&f.app.config.get(), &config), "{group}");

            let after = with_value(&sent_by(&body, &action), field, stale_value);
            assert_eq!(location(&f.post(&action, &after).await), saved);
            assert!(
                stored_values(&f.stored().await)[field] == stale_value,
                "{group}: the form drawn after the other save went through"
            );
        }

        // R8 of the residual review: a form of one group, drawn before a save of another group
        // and sent after it, is saved.
        let f = fixture().await;
        let (_, page) = f.get("/ui/settings").await;
        let library = with_value(
            &sent_by(&page, "/ui/settings/library"),
            "removal_delay_secs",
            "120",
        );
        let resp = f.post("/ui/settings/library", &library).await;
        assert_eq!(location(&resp), "/ui/settings?saved=library");
        let quality = with_value(
            &sent_by(&page, "/ui/settings/quality"),
            "max_resolution",
            "720p",
        );
        let resp = f.post("/ui/settings/quality", &quality).await;
        assert_eq!(location(&resp), "/ui/settings?saved=quality");
        let stored = f.stored().await;
        assert_eq!(stored.quality.max_resolution, "720p");
        assert_eq!(
            stored.library.removal_delay_secs, 120,
            "the library save is kept"
        );
    }

    /// A2-I1 of the final review: a group form's POST that the browser drops while the record's
    /// write commits leaves the page and the service the same. Once the commit ends, the page
    /// shows the removal of duplicates off and the running configuration has it off, so the page
    /// never shows a switch that deletes as off while the service goes on deleting.
    #[tokio::test]
    async fn a_group_save_dropped_during_its_commit_leaves_the_page_and_the_service_the_same() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let f = fixture_on(store, &record()).await;
        // The service runs on the stored record, whose removal of duplicates is on.
        f.app.config.set(record().to_config(&f.app.env));
        assert!(f.app.config.get().dedup_remove_duplicates);
        let interval = record().upgrades.upgrade_interval_secs.to_string();
        let (_, body) = f.get("/ui/settings").await;
        let mut form = sent_by(&body, "/ui/settings/upgrades");
        form = form.replace("&dedup_remove_duplicates=on", "");
        assert!(
            form.contains(&format!("upgrade_interval_secs={interval}")),
            "{form}"
        );

        switch.hold_commits();
        let request = signed(post("/ui/settings/upgrades", &form), &f.token);
        let ui = f.ui.clone();
        let sent = tokio::spawn(async move { ui.handle(request).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !switch.commit_held() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the record's write is committing");
        sent.abort();
        let _ = sent.await;
        switch.release_commits();

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while f.stored().await.upgrades.dedup_remove_duplicates {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the record is saved");
        let (_, body) = f.get("/ui/settings").await;
        assert!(
            !control(&body, "dedup_remove_duplicates").contains(" checked"),
            "the page shows the switch off"
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while f.app.config.get().dedup_remove_duplicates {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the service has the switch off too");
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
            body.contains(
                r#"The settings could not be read. Try again. <a href="/ui/watchlist">Go to your watchlist.</a>"#
            ),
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

    /// Rule 36 and decision 8: the page says how far a move to another account has got, how many
    /// releases were brought over, how many given up and how many still wait. A finished move's line
    /// stays, with a button that dismisses it, until an admin does, and then the page says nothing
    /// of it. Drawing the page writes nothing.
    #[tokio::test]
    async fn the_page_says_how_far_a_move_has_got_until_a_finished_one_is_dismissed() {
        use crate::account_move::{save_state, MoveItem, MoveState, MOVE_KEY};
        let f = fixture().await;
        let (_, body) = f.get("/ui/settings").await;
        assert!(!body.contains(r#"id="move""#), "{body}");

        let running = MoveState {
            waiting: vec![MoveItem {
                hash: "aaaa".into(),
                ..MoveItem::default()
            }],
            brought_over: 3,
            given_up: 1,
        };
        save_state(&f.store, &running).await.unwrap();
        let (_, body) = f.get("/ui/settings").await;
        assert!(
            body.contains(
                "The library is moving to the new account: 3 brought over, 1 given up and 1 \
                 still waiting."
            ),
            "{body}"
        );
        assert!(
            !body.contains(MOVE_SEEN),
            "a move still running has no dismiss button"
        );
        let resp = f.post(MOVE_SEEN, "").await;
        assert_eq!(location(&resp), "/ui/settings");
        assert!(f.get("/ui/settings").await.1.contains("1 still waiting"));

        let finished = MoveState {
            brought_over: 4,
            given_up: 1,
            ..MoveState::default()
        };
        save_state(&f.store, &finished).await.unwrap();
        let stored = f.store.raw_ui_setting_row(MOVE_KEY);
        let (_, body) = f.get("/ui/settings").await;
        assert!(
            body.contains(
                "The library has moved to the new account: 4 brought over and 1 given up. A \
                 listed title whose release was given up is searched for as any title the \
                 library lacks."
            ),
            "{body}"
        );
        // Its form keeps a section's space from the box below it (finding 41 of the follow-up).
        assert!(
            body.contains(&format!(
                r#"<form class="dismiss" method="post" action="{MOVE_SEEN}">"#
            )),
            "{body}"
        );
        assert_page_wording(&body);
        assert_eq!(
            f.store.raw_ui_setting_row(MOVE_KEY),
            stored,
            "a GET writes nothing"
        );

        let resp = f.post(MOVE_SEEN, "").await;
        assert_eq!(location(&resp), "/ui/settings");
        let (_, body) = f.get("/ui/settings").await;
        assert!(!body.contains(r#"id="move""#), "{body}");
    }

    /// Rule 43: a move leaves no copy in the old account, so its line counts none. A state stored
    /// by an earlier build, with such a count, reads without it: a move still running gives its
    /// three counts alone, and a finished move whose only count was of copies left behind draws no
    /// line.
    #[tokio::test]
    async fn the_move_shows_no_count_of_copies_left_behind() {
        use crate::account_move::MOVE_KEY;
        let f = fixture().await;
        let running = r#"{"waiting":[{"hash":"aaaa"}],"brought_over":3,"given_up":1,
            "several_films_left":2}"#;
        f.store
            .set_ui_setting(MOVE_KEY, running.to_string())
            .await
            .unwrap();
        let (_, body) = f.get("/ui/settings").await;
        assert!(
            body.contains(
                "The library is moving to the new account: 3 brought over, 1 given up and 1 \
                 still waiting.</p>"
            ),
            "{body}"
        );
        assert!(!body.contains("not brought over"), "{body}");
        assert!(!body.contains("several films"), "{body}");

        f.store
            .set_ui_setting(MOVE_KEY, r#"{"several_films_left":2}"#.to_string())
            .await
            .unwrap();
        let (_, body) = f.get("/ui/settings").await;
        assert!(!body.contains(r#"id="move""#), "{body}");
    }

    // ── the connections ──────────────────────────────────────────────────────

    use crate::test_loopback::{routes, serve_fn, Loopback, Reply};

    /// The tokens the fake provider takes, each with the id of the account it belongs to. `tb`
    /// is the test app's own token, and `tok-rd-same` reads the same id at the other provider.
    const ACCOUNTS: [(&str, u64); 5] = [
        ("tb", 7_340_001),
        ("tok-same", 7_340_001),
        ("tok-other", 7_340_002),
        ("tok-rd", 7_340_003),
        ("tok-rd-same", 7_340_001),
    ];

    /// What the fake provider answers `req`, for either provider, on one loopback server: the
    /// account read by the token it carries ([`ACCOUNTS`], any other refused with a 401), and a
    /// listing of the copies `listed`.
    pub(super) fn fake_provider(req: &str, listed: &[&str]) -> Reply {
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
    pub(super) struct Fakes {
        pub(super) provider: Loopback,
        pub(super) tmdb: routes::Server,
    }

    impl Fakes {
        /// The fakes, with a listing of no copy, and the fixture's connections sent to them.
        pub(super) async fn start(f: &Fixture) -> Fakes {
            Fakes::listing(f, &[]).await
        }

        /// The fakes, with a listing of `listed`.
        pub(super) async fn listing(f: &Fixture, listed: &'static [&'static str]) -> Fakes {
            let provider = serve_fn(move |req| fake_provider(req, listed)).await;
            Fakes::with_provider(f, provider).await
        }

        /// The fakes, with `provider` as the provider.
        pub(super) async fn with_provider(f: &Fixture, provider: Loopback) -> Fakes {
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
}
