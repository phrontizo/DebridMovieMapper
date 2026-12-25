use super::*;
use crate::languages::fixtures::reading;
use crate::provider::MockProvider;
use crate::scraper::{MediaKind, MockScraper};
use crate::store::{movie_slot, AcquireRequest, OwnedStatus, Store};
use crate::torrents::Origin;
use crate::upgrade::pass::run_upgrade_once_with;
use crate::upgrade::test_support::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A show episode record whose TMDB languages were never fetched (`spoken_languages: None`).
fn legacy_episode(season: u32, episode: u32) -> TitleCopy {
    TitleCopy {
        request: AcquireRequest {
            kind: MediaKind::Series,
            season: Some(season),
            episode: Some(episode),
            spoken_languages: None,
            ..movie_req()
        },
        origin: Origin::Fetched,
        added_at: 7,
        status: OwnedStatus::Verified,
        provides: vec![(season, episode)],
        quality: None,
    }
}

fn empty_app(store: Store) -> AppState {
    app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider::default()),
        store,
    )
}

#[tokio::test]
async fn language_backfill_covers_the_whole_group_even_when_the_representative_is_fetched() {
    // The decision is group-wide, not representative-only: here the representative (`ha`, the
    // lexicographically-first hash) was acquired after the field existed (`Some`), but the
    // group's legacy episode `hb` and account-mirror record `hc` are `None`. The show paths probe
    // with each record's OWN request, so all of them must be backfilled — with ONE fetch. A mirror
    // record (no `original_language` either) also gains TMDB's original language, so its staging
    // probe checks `original ∪ spoken`, not the spoken list alone.
    let store = mem_store().await;
    let mut fresh = legacy_episode(1, 1);
    fresh.request.spoken_languages = Some(vec!["en".into()]);
    store.put_read("ha".into(), fresh).await.unwrap();
    store
        .put_read("hb".into(), legacy_episode(1, 2))
        .await
        .unwrap();
    let mut mirror = legacy_episode(1, 3);
    mirror.request.original_language = None;
    mirror.origin = Origin::AddedDirectly;
    store.put_read("hc".into(), mirror).await.unwrap();
    let app = empty_app(store.clone());
    let mut rec = store.get_owned("ha".into()).await.unwrap();
    // A hash pruned concurrently (no record) is skipped, never resurrected.
    let hashes: Vec<String> = ["ha", "hb", "hc", "hgone"].map(String::from).to_vec();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut backfill =
        LanguageBackfill::new(canned_details(calls.clone(), || Ok(fi_film_details())));

    let out = backfill
        .run(&app, 900001, &MediaType::Show, &hashes, &mut rec)
        .await;

    assert!(out.is_ok(), "{out:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one TMDB call per group");
    let want = Some(vec!["en".to_string(), "fi".to_string(), "es".to_string()]);
    let hb = store.get_owned("hb".into()).await.unwrap();
    assert_eq!(
        hb.request.spoken_languages, want,
        "legacy episode backfilled"
    );
    assert_eq!(
        hb.request.original_language.as_deref(),
        Some("eng"),
        "a recorded original language is kept"
    );
    assert_eq!(hb.request.episode, Some(2), "other fields intact");
    assert_eq!(hb.provides, vec![(1, 2)]);
    assert_eq!(hb.added_at, 7);
    let hc = store.get_owned("hc".into()).await.unwrap();
    assert_eq!(
        hc.request.spoken_languages, want,
        "mirror record backfilled"
    );
    assert_eq!(hc.request.original_language.as_deref(), Some("fi"));
    // The already-fetched representative keeps its own list, in hand and in the store.
    assert_eq!(rec.request.spoken_languages, Some(vec!["en".to_string()]));
    assert_eq!(
        store
            .get_owned("ha".into())
            .await
            .unwrap()
            .request
            .spoken_languages,
        Some(vec!["en".to_string()])
    );
    assert!(store.get_owned("hgone".into()).await.is_none());

    // Converged: every record is now `Some`, so the next visit fetches nothing.
    let out = backfill
        .run(&app, 900001, &MediaType::Show, &hashes, &mut rec)
        .await;
    assert!(out.is_ok(), "{out:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "never re-fetched");
}

#[tokio::test]
async fn language_backfill_fills_the_in_hand_representative() {
    // The movie path stages with the in-hand representative `rec`, so a fetch must update it too
    // (spoken list, and the original language when it was unknown).
    let store = mem_store().await;
    let mut legacy = legacy_episode(1, 1);
    legacy.request = AcquireRequest {
        original_language: None,
        spoken_languages: None,
        ..movie_req()
    };
    legacy.provides = vec![];
    store.put_read("hold".into(), legacy).await.unwrap();
    let app = empty_app(store.clone());
    let mut rec = store.get_owned("hold".into()).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut backfill =
        LanguageBackfill::new(canned_details(calls.clone(), || Ok(fi_film_details())));
    let out = backfill
        .run(&app, 27205, &MediaType::Movie, &["hold".into()], &mut rec)
        .await;
    assert!(out.is_ok(), "{out:?}");
    assert_eq!(
        rec.request.spoken_languages,
        Some(vec!["en".to_string(), "fi".to_string(), "es".to_string()])
    );
    assert_eq!(rec.request.original_language.as_deref(), Some("fi"));
    let stored = store.get_owned("hold".into()).await.unwrap().request;
    assert_eq!(stored.spoken_languages, rec.request.spoken_languages);
    assert_eq!(stored.original_language, rec.request.original_language);
}

#[tokio::test]
async fn language_backfill_skips_the_fetch_when_every_record_is_fetched() {
    // `Some(..)` (even empty) on every record means TMDB was already consulted: no fetch at all.
    let store = mem_store().await;
    let mut a = legacy_episode(1, 1);
    a.request.spoken_languages = Some(vec![]);
    let mut b = legacy_episode(1, 2);
    b.request.spoken_languages = Some(vec!["en".into()]);
    store.put_read("ha".into(), a).await.unwrap();
    store.put_read("hb".into(), b).await.unwrap();
    let app = empty_app(store.clone());
    let mut rec = store.get_owned("ha".into()).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut backfill =
        LanguageBackfill::new(canned_details(calls.clone(), || Ok(fi_film_details())));
    let out = backfill
        .run(
            &app,
            900001,
            &MediaType::Show,
            &["ha".into(), "hb".into()],
            &mut rec,
        )
        .await;
    assert!(out.is_ok(), "{out:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no TMDB fetch");
    assert_eq!(rec.request.spoken_languages, Some(vec![]));
}

#[tokio::test]
async fn language_backfill_transient_failure_defers_without_writing() {
    // A transient TMDB failure must NOT let this visit probe with the original-only rule (that
    // would blacklist correct spoken-language candidates for the blacklist TTL): the title is
    // Deferred (cursor unchanged → retried next tick), nothing is written, and later titles
    // that also need a backfill are deferred this tick WITHOUT another (slow, retrying) fetch.
    // A title that needs no backfill is unaffected.
    let store = mem_store().await;
    store
        .put_read("hb".into(), legacy_episode(1, 2))
        .await
        .unwrap();
    let mut done = legacy_episode(1, 1);
    done.request.spoken_languages = Some(vec![]);
    store.put_read("hdone".into(), done).await.unwrap();
    let app = empty_app(store.clone());
    let mut rec = store.get_owned("hb".into()).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut backfill = LanguageBackfill::new(canned_details(calls.clone(), || {
        Err(http_status_error(502))
    }));

    let out = backfill
        .run(&app, 900001, &MediaType::Show, &["hb".into()], &mut rec)
        .await;
    assert!(matches!(out, Err(UpgradeSkip::Deferred(_))), "{out:?}");
    assert_eq!(rec.request.spoken_languages, None);
    assert_eq!(
        store
            .get_owned("hb".into())
            .await
            .unwrap()
            .request
            .spoken_languages,
        None
    );
    // A second title needing a backfill this tick: deferred without fetching again.
    let out = backfill
        .run(&app, 999, &MediaType::Show, &["hb".into()], &mut rec)
        .await;
    assert!(matches!(out, Err(UpgradeSkip::Deferred(_))), "{out:?}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "TMDB outage: one fetch per tick"
    );
    // A fully-fetched title still proceeds.
    let mut done = store.get_owned("hdone".into()).await.unwrap();
    let out = backfill
        .run(&app, 1000, &MediaType::Show, &["hdone".into()], &mut done)
        .await;
    assert!(out.is_ok(), "{out:?}");
}

#[tokio::test]
async fn language_backfill_rejected_key_defers_like_an_outage() {
    // A rejected TMDB_API_KEY (401/403) fails every request until the key is fixed, so it is no
    // verdict about the title: defer it (cursor unchanged) and don't fetch again this tick.
    for status in [401, 403] {
        let store = mem_store().await;
        store
            .put_read("hb".into(), legacy_episode(1, 2))
            .await
            .unwrap();
        let app = empty_app(store.clone());
        let mut rec = store.get_owned("hb".into()).await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut backfill = LanguageBackfill::new(canned_details(calls.clone(), move || {
            Err(http_status_error(status))
        }));
        for id in [900001, 999] {
            let out = backfill
                .run(&app, id, &MediaType::Show, &["hb".into()], &mut rec)
                .await;
            assert!(
                matches!(out, Err(UpgradeSkip::Deferred(_))),
                "{status}: {out:?}"
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "{status}: one fetch per tick"
        );
        assert_eq!(rec.request.spoken_languages, None);
    }
}

#[tokio::test]
async fn language_backfill_permanent_failure_proceeds_without_writing() {
    // A per-title 4xx refusal (an unknown id) won't fix itself by waiting: deferring would park
    // the title at the head of the round-robin forever, blocking all its upgrades. Proceed with the
    // recorded languages (the pre-backfill rule), write nothing, and keep TMDB usable for the
    // rest of the tick.
    let store = mem_store().await;
    store
        .put_read("hb".into(), legacy_episode(1, 2))
        .await
        .unwrap();
    let app = empty_app(store.clone());
    let mut rec = store.get_owned("hb".into()).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut backfill = LanguageBackfill::new(canned_details(calls.clone(), || {
        Err(http_status_error(404))
    }));
    for id in [900001, 999] {
        let out = backfill
            .run(&app, id, &MediaType::Show, &["hb".into()], &mut rec)
            .await;
        assert!(out.is_ok(), "{out:?}");
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "a 4xx doesn't mark TMDB down"
    );
    assert_eq!(rec.request.spoken_languages, None);
    assert_eq!(
        store
            .get_owned("hb".into())
            .await
            .unwrap()
            .request
            .spoken_languages,
        None
    );
}

#[tokio::test]
async fn upgrade_tick_backfills_a_legacy_title_before_its_staging_probe() {
    // Wiring: `run_upgrade_once` must backfill a legacy title BEFORE dispatch. Without it, the
    // staging probe checks `fi` alone and blacklists the English upgrade as BadAudio.
    let store = mem_store().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let app = legacy_fi_film_app(&store).await;

    run_upgrade_once_with(
        &app,
        canned_details(calls.clone(), || Ok(fi_film_details())),
        |_| async { crate::tasks::AiredEpisodes::default() },
    )
    .await;

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        !store
            .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
            .await,
        "the English upgrade must not be blacklisted BadAudio"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew",
        "the spoken-language upgrade must be adopted"
    );
    assert_eq!(
        store
            .get_owned("hnew".into())
            .await
            .unwrap()
            .request
            .spoken_languages,
        Some(vec!["en".into(), "fi".into(), "es".into()]),
        "the staged record inherits the backfilled languages"
    );
}

#[tokio::test]
async fn upgrade_tick_defers_a_legacy_title_when_tmdb_is_unavailable() {
    // A transient TMDB failure during the backfill defers the title: nothing is staged or probed
    // (so nothing is blacklisted under the original-only rule) and its cursor stays unstamped.
    let store = mem_store().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let app = legacy_fi_film_app(&store).await;

    run_upgrade_once_with(
        &app,
        canned_details(calls.clone(), || Err(http_status_error(503))),
        |_| async { crate::tasks::AiredEpisodes::default() },
    )
    .await;

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        !store
            .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
            .await
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold",
        "nothing staged or swapped"
    );
    assert!(store.get_owned("hnew".into()).await.is_none());
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        0,
        "deferred: cursor unchanged"
    );
}

/// Under `AUDIO_LANGUAGE=original`, a title whose languages stay unknown (TMDB refused the
/// backfill for this id) has nothing to check a candidate's audio against: the probe would pass
/// any audio, and the swap would replace the user's copy with a release recorded as checked.
/// The title is skipped (cursor stamped, so it isn't parked at the head of the queue), and once
/// TMDB names its languages the same upgrade goes through.
#[tokio::test]
async fn upgrade_tick_skips_a_title_whose_audio_cannot_be_checked() {
    let store = mem_store().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let app = mirror_film_without_languages_app(&store).await;
    run_upgrade_once_with(
        &app,
        canned_details(calls.clone(), || Err(http_status_error(404))),
        |_| async { crate::tasks::AiredEpisodes::default() },
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold",
        "nothing staged or swapped"
    );
    assert!(store.get_owned("hnew".into()).await.is_none());
    assert!(store.get_owned("hold".into()).await.is_some());
    assert!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0,
        "evaluated: cursor stamped"
    );

    // Control: TMDB names the original language, and the upgrade is adopted.
    let store = mem_store().await;
    let app = mirror_film_without_languages_app(&store).await;
    run_upgrade_once_with(
        &app,
        canned_details(calls.clone(), || {
            Ok(TitleDetails {
                original_language: Some("en".into()),
                spoken_languages: vec!["en".into()],
                ..fi_film_details()
            })
        }),
        |_| async { crate::tasks::AiredEpisodes::default() },
    )
    .await;
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew"
    );
}

/// A pass that fetches the languages of several titles stops between two of them once a move
/// to another debrid account waits.
#[tokio::test]
async fn a_pass_fetches_no_further_languages_once_a_move_is_waiting() {
    let (mut films, offers) = russian_films(2);
    for (_, record, _) in &mut films {
        for title in &mut record.titles {
            title.original_language = None;
            title.spoken_languages = None;
        }
    }
    let shelf = Shelf::with_slots(by_name(&films), offers).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let switching = Arc::new(std::sync::Mutex::new(None));
    let details = {
        let (calls, switching) = (calls.clone(), switching.clone());
        let gate = shelf.app.run_gate.clone();
        move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            let (gate, switching) = (gate.clone(), switching.clone());
            async move {
                let switch = {
                    let gate = gate.clone();
                    tokio::spawn(
                        async move { gate.switch(Duration::from_secs(60)).await.is_some() },
                    )
                };
                *switching.lock().unwrap() = Some(switch);
                while !gate.switch_waiting() {
                    tokio::task::yield_now().await;
                }
                Ok(TitleDetails {
                    original_language: Some("en".into()),
                    spoken_languages: vec!["en".into()],
                    ..fi_film_details()
                })
            }
        }
    };
    run_upgrade_once_with(&shelf.app, details, |_| async {
        crate::tasks::AiredEpisodes::default()
    })
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(shelf.added().is_empty());
    let switch = switching.lock().unwrap().take().unwrap();
    assert!(switch.await.unwrap(), "the move goes once the pass ends");
}

/// The pass fetches the languages of a title that has none before it judges its files, so a
/// copy in Russian is replaced in that pass. TMDB refusing them leaves the title's files as
/// they are: what they hold says nothing, and only an ordinary upgrade replaces one.
#[tokio::test]
async fn a_title_with_no_languages_is_judged_once_they_are_fetched() {
    for (read, named) in [
        (russian(), true),
        (russian(), false),
        (reading(&["eng"], &[]), false),
    ] {
        let case = format!("{:?}, {named}", read.tracks);
        let file = film_file_of(OLD_FILM, SET_FILM, q1080_web());
        let title = crate::torrents::fixtures::film(SET_FILM, "M", "2020");
        let record = crate::torrents::fixtures::added_directly(vec![title], vec![file]);
        let new = offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english());
        let copies = vec![("hold", record, vec![read])];
        let shelf = Shelf::with_slots(copies, vec![new]).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let details = canned_details(calls.clone(), || {
            if !named {
                return Err(http_status_error(404));
            }
            Ok(TitleDetails {
                original_language: Some("en".into()),
                spoken_languages: vec!["en".into()],
                ..fi_film_details()
            })
        });
        run_upgrade_once_with(&shelf.app, details, |_| async {
            crate::tasks::AiredEpisodes::default()
        })
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{case}");
        assert_eq!(shelf.added().len(), usize::from(named), "{case}");
        let expected = if named { "hnew" } else { "hold" };
        assert_eq!(shelf.holds().await, [expected], "{case}");
    }
}
