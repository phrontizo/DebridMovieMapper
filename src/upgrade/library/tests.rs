use super::*;
use crate::acquire::FoundFor;
use crate::languages::fixtures::{in_english, keep, reading};
use crate::provider::{DebridProvider, MockProvider};
use crate::rd_client::{Torrent, TorrentFile, TorrentInfo};
use crate::scraper::MockScraper;
use crate::store::SelectionEntry;
use crate::upgrade::episodes::upgrade_show_episodes_and_packs;
use crate::upgrade::pass::run_upgrade_once;
use crate::upgrade::staging::stage_and_verify;
use crate::upgrade::swap::judge_the_swap;
use crate::upgrade::test_support::*;
use crate::vfs::MediaMetadata;
use std::sync::Arc;
use std::time::Duration;

const ONTO_HNEW: Asked<'static> = Asked::AtTheSwap {
    staged: "hnew",
    adopted: &[],
};

// ── what the sound of a file says of the copy a swap replaces ─────────────────────────────

/// Rules 15 and 18 at the swap: the copy it replaces goes only when a copy left may take its
/// place. Before staging nothing is asked of the sound, so the visit goes on.
#[tokio::test]
async fn a_swap_deletes_only_a_copy_the_new_one_may_replace() {
    let unstated = || reading(&["?"], &["eng"]);
    let no_subtitles = || reading(&["eng"], &[]);
    for (old, new, goes) in [
        (Some(russian()), english(), true),
        (Some(russian()), no_subtitles(), false),
        (Some(russian()), russian(), false),
        (Some(english()), english(), true),
        (Some(english()), unstated(), false),
        (Some(unstated()), unstated(), true),
        (Some(english()), no_subtitles(), false),
        (Some(no_subtitles()), no_subtitles(), true),
        (None, english(), true),
    ] {
        let case = format!("{old:?} for {new:?}");
        let (_, app) = film_just_swapped(old, new).await;
        let both = ["hold", "hnew"];
        let pruned = pruned_of(&app, &FILM, &["hold"], &both, ONTO_HNEW).await;
        assert_eq!(pruned == ["hold"], goes, "{case}");
        let before = pruned_of(&app, &FILM, &["hold"], &both, Asked::BeforeStaging).await;
        assert_eq!(before, ["hold"], "{case}");
    }
}

/// Ruling AJ at the swap: `hold`, added by hand, was read with the wrong sound. Its slot has
/// moved, but the swap deletes it only once its reading is a day old. A copy DMM fetched is not
/// held back.
#[tokio::test]
async fn a_swap_deletes_a_dub_added_by_hand_only_a_day_after_its_read() {
    let day = crate::languages::SETTLE_SECS;
    for (origin, ago, goes) in [
        (Origin::AddedDirectly, 60, false),
        (Origin::AddedDirectly, day - 60, false),
        (Origin::AddedDirectly, day + 60, true),
        (Origin::Fetched, 60, true),
    ] {
        let case = format!("{origin:?} read {ago} s ago");
        let (store, app) = film_just_swapped(None, english()).await;
        let tracks = russian().tracks;
        let at = now_secs() - ago;
        store
            .put_reading("hold".into(), "old.mkv".into(), 1, tracks.into(), at)
            .await
            .unwrap();
        store
            .update_torrent("hold".into(), move |rec| {
                rec.origin = origin;
                true
            })
            .await
            .unwrap();
        let both = ["hold", "hnew"];
        let pruned = pruned_of(&app, &FILM, &["hold"], &both, ONTO_HNEW).await;
        assert_eq!(pruned == ["hold"], goes, "{case}: {pruned:?}");
    }
}

/// Ruling W: the staged copy, a 720p one that states no language, may not take the place of the
/// 1080p `hold`, which states English. Another copy left lets `hold` go only when it also
/// serves the film at least as well, as dedup compares them: a worse copy never does, whether it
/// was checked or cannot be, nor one tagged only as a dub.
#[tokio::test]
async fn a_worse_copy_left_lets_a_swap_delete_no_copy() {
    use crate::torrents::fixtures::{added_directly, film};
    for (path, resolution, name, goes) in [
        ("third.mkv", 1080, "Inception.2010", true),
        ("third.mkv", 480, "Inception.2010", false),
        ("third.mkv", 720, "Inception.2010", false),
        ("third.avi", 480, "Inception.2010", false),
        // An AVI is never as good as a checked file of its quality.
        ("third.avi", 1080, "Inception.2010", false),
        ("third.avi", 2160, "Inception.2010", true),
        ("third.avi", 2160, "Inception.2010.RUS", false),
    ] {
        let case = format!("{path} {resolution} {name}");
        let (store, app) = film_just_swapped(Some(english()), reading(&["?"], &["eng"])).await;
        allow_2160p(&app);
        let title = in_english(film(27205, "Inception", "2010"));
        let third = added_directly(vec![title], vec![film_file_at(path, resolution)]);
        store.put_torrent("third".into(), third).await.unwrap();
        if path == "third.mkv" {
            let read = english().tracks.into();
            store
                .put_reading("third".into(), path.into(), 1, read, 1)
                .await
                .unwrap();
        }
        let info = TorrentInfo {
            filename: name.into(),
            ..listed_files("tthird", "third", &[path])
        };
        store
            .put_infos(vec![(info.id.clone(), info)])
            .await
            .unwrap();
        let here = ["hold", "hnew", "third"];
        let pruned = pruned_of(&app, &FILM, &["hold"], &here, ONTO_HNEW).await;
        assert_eq!(pruned == ["hold"], goes, "{case}");
    }
}

/// Another copy that stays and serves the film as well counts beside the staged one, while it
/// is in the account and settled.
#[tokio::test]
async fn a_swap_deletes_a_copy_another_copy_left_serves_as_well() {
    use crate::torrents::fixtures::{added_directly, film};
    let (store, app) = film_just_swapped(Some(english()), reading(&["?"], &["eng"])).await;
    let title = in_english(film(27205, "Inception", "2010"));
    let third = added_directly(vec![title], vec![film_file_at("third.mkv", 1080)]);
    store
        .put_torrent("third".into(), third.clone())
        .await
        .unwrap();
    let tracks = english().tracks;
    store
        .put_reading("third".into(), "third.mkv".into(), 1, tracks.into(), 1)
        .await
        .unwrap();
    let here = ["hold", "hnew", "third"];
    let pruned = pruned_of(&app, &FILM, &["hold"], &here, ONTO_HNEW).await;
    assert_eq!(pruned, ["hold"]);
    let gone = ["hold", "hnew"];
    assert!(pruned_of(&app, &FILM, &["hold"], &gone, ONTO_HNEW)
        .await
        .is_empty());
    // Replaced by the same swap, it is on its way out too.
    let replaced = ["hold", "third"];
    assert!(pruned_of(&app, &FILM, &replaced, &here, ONTO_HNEW)
        .await
        .is_empty());
    let pending = TorrentRecord {
        status: OwnedStatus::Pending,
        ..third
    };
    store.put_torrent("third".into(), pending).await.unwrap();
    assert!(pruned_of(&app, &FILM, &["hold"], &here, ONTO_HNEW)
        .await
        .is_empty());
}

/// Rule 34: a torrent that holds a kept file stays, and a visit counts it as staying before it
/// stages a candidate. One whose keeps cannot be read stays too.
#[tokio::test]
async fn a_swap_never_deletes_the_torrent_of_a_kept_file() {
    let (store, app) = film_just_swapped(Some(russian()), english()).await;
    let slot = movie_slot(27205);
    let both = ["hold", "hnew"];
    for (ended, stays) in [(false, true), (true, false)] {
        let ended_for: Vec<&str> = if ended { vec![&slot] } else { vec![] };
        let row = ("old.mkv".to_string(), keep(&ended_for));
        store.keep_files("hold".into(), vec![row]).await.unwrap();
        for asked in [ONTO_HNEW, Asked::BeforeStaging] {
            let pruned = pruned_of(&app, &FILM, &["hold"], &both, asked).await;
            assert_eq!(pruned.is_empty(), stays, "{asked:?}");
        }
    }
    store.make_json_table_unreadable("kept_files");
    for asked in [ONTO_HNEW, Asked::BeforeStaging] {
        let pruned = pruned_of(&app, &FILM, &["hold"], &both, asked).await;
        assert!(pruned.is_empty(), "{asked:?}");
    }
}

/// A pack the swap replaces stays while the files of the new one that would serve its checked
/// episodes are unread, before and after the scan has placed them.
#[tokio::test]
async fn a_swap_onto_an_unread_pack_deletes_no_checked_one() {
    use crate::torrents::fixtures::{added_directly, episode_file, fetched, show};
    let title = in_english(show(7, "A Show", "2020"));
    let files = |dir: &str| {
        [1, 2]
            .map(|e| episode_file(&format!("{dir}/S01E0{e}.mkv"), 1, 7, &[(1, e)]))
            .to_vec()
    };
    let show = (MediaType::Show, 7);
    for placed in [false, true] {
        let store = mem_store().await;
        let hold = added_directly(vec![title.clone()], files("old"));
        store.put_torrent("hold".into(), hold).await.unwrap();
        let staged = fetched(&title, vec![title.clone()], files("new"));
        let staged = TorrentRecord {
            files: if placed {
                staged.files.clone()
            } else {
                crate::torrents::Files::Unread {
                    episodes: vec![(1, 1), (1, 2)],
                    quality: None,
                }
            },
            ..staged
        };
        store.put_torrent("hnew".into(), staged).await.unwrap();
        for e in [1, 2] {
            let entry = SelectionEntry {
                hash: "hnew".into(),
                file_path: format!("new/S01E0{e}.mkv"),
            };
            let slot = crate::store::episode_slot(7, 1, e);
            store.put_selection(slot, entry).await.unwrap();
        }
        let app = app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider::default()),
            store.clone(),
        );
        let read = async |hash: &str, path: &str| {
            store
                .put_reading(hash.into(), path.into(), 1, english().tracks.into(), 1)
                .await
                .unwrap();
        };
        read("hold", "old/S01E01.mkv").await;
        read("hold", "old/S01E02.mkv").await;
        read("hnew", "new/S01E01.mkv").await;
        let both = ["hold", "hnew"];
        let pruned = pruned_of(&app, &show, &["hold"], &both, ONTO_HNEW).await;
        assert!(pruned.is_empty(), "{placed}");
        read("hnew", "new/S01E02.mkv").await;
        let pruned = pruned_of(&app, &show, &["hold"], &both, ONTO_HNEW).await;
        assert_eq!(pruned, ["hold"], "{placed}");
    }
}

/// Ruling 29, as dedup weighs copies: a copy that stays after the swap and is read as wrong or
/// unchecked holds nothing against the new one, since dedup would not remove the new one for it.
#[tokio::test]
async fn a_staying_copy_that_did_not_pass_holds_nothing_against_a_new_one() {
    use crate::torrents::fixtures::{added_directly, film, unplaced};
    for (read, holds) in [
        (Some(english()), true),
        (None, true),
        (Some(russian()), false),
        (Some(reading(&["eng"], &[])), false),
    ] {
        let (store, app) = film_just_swapped(read.clone(), english()).await;
        // A file DMM could not place keeps the torrent whatever replaces its film.
        let title = in_english(film(27205, "Inception", "2010"));
        let files = vec![film_file_at("old.mkv", 1080), unplaced("Other.mkv", 1)];
        store
            .put_torrent("hold".into(), added_directly(vec![title], files))
            .await
            .unwrap();
        let listed = listed_files("thold", "hold", &["old.mkv", "Other.mkv"]);
        let infos = vec![("thold".to_string(), listed)];
        store.put_infos(infos).await.unwrap();
        let pass = UpgradePass::new(&app);
        pass.listing.set(listing_of(&["hold"])).unwrap();
        let foreseen = foresee(&pass, &FILM, Replacing::Film, Taking::Every).await;
        let worse = release::parse(&web_1080_candidate());
        let lasts = foreseen.lasts(&worse, &["hold".to_string()]).await;
        assert_eq!(!lasts, holds, "{read:?}");
    }
}

/// A release DMM read before is foreseen with the resolution of its image, whatever its name and that
/// of the file the search result names say. So a 2160p one named 1080p lasts beside a 1080p copy that
/// stays, and a 1080p one named 2160p does not.
#[tokio::test]
async fn a_release_read_before_is_foreseen_by_the_size_of_its_image() {
    use crate::points::Resolution::{P1080, P2160};
    use crate::torrents::fixtures::{added_directly, film, unplaced};
    let (store, app) = film_just_swapped(Some(english()), english()).await;
    let title = in_english(film(27205, "Inception", "2010"));
    let files = vec![film_file_at("old.mkv", 1080), unplaced("Other.mkv", 1)];
    store
        .put_torrent("hold".into(), added_directly(vec![title], files))
        .await
        .unwrap();
    let listed = listed_files("thold", "hold", &["old.mkv", "Other.mkv"]);
    let infos = vec![("thold".to_string(), listed)];
    store.put_infos(infos).await.unwrap();
    let mut config = (*app.config.get()).clone();
    let limit = crate::config::MaxResolution::P2160;
    config.acquisition.prefs.points.turn_limit(limit);
    app.config.set(config);
    let pass = UpgradePass::new(&app);
    pass.listing.set(listing_of(&["hold"])).unwrap();
    let foreseen = foresee(&pass, &FILM, Replacing::Film, Taking::Every).await;
    for (named, image, lasts) in [
        (1080, None, false),
        (1080, Some(P2160), true),
        (2160, None, true),
        (2160, Some(P1080), false),
    ] {
        for file_name in [None, Some(format!("Inception.2010.{named}p.WEB-DL.mkv"))] {
            let mut cand = release::parse(&web_1080_candidate());
            cand.resolution = Some(named);
            cand.file_name = file_name;
            cand.read = image.map(|image| QualitySummary {
                image_resolution: Some(image),
                ..QualitySummary::of(&cand)
            });
            let answer = foreseen.lasts(&cand, &["hold".to_string()]).await;
            assert_eq!(answer, lasts, "{named} {image:?} {:?}", cand.file_name);
        }
    }
}

/// Ruling V for a staged film that lists an extra beside it. The library the swap is judged in
/// knows both files, so it still tells that dedup would delete the new copy for one that stays.
#[tokio::test]
async fn an_extra_beside_a_staged_film_does_not_hide_that_dedup_would_delete_it() {
    use crate::torrents::fixtures::{added_directly, film, unplaced};
    const EXTRA: &str = "Making.Of.mkv";
    for with_an_extra in [false, true] {
        let store = mem_store().await;
        let title = in_english(film(27205, "Inception", "2010"));
        // A file DMM could not place keeps the torrent whatever replaces its film.
        let files = vec![film_file_at("old.mkv", 2160), unplaced("Other.mkv", 1)];
        let hold = added_directly(vec![title], files);
        store.put_torrent("hold".into(), hold).await.unwrap();
        let listed = listed_files("told", "hold", &["old.mkv", "Other.mkv"]);
        let infos = vec![("told".to_string(), listed)];
        store.put_infos(infos).await.unwrap();
        store
            .put_reading(
                "hold".into(),
                "old.mkv".into(),
                1,
                english().tracks.into(),
                1,
            )
            .await
            .unwrap();
        let mut info = remux_info();
        if with_an_extra {
            info.links.push("https://cdn/extra".into());
            info.files.push(TorrentFile {
                id: 1,
                path: EXTRA.into(),
                bytes: 300_000_000,
                selected: 1,
            });
        }
        let provider = Arc::new(staging_mock(vec![hold_torrent()], info));
        let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
        let mut config = (*app.config.get()).clone();
        let limit = crate::config::MaxResolution::P2160;
        config.acquisition.prefs.points.turn_limit(limit);
        app.config.set(config);
        let cand = release::parse(&remux_candidate());
        let pass = UpgradePass::new(&app);
        let req = movie_req();
        let staged = stage_and_verify(&pass, 27205, &req, &cand, &|_| true);
        let staged = staged.await.unwrap();
        let replaced = ["hold".to_string()];
        let asked = Asked::AtTheSwap {
            staged: "hnew",
            adopted: &[],
        };
        let listing = listing_of(&["hold", "hnew"]);
        let config = app.config.get();
        let judged =
            judge_the_swap(&app, &config, &FILM, &replaced, asked, &listing, &staged).await;
        assert!(
            matches!(judged, Ok(None)),
            "with an extra: {with_an_extra}, {:?}",
            judged.map(|pruned| pruned.map(|p| p.len()))
        );
    }
}

/// Rule 14, for the whole of a day: a language set by mistake and put back changes no copy, no
/// slot and no reading.
#[tokio::test]
async fn a_language_changed_and_put_back_within_the_day_changes_nothing() {
    a_setting_put_back_within_the_day_changes_nothing("languages_changed_at").await;
}

/// Rule 27 of the points design: the day after the points changed holds the library still as
/// the day after a language did, whatever would otherwise move or delete a copy in it.
#[tokio::test]
async fn for_a_day_after_the_points_changed_nothing_moves_and_nothing_goes() {
    a_setting_put_back_within_the_day_changes_nothing("points_changed_at").await;
}

/// `key` is the `ui_settings` row that says when the setting changed.
async fn a_setting_put_back_within_the_day_changes_nothing(key: &'static str) {
    use crate::torrents::fixtures::{added_directly, film};
    let store = mem_store().await;
    let title = in_english(film(27205, "Inception", "2010"));
    let copies = [
        ("small", "small.mkv", 720, english()),
        ("big", "big.mkv", 1080, russian()),
    ];
    for (hash, path, resolution, read) in &copies {
        let file = film_file_at(path, *resolution);
        let record = added_directly(vec![title.clone()], vec![file]);
        store.put_torrent(hash.to_string(), record).await.unwrap();
        store
            .put_reading(
                hash.to_string(),
                path.to_string(),
                1,
                read.tracks.clone().into(),
                1,
            )
            .await
            .unwrap();
    }
    let entry = SelectionEntry {
        hash: "small".into(),
        file_path: "small.mkv".into(),
    };
    store
        .put_selection(movie_slot(27205), entry.clone())
        .await
        .unwrap();
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing_of(&["small", "big"]),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
    let read = store.all_readings().await;

    // One tick's dedup and repoint, and the prune of a swap onto `big`, with the sound set to
    // `sound` for `ago` seconds: what was deleted so far, the film's slot, and how many torrents
    // the swap would prune.
    let tick = async |sound: crate::config::AudioReq, ago: u64| {
        let mut config = (*app.config.get()).clone();
        config.acquisition.prefs.audio = sound;
        let at = (now_secs() - ago).to_string();
        store.set_ui_setting(key, at).await.unwrap();
        let infos: Vec<TorrentInfo> = copies
            .iter()
            .map(|(hash, path, _, _)| TorrentInfo {
                id: format!("t{hash}"),
                hash: hash.to_string(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: path.to_string(),
                    bytes: 1,
                    selected: 1,
                }],
                ..Default::default()
            })
            .collect();
        let current: Vec<_> = infos
            .into_iter()
            .map(|info| (info, title.metadata()))
            .collect();
        let hidden = std::collections::HashSet::new();
        let listing = app.provider.get_torrents().await.unwrap();
        crate::tasks::dedup_owned(&app, &config, &listing, &hidden, &current, true).await;
        crate::selection::repoint_to_better_copies(
            &store,
            &app.read_activity,
            Duration::from_secs(300),
            &hidden,
            &crate::tasks::test_support::shown_as_identified(current),
            &config.acquisition.prefs,
        )
        .await;
        let replaced = ["small".to_string()];
        let onto_big = Asked::AtTheSwap {
            staged: "big",
            adopted: &[],
        };
        let pruned = prunable_after_swap(&app, &config, &FILM, &replaced, &listing, onto_big).await;
        let slot = store.get_selection(movie_slot(27205)).await.unwrap();
        (deleted.lock().unwrap().clone(), slot, pruned.len())
    };
    use crate::config::AudioReq;
    let nothing = (Vec::<String>::new(), entry, 0);
    assert_eq!(tick(AudioReq::Lang("ru".into()), 6 * 3600).await, nothing);
    // Put back, which starts the day again.
    assert_eq!(tick(AudioReq::Original, 60).await, nothing);
    assert_eq!(store.all_readings().await, read);
    // Two days on the English copy is the one kept, as before the change.
    let (deletes, slot, _) = tick(AudioReq::Original, 2 * 86_400).await;
    assert_eq!(slot.hash, "small");
    assert_eq!(deletes, ["tbig"]);
    assert_eq!(store.all_readings().await, read);
}

/// A library and the debrid account behind it over several visits: the account lists what a
/// visit added and drops what it deleted.
struct Library {
    holding: Holding,
    app: AppState,
    prober: Arc<SoundAt>,
    added: Arc<std::sync::Mutex<Vec<String>>>,
    /// The file list of every torrent, by hash, which is its id too.
    infos: std::collections::HashMap<String, TorrentInfo>,
}

impl Library {
    /// `holding` held as `hold`, a REMUX copy added directly at `resolution` whose files state
    /// English and serve. A search finds the 1080p releases `finds`, best first, each a hash
    /// with the language its sound states, `?` for none.
    async fn new(holding: Holding, resolution: u16, finds: &[(&str, &str)]) -> Library {
        let store = mem_store().await;
        let files: Vec<_> = holding
            .files(&format!("{resolution}p.REMUX"))
            .into_iter()
            .map(|file| crate::torrents::FileRecord {
                quality: Some(QualitySummary {
                    resolution,
                    ..q1080_remux()
                }),
                ..file
            })
            .collect();
        for (slot, file) in holding.slots().into_iter().zip(&files) {
            let entry = SelectionEntry {
                hash: "hold".into(),
                file_path: file.path.clone(),
            };
            store.put_selection(slot, entry).await.unwrap();
        }
        let listed = |hash: &str, files: &[crate::torrents::FileRecord]| {
            let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
            TorrentInfo {
                links: vec![format!("https://cdn/{hash}"); files.len()],
                ..listed_files(hash, hash, &paths)
            }
        };
        let mut infos = std::collections::HashMap::new();
        infos.insert("hold".to_string(), listed("hold", &files));
        let hold = crate::torrents::fixtures::added_directly(vec![holding.title()], files);
        store.put_torrent("hold".into(), hold).await.unwrap();
        let mut sounds = std::collections::HashMap::new();
        let mut urls = std::collections::HashMap::new();
        for (hash, sound) in finds {
            let files = holding.files("1080p.REMUX");
            let tracks = crate::languages::fixtures::mkv(&[sound], &["eng"]);
            sounds.insert(format!("https://cdn/{hash}"), tracks);
            urls.insert(hash.to_string(), format!("https://cdn/{hash}"));
            infos.insert(hash.to_string(), listed(hash, &files));
        }
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = MockProvider {
            torrents: vec![Torrent {
                id: "hold".into(),
                hash: "hold".into(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            torrent_info_by_id: infos.clone(),
            resolved_url_by_torrent_id: urls,
            lists_what_changed: true,
            added: added.clone(),
            ..Default::default()
        };
        let scraper = Arc::new(MockScraper {
            candidates: finds
                .iter()
                .map(|(hash, _)| holding.release(hash))
                .collect(),
            ..Default::default()
        });
        let prober = Arc::new(SoundAt {
            sounds,
            ..Default::default()
        });
        let app = app_with_prober(scraper, Arc::new(provider), store.clone(), prober.clone());
        crate::languages::fixtures::read_every_file(&store).await;
        let library = Library {
            holding,
            app,
            prober,
            added,
            infos,
        };
        library.scan().await;
        library
    }

    /// An admin picked `hold`.
    async fn hold_is_a_pick(&self) {
        for slot in self.holding.slots() {
            older_pick(&self.app.store, slot, "hold", &[]).await;
        }
    }

    /// The scan's tick once the idle window is over: it caches the file lists, places the files
    /// of what a visit staged, and runs dedup.
    async fn scan(&self) {
        let store = &self.app.store;
        let listing = self.app.provider.get_torrents().await.unwrap();
        let infos: Vec<TorrentInfo> = listing
            .iter()
            .map(|t| self.infos[&t.hash].clone())
            .collect();
        store
            .put_infos(infos.iter().map(|i| (i.id.clone(), i.clone())).collect())
            .await
            .unwrap();
        for t in listing.iter().filter(|t| t.hash != "hold") {
            let placed = crate::torrents::Placed {
                titles: vec![self.holding.title()],
                files: self.holding.files("1080p.REMUX"),
            };
            store.place_unread(t.hash.clone(), placed).await.unwrap();
            store
                .update_torrent(t.hash.clone(), |rec| {
                    rec.added_at = 1;
                    true
                })
                .await
                .unwrap();
        }
        let current: Vec<(TorrentInfo, MediaMetadata)> = infos
            .into_iter()
            .map(|info| {
                let meta = crate::identification::fallback_metadata(&info);
                (info, meta)
            })
            .collect();
        crate::tasks::dedup_owned(
            &self.app,
            &self.app.config.get(),
            &listing,
            &std::collections::HashSet::new(),
            &current,
            true,
        )
        .await;
    }

    /// A visit of the title, then the scan's tick.
    async fn visit(&self) {
        self.pass().await;
        self.scan().await;
    }

    /// A visit of the title.
    async fn pass(&self) {
        if self.holding == Holding::Film {
            run_upgrade_once(&self.app).await;
        } else {
            let hashes = self.holds().await;
            let pass = UpgradePass::new(&self.app);
            upgrade_show_episodes_and_packs(&pass, SHOW_TMDB, &hashes, Duration::ZERO).await;
        }
    }

    fn added(&self) -> Vec<String> {
        self.added.lock().unwrap().clone()
    }

    /// The hashes of the torrents it holds, sorted.
    async fn holds(&self) -> Vec<String> {
        let records = self.app.store.all_torrents().await;
        let mut hashes: Vec<String> = records.into_iter().map(|(hash, _)| hash).collect();
        hashes.sort();
        hashes
    }

    /// The hash its first slot names, `nothing` when it has none.
    async fn serves(&self) -> String {
        let slot = self.holding.slots().remove(0);
        let entry = self.app.store.get_selection(slot).await;
        entry.map_or("nothing".into(), |entry| entry.hash)
    }
}

// ── a swap dedup would undo ───────────────────────────────────────────────────────────────

/// Ruling V: a better copy arrives while a release that would replace one on "Never" is checked.
/// Dedup would delete the new copy for it, and the next visit would stage it again. So the
/// release is dropped before the swap and remembered for a week (ruling 78 of the points plan):
/// within it nothing is staged, though the better copy has gone by then, and after it the
/// release takes the place. It is not blacklisted, since a title with no copy may take it.
#[tokio::test]
async fn a_release_dedup_would_remove_again_is_dropped_before_the_swap_and_remembered() {
    for holding in [Holding::Film, Holding::Episode, Holding::Pack] {
        let case = format!("{holding:?}");
        let episodes = &[E1, E2][..holding.slots().len()];
        let held = |hash: &'static str, quality: QualitySummary| match holding {
            Holding::Film => film_copy_at(hash, SET_FILM, quality, english()),
            _ => {
                let files = episodes.iter().map(|&e| (e, quality.clone(), english()));
                let (_, record, reads) = Shelf::episodes(&files.collect::<Vec<_>>());
                (hash.to_string(), record, reads)
            }
        };
        let copies = [held("hold", q2160_remux()), held("hbetter", q1080_remux())];
        let new = match holding {
            Holding::Film => offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english()),
            Holding::Episode => offer(episode_wanted(E1), "hnew", "1080p.WEB-DL", english()),
            Holding::Pack => pack_offer("hnew", "1080p.WEB-DL", &in_english_pack(episodes)),
        };
        let shelf = Shelf::with_slots(by_name(&copies), vec![new]).await;
        let store = &shelf.app.store;
        for slot in holding.slots() {
            pick(store, slot, "hold", &[]).await;
        }
        store.forget_torrent("hbetter".into()).await.unwrap();
        let better = Box::new(copies[1].1.clone());
        let arrives = Meanwhile::ACopyArrives("hbetter", better);
        shelf.prober.meanwhile(store, arrives);
        shelf.pass().await;
        assert_eq!(shelf.added(), ["hnew"], "{case}");
        assert_eq!(shelf.holds().await, ["hbetter", "hold"], "{case}");
        let (kind, tmdb_id) = holding.kind_and_id();
        let blacklisted = store.is_blacklisted(kind, tmdb_id, "hnew".into()).await;
        assert!(!blacklisted, "{case}");
        let marks = store.try_live_slot_picks().await.unwrap().len();
        assert_eq!(marks, episodes.len(), "{case}: the picks stand");

        store.forget_torrent("hbetter".into()).await.unwrap();
        shelf.deleted.lock().unwrap().push("hbetter".into());
        for (days, times) in [(0, 1), (6, 1), (1, 2)] {
            days_pass_in_memory(&shelf.app, days);
            // Only the release waits, not the search for one.
            for file in copies[0].1.read_files() {
                shelf.searched_ago(&file.path, 7 * DAY).await;
            }
            shelf.pass().await;
            let added = shelf.added();
            assert_eq!(added, vec!["hnew"; times], "{case}, {days} days on");
            let serves = shelf.serves(holding.slots().remove(0)).await;
            assert_eq!(serves, ["hold", "hnew"][times - 1], "{case}");
        }
        assert_eq!(shelf.holds().await, ["hnew"], "{case}");
    }
}

/// The next release is taken in the pass that dropped the one before it. Both are HEVC by their
/// names. The first is read as H.264, which costs 50 points here, so a copy that arrives during
/// its check makes it redundant. The second has more points than that copy.
#[tokio::test]
async fn a_release_dropped_before_its_swap_is_followed_by_the_next_in_the_same_pass() {
    for holding in [Holding::Film, Holding::Episode, Holding::Pack] {
        let case = format!("{holding:?}");
        let episodes = &[E1, E2][..holding.slots().len()];
        let held = |hash: &'static str, quality: QualitySummary| match holding {
            Holding::Film => film_copy_at(hash, SET_FILM, quality, english()),
            _ => {
                let files = episodes.iter().map(|&e| (e, quality.clone(), english()));
                let (_, record, reads) = Shelf::episodes(&files.collect::<Vec<_>>());
                (hash.to_string(), record, reads)
            }
        };
        let copies = [
            held("hold", q2160_remux()),
            held("harrived", hevc(q1080_bluray())),
        ];
        let offers = ["hfirst", "hsecond"].map(|hash| {
            let name = "1080p.BluRay.REMUX";
            match holding {
                Holding::Film => offer(FILM_WANTED, hash, name, english()),
                Holding::Episode => offer(episode_wanted(E1), hash, name, english()),
                Holding::Pack => pack_offer(hash, name, &in_english_pack(episodes)),
            }
        });
        let shelf = Shelf::with_slots(by_name(&copies), offers.into()).await;
        let store = &shelf.app.store;
        store.forget_torrent("harrived".into()).await.unwrap();
        let arrived = Box::new(copies[1].1.clone());
        let arrives = Meanwhile::ACopyArrives("harrived", arrived);
        shelf.prober.meanwhile(store, arrives);
        for index in 0..episodes.len() {
            let url = match holding {
                Holding::Pack => pack_file_url("hfirst", index),
                _ => "https://cdn/hfirst".to_string(),
            };
            let h264 = crate::points::Codec::H264;
            shelf.prober.codecs.lock().unwrap().insert(url, h264);
        }
        shelf
            .change_config(|c| c.acquisition.prefs.points.h264.points = -50)
            .await;
        shelf.pass().await;
        let holds = shelf.holds().await;
        assert_eq!(shelf.added(), ["hfirst", "hsecond"], "{case}: {holds:?}");
        assert_eq!(holds, ["harrived", "hsecond"], "{case}");
        for slot in holding.slots() {
            assert_eq!(shelf.serves(slot).await, "hsecond", "{case}");
        }
    }
}

/// A release dropped so on an earlier pass is skipped, and the next one replaces the copy of a
/// resolution on "Never".
#[tokio::test]
async fn the_release_after_a_dropped_one_is_tried() {
    for holding in [Holding::Film, Holding::Episode, Holding::Pack] {
        let finds = [("hnew", "?"), ("hsaid", "eng")];
        let library = Library::new(holding, 2160, &finds).await;
        library.hold_is_a_pick().await;
        let show = (MediaType::Show, SHOW_TMDB);
        let (title, found_for) = match holding {
            Holding::Film => ((MediaType::Movie, SET_FILM), FoundFor::Film),
            Holding::Episode => (show, FoundFor::Episode(E1)),
            Holding::Pack => (show, FoundFor::PackInPlaceOf("hold".into())),
        };
        let engine = &library.app.engine;
        engine.note_undone_upgrade(&title, found_for, "hnew");
        for visit in 1..=2 {
            library.visit().await;
            let case = format!("{holding:?}, visit {visit}");
            assert_eq!(library.added(), ["hsaid"], "{case}");
            assert_eq!(library.holds().await, ["hsaid"], "{case}");
            assert_eq!(library.serves().await, "hsaid", "{case}");
        }
    }
}

/// Planning decision 4: a 1080p release that passes with no stated language over a 720p copy, or
/// over one at 2160p, on "Never" (rule 22 of the points design), that states it takes the slot,
/// and both stay, since each serves something the other does not. The second visit adds
/// nothing.
#[tokio::test]
async fn a_better_release_with_no_stated_language_is_adopted_beside_the_old_copy() {
    for (holding, resolution) in [
        (Holding::Film, 720),
        (Holding::Episode, 720),
        (Holding::Film, 2160),
        (Holding::Episode, 2160),
        (Holding::Pack, 2160),
    ] {
        let library = Library::new(holding, resolution, &[("hnew", "?")]).await;
        for visit in 1..=2 {
            library.visit().await;
            let case = format!("{holding:?} at {resolution}p, visit {visit}");
            assert_eq!(library.added(), ["hnew"], "{case}");
            assert_eq!(library.holds().await, ["hnew", "hold"], "{case}");
            assert_eq!(library.serves().await, "hnew", "{case}");
        }
    }
}

/// In the day after a language setting changed a swap deletes nothing, so a visit in that day
/// stages no release in place of a pick of a resolution on "Never". A release staged as the
/// setting changes is dropped and not remembered, so the first visit after the day replaces the
/// copy with it.
#[tokio::test]
async fn no_pick_on_never_is_replaced_in_the_day_after_a_language_setting_changed() {
    let library = Library::new(Holding::Film, 2160, &[("hnew", "eng")]).await;
    library.hold_is_a_pick().await;
    let store = library.app.store.clone();
    languages_changed(&store, 3600).await;
    library.visit().await;
    assert!(library.added().is_empty());
    languages_changed(&store, 2 * 86_400).await;
    library
        .prober
        .meanwhile(&store, Meanwhile::ALanguageSettingChanges);
    library.visit().await;
    assert_eq!(library.added(), ["hnew"]);
    assert_eq!(library.holds().await, ["hold"]);
    languages_changed(&store, 2 * 86_400).await;
    library.visit().await;
    assert_eq!(library.added(), ["hnew", "hnew"]);
    assert_eq!(library.holds().await, ["hnew"]);
}

/// Rule 27 of the points design: nor in the day after the points changed.
#[tokio::test]
async fn no_pick_on_never_is_replaced_in_the_day_after_the_points_changed() {
    let library = Library::new(Holding::Film, 2160, &[("hnew", "eng")]).await;
    library.hold_is_a_pick().await;
    let store = library.app.store.clone();
    points_changed(&store, 3600).await;
    library.visit().await;
    assert!(library.added().is_empty());
    points_changed(&store, 2 * 86_400).await;
    library.prober.meanwhile(&store, Meanwhile::ThePointsChange);
    library.visit().await;
    assert_eq!(library.added(), ["hnew"]);
    assert_eq!(library.holds().await, ["hold"]);
    points_changed(&store, 2 * 86_400).await;
    library.visit().await;
    assert_eq!(library.holds().await, ["hnew"]);
}

/// While the cached file lists cannot be read nothing is staged, since the swap would wait and
/// the release would be added, checked and deleted on every pass.
#[tokio::test]
async fn nothing_is_staged_while_the_cached_file_lists_cannot_be_read() {
    for holding in [Holding::Film, Holding::Episode, Holding::Pack] {
        let library = Library::new(holding, 2160, &[("hnew", "eng")]).await;
        library.hold_is_a_pick().await;
        let store = &library.app.store;
        store.make_json_table_unreadable("torrent_infos");
        for _ in 1..=2 {
            library.pass().await;
            assert!(library.added().is_empty(), "{holding:?}");
            assert_eq!(library.serves().await, "hold", "{holding:?}");
        }
        store.make_json_table_readable("torrent_infos");
        library.visit().await;
        assert_eq!(library.added(), ["hnew"], "{holding:?}");
        assert_eq!(library.serves().await, "hnew", "{holding:?}");
    }
}

/// A swap waits while the cached file lists cannot be read, since dedup reads the files its
/// scan found and could delete the new copy again. The old copy and its slot stay.
#[tokio::test]
async fn a_swap_waits_while_the_cached_file_lists_cannot_be_read() {
    let library = Library::new(Holding::Film, 2160, &[("hnew", "?")]).await;
    library.hold_is_a_pick().await;
    let store = &library.app.store;
    library
        .prober
        .meanwhile(store, Meanwhile::TheFileListsCannotBeRead);
    run_upgrade_once(&library.app).await;
    assert_eq!(library.added(), ["hnew"]);
    assert_eq!(library.holds().await, ["hold"]);
    assert_eq!(library.serves().await, "hold");
    store.make_json_table_readable("torrent_infos");
    // The release was not judged, so it is staged again.
    library.visit().await;
    assert_eq!(library.added(), ["hnew", "hnew"]);
}

/// Whether dedup keeps that release in a library that has it in the place of `hold` already.
/// It waits for a file nobody has read, and then judges it by what it is.
async fn dedup_keeps_it(
    offered: OfferedFor,
    own: &QualitySummary,
    (beside, quality, holds_more): (Beside, &QualitySummary, bool),
) -> bool {
    let [held, new] = offered.episodes();
    let others: Vec<_> = (new.iter().copied())
        .chain(holds_more.then_some(E3))
        .collect();
    let beside = match beside {
        Beside::Unread => Beside::Right,
        read => read,
    };
    let mut copies = vec![
        offered.copy("hnew", new, &hevc(q1080_web()), Beside::Right),
        offered.copy("hother", &others, quality, beside),
    ];
    if offered == OfferedFor::PartOfAPack {
        copies.push(offered.copy("hold", held, own, Beside::Right));
    }
    let shelf = Shelf::with_slots(by_name(&copies), vec![]).await;
    shelf.scan().await;
    shelf.scan().await;
    shelf.holds().await.contains(&"hnew".to_string())
}

/// Ruling 29: a dub by its name, or a copy that states no language, beside the single or the pack
/// that is replaced has more points than the release on offer, and dedup lets neither cost it.
/// So the release is taken on the first day and stays, whatever it replaces and whether that was
/// picked. Beside a copy on "Never" that is no pick, the scan gives the slots to the copy that
/// states no language, so nothing is searched for. Beside a pick that copy takes the slot itself,
/// since it would serve before the pick (rule 12), and nothing is fetched.
#[tokio::test]
async fn a_dub_or_a_copy_of_no_stated_language_holds_no_replacement_back() {
    for offered in [
        OfferedFor::ASingle,
        OfferedFor::PartOfAPack,
        OfferedFor::APack,
    ] {
        for own in [q2160_remux(), q720_web()] {
            for (beside, picked) in [
                (Beside::Dub, true),
                (Beside::Dub, false),
                (Beside::NotStated, true),
                (Beside::NotStated, false),
            ] {
                if beside == Beside::NotStated && !picked && own.resolution == 2160 {
                    continue;
                }
                let case = format!(
                    "{offered:?} over {}p beside {beside:?}, picked: {picked}",
                    own.resolution
                );
                let other = (beside, &q1080_bluray(), true);
                let shelf = beside_another(offered, &own, other, picked).await;
                let (_, added) = over_days(&shelf, 16).await;
                if beside == Beside::NotStated && picked {
                    assert_eq!(added, [], "{case}");
                    assert_eq!(shelf.serves(slot_of(E1)).await, "hother", "{case}");
                    continue;
                }
                assert_eq!(added, [(1, "hnew".to_string())], "{case}");
                let holds = shelf.holds().await;
                assert!(holds.contains(&"hnew".to_string()), "{case}: {holds:?}");
            }
        }
    }
}

/// Ruling 29: what the question before staging answers is what dedup then does. A release held
/// back is one dedup would delete, and one dedup would keep is not held back, whatever stands
/// beside the copy it replaces: its sound, its points, whether it is needed for an episode
/// more, and whether the copy replaced was picked.
///
/// Beside a pick a copy that would serve before it takes the slot, and nothing is fetched (rule
/// 12). Dedup then deletes the picked copy, unless it serves another episode, and never that
/// one.
///
/// With no pick a visit can have another reason to stage nothing: a film is judged against the
/// better of its copies, and an episode on "Never" is left to the scan, which gives it the
/// allowed copy.
#[tokio::test]
async fn the_question_before_staging_answers_as_dedup_does() {
    use Beside::{Dub, NotStated, Right, Unread, Wrong};
    for offered in [
        OfferedFor::Film,
        OfferedFor::ASingle,
        OfferedFor::PartOfAPack,
        OfferedFor::APack,
    ] {
        for own in [q2160_remux(), q720_web()] {
            for beside in [Right, Dub, Wrong, NotStated, Unread] {
                for (points, quality) in [
                    ("more", q1080_remux()),
                    ("equal", hevc(q1080_web())),
                    ("fewer", hevc(q720_web())),
                    ("fewer than a 720p pick", q480_web()),
                ] {
                    for holds_more in [false, true] {
                        if holds_more && offered == OfferedFor::Film {
                            continue;
                        }
                        for picked in [true, false] {
                            let case = format!(
                                "{offered:?} over {}p beside {beside:?}, {points} points, more: {holds_more}, picked: {picked}",
                                own.resolution
                            );
                            let other = (beside, &quality, holds_more);
                            let shelf = beside_another(offered, &own, other, picked).await;
                            shelf.pass().await;
                            let added = !shelf.added().is_empty();
                            let better_than_the_pick = matches!(beside, Right | NotStated)
                                && (own.resolution == 2160 || quality.resolution != 480);
                            if picked && better_than_the_pick {
                                assert!(!added, "{case}: nothing is fetched");
                                for _ in 1..=2 {
                                    let [held, new] = offered.episodes();
                                    for slot in offered.slots(new) {
                                        let serves = shelf.serves(slot).await;
                                        assert_eq!(serves, "hother", "{case}");
                                    }
                                    shelf.scan().await;
                                    let holds = shelf.holds().await;
                                    // One that states no language costs none that does.
                                    let expected: &[&str] = match held == new && beside == Right {
                                        true => &["hother"],
                                        false => &["hold", "hother"],
                                    };
                                    assert_eq!(holds, expected, "{case}");
                                }
                                continue;
                            }
                            shelf.scan().await;
                            shelf.scan().await;
                            let stays = shelf.holds().await.contains(&"hnew".to_string());
                            assert_eq!(stays, added, "{case}: one that was added stays");
                            let keeps = dedup_keeps_it(offered, &own, other).await;
                            let not_asked = !picked
                                && match offered {
                                    OfferedFor::Film => !matches!(beside, Dub | Wrong),
                                    _ => {
                                        own.resolution == 2160
                                            && matches!(beside, Right | NotStated)
                                    }
                                };
                            if not_asked {
                                assert!(keeps || !added, "{case}");
                            } else {
                                assert_eq!(added, keeps, "{case}");
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Two packs of equal points that both hold a slot: dedup deletes the one with the larger hash,
/// and the question before staging says the same of a release, by the hash it has. `hold` plays
/// the first episode at 720p, and the other pack the second.
#[tokio::test]
async fn a_tie_is_decided_by_the_hash_of_the_release() {
    for (new, other, taken) in [("1new", "5other", true), ("5new", "1other", false)] {
        let files = |quality: QualitySummary| {
            Shelf::episodes(&[E1, E2].map(|e| (e, quality.clone(), english())))
        };
        let (_, record, reads) = files(hevc(q1080_web()));
        let copies = vec![files(q720_web()), (other, record, reads)];
        let pack = pack_offer(new, "1080p.WEB-DL", &in_english_pack(&[E1, E2]));
        let shelf = Shelf::with_slots(copies, vec![pack]).await;
        let of_the_other = SelectionEntry {
            hash: other.into(),
            file_path: Shelf::old_path(E2),
        };
        let store = &shelf.app.store;
        store
            .put_selection(slot_of(E2), of_the_other)
            .await
            .unwrap();
        let (_, added) = over_days(&shelf, 9).await;
        if taken {
            assert_eq!(added, [(1, new.to_string())]);
            assert_eq!(shelf.holds().await, [new]);
        } else {
            assert_eq!(added, []);
            assert!(shelf.holds().await.contains(&other.to_string()));
        }
    }
}

/// The question before staging knows the size the search gives. The other torrent holds the
/// episode at as many points as the release, beside a clip about it with more. Beside a release
/// of 8 GB the clip is one, protects nothing, and dedup deletes the other torrent. Were the size
/// not known, the clip would seem to protect it, and the release would be held back.
#[tokio::test]
async fn a_clip_beside_the_other_copy_holds_no_release_back() {
    let file = |path: &str, gb: f64, quality| crate::torrents::FileRecord {
        bytes: (gb * 1e9) as u64,
        ..episode_file_of(path, &[E1], quality)
    };
    let other = crate::torrents::fixtures::added_directly(
        vec![the_show()],
        vec![
            file("other/S.S01E01.mkv", 8.0, hevc(q1080_web())),
            file("other/clip/S.S01E01.mkv", 0.1, q1080_remux()),
        ],
    );
    let copies = vec![
        single("hold", E1, q720_web(), english()),
        ("hother", other, vec![english(), english()]),
    ];
    let mut new = offer(episode_wanted(E1), "hnew", "1080p.WEB-DL", english());
    new.candidate.description = "S.S01E01.1080p.WEB-DL.x265\n👤 5 💾 8 GB\nRD+".into();
    let shelf = Shelf::with_slots(copies, vec![new]).await;
    let (_, added) = over_days(&shelf, 9).await;
    assert_eq!(added, [(1, "hnew".to_string())]);
    assert_eq!(shelf.holds().await, ["hnew"]);
}

/// Ruling 29: a release for an episode that its pack holds with the wrong sound is staged only
/// when it would last. The pack holds the episode after another one in the same file, so no slot
/// is made for it, and another torrent holds it by itself in English. Where that copy has more
/// points than the release, nothing is added in three weeks and the episode is still searched
/// for once a week. Where it has fewer, the release is taken.
#[tokio::test]
async fn a_wrong_sound_is_not_replaced_beside_a_better_copy() {
    for (beside, lasts) in [(q1080_remux(), false), (q720_web(), true)] {
        let added_directly = |file: FileRecord| {
            crate::torrents::fixtures::added_directly(vec![the_show()], vec![file])
        };
        let two = episode_file_of("S.S01E01E02.mkv", &[E1, E2], q720_web());
        let one = episode_file_of("other/S.S01E02.mkv", &[E2], beside.clone());
        let copies = vec![
            ("hold", added_directly(two), vec![russian()]),
            ("hother", added_directly(one), vec![english()]),
        ];
        let new = offer(episode_wanted(E2), "hnew", "1080p.WEB-DL", english());
        let shelf = Shelf::new(copies, vec![new]).await;
        let (searches, added) = over_days(&shelf, 21).await;
        let expected = match lasts {
            true => vec![(1, "hnew".to_string())],
            false => Vec::new(),
        };
        assert_eq!(added, expected, "{}p beside it", beside.resolution);
        if !lasts {
            // The other torrent is a single, which is searched for every day. Once a week there
            // is a search for a pack and one for each episode of the file.
            assert_eq!(searches, 21 + 3 * 3);
        }
    }
}

/// A release whose sound states no language, beside a better copy that states none either.
/// Nobody knows that before it is read, so it is staged once and dropped: that copy may cost it
/// its place. From then on its reading says so, and it is not staged again.
#[tokio::test]
async fn a_release_known_to_state_no_language_is_not_staged_again() {
    for offered in [
        OfferedFor::ASingle,
        OfferedFor::PartOfAPack,
        OfferedFor::APack,
    ] {
        let [held, new] = offered.episodes();
        let copies = [
            offered.copy("hold", held, &q720_web(), Beside::Right),
            offered.copy("hother", new, &q1080_bluray(), Beside::NotStated),
        ];
        let unstated = || reading(&["?"], &["eng"]);
        let offer = match offered {
            OfferedFor::APack => {
                let files: Vec<_> = new.iter().map(|&e| (e, Some(unstated()))).collect();
                pack_offer("hnew", "1080p.WEB-DL", &files)
            }
            _ => offer(episode_wanted(E1), "hnew", "1080p.WEB-DL", unstated()),
        };
        let shelf = Shelf::with_slots(by_name(&copies), vec![offer]).await;
        for day in 1..=22 {
            days_pass_in_memory(&shelf.app, 1);
            // The pass alone: a scan would give the slots to the better copy.
            shelf.pass().await;
            assert_eq!(shelf.added(), ["hnew"], "{offered:?}, day {day}");
        }
    }
}

/// A release that the debrid service refuses with a 403 in place of a copy on "Never" is asked
/// for again only after a week, for a film, a single and a pack. In place of an allowed copy it
/// is asked for on every pass, since a pass that took no other add says nothing of a release
/// (ruling 98 of the points plan).
#[tokio::test]
async fn a_refused_release_waits_a_week_in_place_of_a_copy_on_never() {
    for own in [q2160_remux(), q720_web()] {
        for offered in EVERY_OFFER {
            let [held, new] = offered.episodes();
            let copies = [offered.copy("hold", held, &own, Beside::Right)];
            let offer = match offered {
                OfferedFor::Film => offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english()),
                OfferedFor::APack => pack_offer("hnew", "1080p.WEB-DL", &in_english_pack(new)),
                _ => offer(episode_wanted(E1), "hnew", "1080p.WEB-DL", english()),
            };
            let offers = vec![faulty(offer, Fault::Refused(403))];
            let shelf = Shelf::with_slots(by_name(&copies), offers).await;
            let (_, added) = over_days(&shelf, 22).await;
            let days: Vec<u64> = added.iter().map(|(day, _)| *day).collect();
            let case = format!("{offered:?} over {}p: {days:?}", own.resolution);
            if own.resolution == 2160 {
                let weeks_apart = days.windows(2).all(|pair| pair[1] - pair[0] >= 7);
                assert!(weeks_apart && days.len() >= 2, "{case}");
            } else {
                assert_eq!(days, Vec::from_iter(1..=22), "{case}");
            }
        }
    }
}
