//! Cross-provider lifecycle integration tests (require live API tokens, `#[ignore]`).
//!
//! For each provider: add a Creative-Commons torrent (Blender's *Sintel*) → assert it
//! appears in the provider's list AND in the built VFS library → delete it → assert it
//! disappears. The acquire tests fetch Sintel through the `AcquisitionEngine`, and the watchlist
//! tests fetch it because a user listed it and remove it once the entry is gone, both through the
//! reconcile job. These tests MODIFY the live account (add/delete a torrent) and clean up
//! after themselves, also when an assertion fails. Each first deletes any Sintel copy an
//! earlier, interrupted run left (`common::preclean_sintel_candidates`). They hold
//! `LIVE_ACCOUNT` while they run, so the harness's default parallelism can't make two of
//! them add and delete Sintel in the same account at once.
//!
//! Run with: `cargo test --test lifecycle_test -- --ignored --show-output`
//! (needs `RD_API_TOKEN` and/or `TORBOX_API_KEY`, plus `TMDB_API_KEY`, in `.env`.) libtest
//! captures a passing test's stderr, and `--show-output` prints it, so the cleanup's WARNINGs
//! (`common::delete_ids_then_sweep`: a Sintel copy may be left in the account;
//! `common::preclean_sintel_candidates`: a copy an earlier run left was deleted) are seen.

mod common;

use common::{cleanup_added, find_ids_by_hash, with_cleanup, AddedIds, SINTEL_HASH};
use debridmoviemapper::acquire::{
    AcquisitionEngine, HttpProber, Prober, TitleValidator, TmdbTitleValidator,
};
use debridmoviemapper::identification::fallback_metadata;
use debridmoviemapper::placing::{place_torrent, Placing};
use debridmoviemapper::provider::{torrent_info_retrying_not_found, DebridProvider, ProviderKind};
use debridmoviemapper::read_activity::ReadActivity;
use debridmoviemapper::scraper::{MediaKind, Scraper, TorrentioScraper};
use debridmoviemapper::store::{OwnedStatus, SetupCommit, Store};
use debridmoviemapper::tasks::{reconcile_wanted, WatchlistRun};
use debridmoviemapper::tmdb_client::TmdbClient;
use debridmoviemapper::torrents::{Files, HeldTitle, Placed, Placement, TitleCopy, TorrentRecord};
use debridmoviemapper::users::{Role, UserRecord};
use debridmoviemapper::vfs::{
    DebridVfs, EpisodeNames, MediaMetadata, MediaType, ShownTorrent, VfsNode,
};
use debridmoviemapper::watchlist::{new_entry, EntryOrigin, LeftReason, ListChange};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Serialises the tests in this binary. Each adds and deletes Sintel, and a provider's
/// `lifecycle_*`, `lifecycle_acquire_sintel_by_imdb_*` and `lifecycle_watchlist_sintel_*` tests
/// share one account: run together, one test's cleanup could delete the torrent another is still
/// checking. A tokio mutex isn't poisoned by a failed test, so the rest still run.
static LIVE_ACCOUNT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Recursively search the VFS for a `MediaFile` whose path ends with `suffix`.
fn vfs_has_media_file(node: &VfsNode, suffix: &str) -> bool {
    match node {
        VfsNode::Directory { children } => children.values().any(|c| vfs_has_media_file(c, suffix)),
        VfsNode::MediaFile { locator, .. } => locator.file_path.to_lowercase().ends_with(suffix),
        VfsNode::VirtualFile { .. } => false,
    }
}

/// Whether the VFS root's `Movies/` directory holds a media file from the torrent with `hash`.
fn movies_has_torrent(root: &VfsNode, hash: &str) -> bool {
    let VfsNode::Directory { children } = root else {
        return false;
    };
    children
        .get("Movies")
        .is_some_and(|movies| has_media_from(movies, hash))
}

fn has_media_from(node: &VfsNode, hash: &str) -> bool {
    match node {
        VfsNode::Directory { children } => children.values().any(|c| has_media_from(c, hash)),
        VfsNode::MediaFile { locator, .. } => locator.hash.eq_ignore_ascii_case(hash),
        VfsNode::VirtualFile { .. } => false,
    }
}

/// The scraper the service would build for `kind` (`SCRAPER_ADDON_URL`, else Torrentio).
fn scraper_for(kind: ProviderKind, provider_token: &str) -> Arc<dyn Scraper> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    Arc::new(TorrentioScraper::from_base_url(
        // Trimmed and blank-as-unset, as the service reads it.
        debridmoviemapper::scraper::search_base_url(
            common::token("SCRAPER_ADDON_URL").as_deref(),
            Some((kind, provider_token)),
        )
        .expect("a provider is set"),
        http,
    ))
}

/// add → appears (provider list + VFS) → delete → disappears, for any `DebridProvider`.
async fn run_lifecycle(
    provider: Arc<dyn DebridProvider>,
    tmdb: Arc<TmdbClient>,
    scraper: Arc<dyn Scraper>,
    label: &str,
) {
    // Delete any Sintel copy a prior interrupted run left: this test's own torrent, or a release
    // an acquire test picked.
    common::preclean_sintel_candidates(&provider, scraper.as_ref()).await;
    // The cleanup deletes the added torrent by its id too: after the "should appear in
    // get_torrents()" failure the listing is lagging, so a sweep by hash alone could miss it.
    let added = AddedIds::default();
    with_cleanup(
        lifecycle_steps(&provider, &tmdb, &added, label),
        cleanup_added(&provider, &added, SINTEL_HASH),
    )
    .await;
}

async fn lifecycle_steps(
    provider: &Arc<dyn DebridProvider>,
    tmdb: &Arc<TmdbClient>,
    added: &AddedIds,
    label: &str,
) {
    // 1-3. Add by magnet, select the video file(s), wait until downloaded.
    let info = common::add_sintel_downloaded(provider, added, label).await;
    let id = info.id.clone();

    // 4. Appears in the provider's list. TorBox's listing can lag an add that already reports
    // `downloaded`, so poll it every 2 s for up to 30 s before failing.
    if let Err(why) = common::poll_until_listed(
        || find_ids_by_hash(provider, SINTEL_HASH),
        16,
        Duration::from_secs(2),
    )
    .await
    {
        panic!("[{label}] torrent should appear in get_torrents(): {why}");
    }

    // 5. Appears in the built library (VFS), as the scan shows a torrent it has no record of: its
    // files placed with nothing known of them, under its own name while none is placed.
    let nothing = Placed {
        titles: Vec::new(),
        files: Vec::new(),
    };
    let tmdb_down = std::sync::atomic::AtomicBool::new(false);
    let placed = match place_torrent(
        &info,
        None,
        &nothing,
        &[],
        &Default::default(),
        tmdb,
        &tmdb_down,
    )
    .await
    {
        Placing::Done(placed) => placed,
        Placing::TmdbUnavailable => panic!("[{label}] placing Sintel asked TMDB, which failed"),
        Placing::SizesUnknown => unreachable!("no correction was given"),
    };
    let shown = ShownTorrent {
        fallback: fallback_metadata(&info),
        info: info.clone(),
        placed,
    };
    let vfs = DebridVfs::build_placed(
        vec![shown],
        &debridmoviemapper::vfs::SelectionMap::new(),
        EpisodeNames::Original,
    );
    assert!(
        vfs_has_media_file(&vfs.root, ".mp4"),
        "[{label}] the .mp4 should appear in the VFS library"
    );
    println!("[{label}] appears in library ✓");

    // 6. Delete. The cleanup needn't delete the id again (TorBox answers that with a 500).
    provider.delete_torrent(&id).await.expect("delete_torrent");
    common::forget_added_id(added, &id);

    // 7. Disappears from the provider's list.
    let mut gone = false;
    let mut last = String::new();
    for _ in 0..20 {
        match find_ids_by_hash(provider, SINTEL_HASH).await {
            Ok(ids) if ids.is_empty() => {
                gone = true;
                break;
            }
            Ok(ids) => last = format!("still listed as {ids:?}"),
            Err(e) => last = format!("the last listing errored: {e}"),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(
        gone,
        "[{label}] torrent should disappear after delete ({last})"
    );
    println!("[{label}] disappeared after delete ✓");
}

/// [`run_lifecycle`] on the `kind` provider, or a skip line for `test` when its token is unset.
async fn lifecycle_on(kind: ProviderKind, test: &str) {
    let _live = LIVE_ACCOUNT.lock().await;
    tracing_subscriber::fmt::try_init().ok();
    let Some(token) = common::provider_token(kind, test) else {
        return;
    };
    let scraper = scraper_for(kind, &token);
    let provider = common::client(kind, token);
    run_lifecycle(
        provider,
        common::tmdb_client(),
        scraper,
        common::label(kind),
    )
    .await;
}

#[tokio::test]
#[ignore]
async fn lifecycle_real_debrid() {
    lifecycle_on(ProviderKind::RealDebrid, "lifecycle_real_debrid").await;
}

#[tokio::test]
#[ignore]
async fn lifecycle_torbox() {
    lifecycle_on(ProviderKind::TorBox, "lifecycle_torbox").await;
}

/// [`run_acquire`] on the `kind` provider, or a skip line for `test` when its token is unset.
async fn acquire_on(kind: ProviderKind, test: &str) {
    let _live = LIVE_ACCOUNT.lock().await;
    let Some(token) = common::provider_token(kind, test) else {
        return;
    };
    run_acquire(kind, token, common::label(kind)).await;
}

#[tokio::test]
#[ignore]
async fn lifecycle_acquire_sintel_by_imdb_real_debrid() {
    acquire_on(
        ProviderKind::RealDebrid,
        "lifecycle_acquire_sintel_by_imdb_real_debrid",
    )
    .await;
}

#[tokio::test]
#[ignore]
async fn lifecycle_acquire_sintel_by_imdb_torbox() {
    acquire_on(
        ProviderKind::TorBox,
        "lifecycle_acquire_sintel_by_imdb_torbox",
    )
    .await;
}

/// Acquire Sintel by IMDB id through the `AcquisitionEngine` on one provider, drive `observe`
/// until it verifies, and check it lands under `Movies/`. Each provider runs it separately (like
/// `run_lifecycle`), so a `.env` that sets both tokens tests both instead of skipping: the service's
/// `choose_provider` deliberately refuses that combination.
async fn run_acquire(kind: ProviderKind, provider_token: String, label: &str) {
    // With a provider configured, TMDB is required: a missing key or a TMDB failure fails the test.
    let tmdb = common::tmdb_client();
    let provider = common::client(kind, provider_token.clone());
    let (store, dbp) = open_temp_store("sp1_lifecycle", label);
    let scraper = scraper_for(kind, &provider_token);
    let engine = acquisition_engine(&provider, &scraper, &tmdb, &store);

    // Resolve Sintel's TMDB id from its IMDB id at runtime.
    let imdb = common::SINTEL_IMDB;
    let (tmdb_id, mtype) = match tmdb.find_by_imdb(imdb).await {
        Ok(Some(v)) => v,
        Ok(None) => panic!("[{label}] TMDB found no title for Sintel's IMDB id {imdb}"),
        Err(e) => panic!("[{label}] TMDB find_by_imdb({imdb}) failed: {e}"),
    };
    // A failed lookup must fail the test, not fall back to empty details: an empty title and no
    // original language would run acquisition and the probe with no audio-language requirement,
    // a weaker path than production takes.
    let details = tmdb
        .details(tmdb_id, mtype.clone())
        .await
        .unwrap_or_else(|e| panic!("[{label}] TMDB details({tmdb_id}) failed: {e}"));
    assert!(
        details.original_language.is_some(),
        "[{label}] TMDB details for Sintel carry no original_language, so the audio-language \
         check would go untested"
    );
    let req = debridmoviemapper::store::AcquireRequest {
        imdb_id: imdb.to_string(),
        tmdb_id,
        kind: debridmoviemapper::scraper::MediaKind::Movie,
        season: None,
        episode: None,
        original_language: details.original_language,
        spoken_languages: Some(details.spoken_languages),
        metadata: debridmoviemapper::vfs::MediaMetadata {
            title: details.title,
            year: details.year,
            media_type: mtype,
            external_id: Some(format!("tmdb:{}", tmdb_id)),
        },
    };
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_test_writer()
        .try_init();

    // Delete any Sintel copy a prior interrupted run left. The fresh store doesn't own one, so the
    // acquire would skip it as already in the account and add another release, and this run's
    // cleanup, which deletes only what the store owns, would leave the old copy in the account.
    common::preclean_sintel_candidates(&provider, scraper.as_ref()).await;

    // The ids of the owned torrents the body sees listed. The engine's add doesn't hand back an id,
    // so the listings are where they come from; the cleanup deletes them directly, so a later
    // listing that lags or errors can't leave one behind.
    let added = AddedIds::default();
    let body = async {
        // Optimistic acquire: adds the best candidate and returns Pending; observe checks it below.
        let hash = match engine.acquire(req.clone()).await {
            debridmoviemapper::acquire::AcquireOutcome::Pending(h)
            | debridmoviemapper::acquire::AcquireOutcome::Acquired(h) => h,
            other => panic!("[{label}] unexpected acquire outcome: {other:?}"),
        };
        eprintln!("[{label}] acquire outcome hash: {hash}");

        assert!(
            observe_until_verified(&engine, &provider, &store, &added, tmdb_id, &hash).await,
            "[{label}] Sintel should verify via observe within the poll window"
        );

        // Build the VFS from the acquired torrent alone, the way the scan loop builds it: its files
        // placed with the request its record was fetched for and what the record holds of them
        // (`placing::place_torrent`), shown under the title it was fetched for while none is
        // placed, with the selection map `observe` wrote, and assert it lands under Movies/.
        let selection: debridmoviemapper::vfs::SelectionMap =
            store.all_selection().await.into_iter().collect();
        assert!(
            selection
                .values()
                .any(|e| e.hash.eq_ignore_ascii_case(&hash)),
            "[{label}] observe should write a selection entry for the verified torrent {hash}"
        );
        let torrents = provider
            .get_torrents()
            .await
            .expect("get_torrents for VFS build");
        record_owned_ids(&store, &torrents, &added, tmdb_id).await;
        let record = store.get_torrent(hash.clone()).await;
        let request = record.as_ref().and_then(|rec| {
            let fetched_for = rec.fetched_for?;
            Some(rec.copy_of(fetched_for.kind, fetched_for.tmdb_id)?.request)
        });
        let known = record
            .as_ref()
            .and_then(TorrentRecord::placed)
            .unwrap_or(Placed {
                titles: Vec::new(),
                files: Vec::new(),
            });
        let tmdb_down = std::sync::atomic::AtomicBool::new(false);
        let mut acquired = Vec::new();
        for t in torrents
            .iter()
            .filter(|t| t.hash.eq_ignore_ascii_case(&hash))
        {
            let info = provider
                .get_torrent_info(&t.id)
                .await
                .expect("get_torrent_info for the acquired torrent");
            let numberings = Default::default();
            let placing = place_torrent(
                &info,
                request.as_ref(),
                &known,
                &[],
                &numberings,
                &tmdb,
                &tmdb_down,
            );
            let placed = match placing.await {
                Placing::Done(placed) => placed,
                Placing::TmdbUnavailable => {
                    panic!("[{label}] placing Sintel's copy {hash} asked TMDB, which failed")
                }
                Placing::SizesUnknown => unreachable!("no correction was given"),
            };
            let fallback = match fetched_title(&store, &hash).await {
                Some(m) => m,
                None => fallback_metadata(&info),
            };
            acquired.push(ShownTorrent {
                info,
                placed,
                fallback,
            });
        }
        assert!(
            !acquired.is_empty(),
            "[{label}] the acquired torrent {hash} should be listed by the provider"
        );
        let vfs = DebridVfs::build_placed(acquired, &selection, EpisodeNames::Original);
        assert!(
            movies_has_torrent(&vfs.root, &hash),
            "[{label}] Sintel ({hash}) should appear under Movies/ after verify"
        );
        eprintln!("[{label}] Sintel appears in Movies/ via VFS ✓");
    };

    // Cleanup, also after a failed assertion: delete the owned torrents the body saw listed by id,
    // then every torrent the engine recorded as owned by hash, then the temp store.
    let cleanup = async {
        let owned: Vec<String> = counted_records(&store)
            .await
            .into_iter()
            .map(|(h, _)| h)
            .collect();
        common::delete_ids_then_sweep(&provider, &common::added_ids(&added), &owned).await;
        remove_temp_store(&dbp);
    };
    with_cleanup(body, cleanup).await;
}

/// [`run_move`] on the `kind` provider, or a skip line for `test` when its token is unset.
async fn move_on(kind: ProviderKind, test: &str) {
    let _live = LIVE_ACCOUNT.lock().await;
    let Some(token) = common::provider_token(kind, test) else {
        return;
    };
    run_move(kind, token, common::label(kind)).await;
}

#[tokio::test]
#[ignore]
async fn lifecycle_move_brings_sintel_over_real_debrid() {
    move_on(
        ProviderKind::RealDebrid,
        "lifecycle_move_brings_sintel_over_real_debrid",
    )
    .await;
}

#[tokio::test]
#[ignore]
async fn lifecycle_move_brings_sintel_over_torbox() {
    move_on(
        ProviderKind::TorBox,
        "lifecycle_move_brings_sintel_over_torbox",
    )
    .await;
}

/// One run of a move to another account (`account_move::run_once`) on one provider, as the account
/// in `.env` were the new one: a scratch store with Sintel on a list and its release waiting in a
/// move's state, and the service's state built over it, which holds the one provider client the
/// test makes. The run should add the release, record it as a copy still being checked and count
/// one release handled. It never starts a move, so nothing of the account but this release is
/// touched, and the cleanup deletes only Sintel.
async fn run_move(kind: ProviderKind, provider_token: String, label: &str) {
    use debridmoviemapper::account_move::{
        load_state, plan, run_once, save_state, MoveItem, MoveState,
    };
    let tmdb = common::tmdb_client();
    let (store, dbp) = open_temp_store("move", label);
    let mut settings = debridmoviemapper::settings::Settings::default();
    settings.debrid.provider = Some(
        match kind {
            ProviderKind::RealDebrid => "realdebrid",
            ProviderKind::TorBox => "torbox",
        }
        .to_string(),
    );
    settings.debrid.token = Some(provider_token.clone());
    settings.tmdb.api_key = common::token("TMDB_API_KEY");
    let app = debridmoviemapper::app_state::AppState::build(
        store.clone(),
        &settings,
        debridmoviemapper::config::EnvOnly::from_parts(None, None, None, None, None),
    )
    .expect("the service's state builds");
    // The holder's one client, wrapped where the holder holds it: the wrapper records the id of
    // every add the run makes, so the cleanup deletes by id whatever a listing shows (TorBox's can
    // lag an add), and it refuses a delete of anything the run did not add.
    let client = app
        .connections
        .provider
        .get()
        .expect("the holder holds the provider's client");
    let recorder = Arc::new(common::OwnAddsOnlyProvider::new(client.clone()));
    app.connections.provider.set(Some(recorder.clone()));
    let provider = app.provider.clone();
    let scraper = scraper_for(kind, &provider_token);

    let imdb = common::SINTEL_IMDB;
    let tmdb_id = match tmdb.find_by_imdb(imdb).await {
        Ok(Some((id, MediaType::Movie))) => id,
        other => panic!("[{label}] TMDB did not find Sintel's film for {imdb}: {other:?}"),
    };
    let now = debridmoviemapper::now_unix_secs();
    store
        .apply_list_changes(
            vec![ListChange::Add(new_entry(
                "a1a1a1a1a1a1a1a1",
                MediaType::Movie,
                tmdb_id,
                EntryOrigin::Ui,
                now,
                false,
            ))],
            now,
        )
        .await
        .expect("apply_list_changes (add)");
    // The item as `plan` notes it: Sintel's record as the old account held it, a copy DMM fetched
    // for the film, which the move writes in the new account as it was.
    let record = TorrentRecord::single_title(&TitleCopy {
        request: debridmoviemapper::store::AcquireRequest {
            imdb_id: imdb.to_string(),
            tmdb_id,
            kind: MediaKind::Movie,
            season: None,
            episode: None,
            original_language: Some("en".into()),
            spoken_languages: Some(vec!["en".into()]),
            metadata: debridmoviemapper::vfs::MediaMetadata {
                title: "Sintel".into(),
                year: Some("2010".into()),
                media_type: MediaType::Movie,
                external_id: Some(format!("tmdb:{tmdb_id}")),
            },
        },
        origin: debridmoviemapper::torrents::Origin::Fetched,
        added_at: now,
        status: OwnedStatus::Verified,
        provides: Vec::new(),
        quality: None,
    });
    let mut items = plan(
        &[(SINTEL_HASH.to_string(), record)],
        &[(MediaType::Movie, tmdb_id)].into(),
    )
    .items;
    assert_eq!(items.len(), 1, "[{label}] the plan notes Sintel");
    let item: MoveItem = items.remove(0);
    assert!(item.record.is_some(), "[{label}] with its record");
    save_state(
        &store,
        &MoveState {
            waiting: vec![item],
            ..MoveState::default()
        },
    )
    .await
    .expect("save_state");
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_test_writer()
        .try_init();
    // A Sintel copy an earlier run left would count as already in the account, and nothing would
    // be added. The wrapper would refuse its delete, so the clean goes to the client itself.
    common::preclean_sintel_candidates(&client, scraper.as_ref()).await;

    let added = AddedIds::default();
    let body = async {
        assert_eq!(run_once(&app).await, 1, "[{label}] one release handled");
        assert_eq!(
            recorder.added().len(),
            1,
            "[{label}] the run added one torrent"
        );
        assert!(recorder.refused().is_empty(), "[{label}] nothing refused");
        let rec = store
            .get_torrent(SINTEL_HASH.to_string())
            .await
            .filter(TorrentRecord::counts)
            .unwrap_or_else(|| panic!("[{label}] the brought-over release is recorded"));
        assert_eq!(
            rec.status,
            OwnedStatus::Pending,
            "[{label}] still being checked"
        );
        assert_eq!(rec.primary().map(|t| t.tmdb_id), Some(tmdb_id));
        assert!(store.all_staging_intents().await.is_empty());
        let state = load_state(&store).await.expect("load_state").unwrap();
        assert_eq!(state.waiting.len(), 1, "[{label}] it waits for its check");
        if let Err(why) = common::poll_until_listed(
            || async {
                let ids = find_ids_by_hash(&provider, SINTEL_HASH).await?;
                for id in &ids {
                    common::record_added_id(&added, id);
                }
                Ok::<_, reqwest::Error>(ids)
            },
            16,
            Duration::from_secs(2),
        )
        .await
        {
            panic!("[{label}] Sintel should be in the account: {why}");
        }
        eprintln!("[{label}] a move's run brought Sintel into the account ✓");
    };
    let cleanup = async {
        // Every id the run's adds returned, and any other a listing showed for Sintel's hash.
        let mut ids = recorder.added();
        for id in common::added_ids(&added) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        common::delete_added_then_sweep(&client, &ids, &[SINTEL_HASH.to_string()]).await;
        remove_temp_store(&dbp);
    };
    with_cleanup(body, cleanup).await;
}

/// [`run_watchlist`] on the `kind` provider, or a skip line for `test` when its token is unset.
async fn watchlist_on(kind: ProviderKind, test: &str) {
    let _live = LIVE_ACCOUNT.lock().await;
    let Some(token) = common::provider_token(kind, test) else {
        return;
    };
    run_watchlist(kind, token, common::label(kind)).await;
}

#[tokio::test]
#[ignore]
async fn lifecycle_watchlist_sintel_real_debrid() {
    watchlist_on(
        ProviderKind::RealDebrid,
        "lifecycle_watchlist_sintel_real_debrid",
    )
    .await;
}

#[tokio::test]
#[ignore]
async fn lifecycle_watchlist_sintel_torbox() {
    watchlist_on(ProviderKind::TorBox, "lifecycle_watchlist_sintel_torbox").await;
}

/// The id of the one user in [`run_watchlist`]'s store.
const ADMIN_ID: &str = "a1b2c3d4e5f60718";

/// Fetch Sintel because a user listed it, and delete it once the entry is gone: finish setup with
/// one admin, put Sintel on the admin's list, let `reconcile_wanted` fetch it and `observe` verify
/// it, take the entry off, and let `reconcile_wanted` remove the copy with a removal delay of 0.
///
/// The removing run deletes every listed torrent whose record holds a title whose removal is due
/// and no title that is kept (`tasks::plan_reconcile_ops`, `execute_remove`), and it takes the
/// records from the store alone. So the store is new and empty, nothing mirrors the account into it (the
/// test runs no scan tick, account mirror, dedup, upgrade or selection pass), and a guard right
/// before the removing run checks that the store holds the one Sintel copy the first run fetched
/// and nothing else. Before the guard, a run with a removal delay of a day must delete nothing.
///
/// Everything but the pre-clean goes through [`common::OwnAddsOnlyProvider`], seeded with a listing
/// taken right after the pre-clean: the engine, the three reconcile runs, the `observe` loop and
/// the cleanup can delete, or select files on, only an id that an add of this run returned and that
/// no listing had shown before that add. The test asserts that the removing run's deletes are
/// exactly the fetched copy's listed ids (a listing that leaves the copy out proves nothing, since
/// `execute_remove` then deletes nothing and still forgets the record), and that the wrapper
/// refused and adopted nothing.
async fn run_watchlist(kind: ProviderKind, provider_token: String, label: &str) {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_test_writer()
        .try_init();
    let tmdb = common::tmdb_client();
    // Removing what an earlier run left is the pre-clean's job, so it alone uses the plain provider.
    let plain = common::client(kind, provider_token.clone());
    let own_adds = Arc::new(common::OwnAddsOnlyProvider::new(plain.clone()));
    let provider: Arc<dyn DebridProvider> = own_adds.clone();
    let scraper = scraper_for(kind, &provider_token);
    let (store, dbp) = open_temp_store("lifecycle_watchlist", label);
    // Checked before the cleanup is armed: the cleanup sweeps the hashes of the store's Sintel
    // records, so it must never run over a store this test did not start empty.
    assert!(
        counted_records(&store).await.is_empty() && store.setup_finished_at().await.is_none(),
        "[{label}] the test's store must start empty"
    );
    let engine = acquisition_engine(&provider, &scraper, &tmdb, &store);
    // A zero idle window: with nothing read through this process, the library counts as idle at
    // once, so the removal isn't deferred.
    let read_activity = Arc::new(ReadActivity::new());
    // The runs' configuration: every setting at its default, as the engine's, but a removal delay
    // of 0; and the same with a day's delay.
    let with_delay = |secs: u64| {
        let mut config = (*test_config().get()).clone();
        config.watchlist.removal_delay_secs = secs;
        config
    };
    let config = with_delay(0);
    let a_day = with_delay(86_400);
    let gate = debridmoviemapper::account_move::RunGate::default();
    // Asked only for a title TMDB gives no IMDB id, which Sintel is not.
    let cinemeta = debridmoviemapper::cinemeta::CinemetaClient::new().expect("a Cinemeta client");
    let run = || WatchlistRun {
        now: debridmoviemapper::now_unix_secs(),
        config: &config,
        gate: &gate,
        cinemeta: &cinemeta,
    };

    let imdb = common::SINTEL_IMDB;
    let tmdb_id = match tmdb.find_by_imdb(imdb).await {
        Ok(Some((id, MediaType::Movie))) => id,
        Ok(Some((id, other))) => {
            panic!("[{label}] TMDB gives Sintel ({imdb}) as {other:?} {id}, not as a movie")
        }
        Ok(None) => panic!("[{label}] TMDB found no title for Sintel's IMDB id {imdb}"),
        Err(e) => panic!("[{label}] TMDB find_by_imdb({imdb}) failed: {e}"),
    };

    // Delete any Sintel copy an earlier, interrupted run left: the reconcile job's acquire would
    // skip it as already in the account and add another release.
    common::preclean_sintel_candidates(&plain, scraper.as_ref()).await;
    // Seed the wrapper with every id in the account before this run adds anything, so an add that
    // returns one of them (TorBox's answer to an add of a hash already there) is adopted, and the
    // torrent stays one this run may not change. Nothing is added yet, so a failure needs no
    // cleanup.
    provider.get_torrents().await.unwrap_or_else(|e| {
        panic!("[{label}] the listing that seeds the test provider failed: {e}")
    });

    // The ids of the listed torrents of the store's Sintel records that the body sees, and the hash
    // of the copy the first reconcile run fetched: the removing run drops that copy's owned record,
    // so after it the store alone can't tell the cleanup which hash to sweep.
    let added = AddedIds::default();
    let fetched: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let body = async {
        // 1. Finish setup: one admin, no entries.
        let now = debridmoviemapper::now_unix_secs();
        let admin = UserRecord {
            id: ADMIN_ID.to_string(),
            name: "admin".to_string(),
            role: Role::Admin,
            password_hash: Some("unused: nobody signs in to this store".to_string()),
            jellyfin_user_id: None,
            jellyfin_username: None,
            created_at: now,
            tracking_since: None,
            credentials_version: 0,
        };
        let committed = store
            .commit_setup(SetupCommit {
                users: vec![admin],
                entries: Vec::new(),
                watch: Vec::new(),
                leaving: Vec::new(),
                direct_add_user: ADMIN_ID.to_string(),
                webhook_secret: "lifecycle-test".to_string(),
                now,
            })
            .await
            .expect("commit_setup");
        assert!(committed, "[{label}] setup should finish on a new store");

        // 2. Sintel goes on the admin's list.
        store
            .apply_list_changes(
                vec![ListChange::Add(new_entry(
                    ADMIN_ID,
                    MediaType::Movie,
                    tmdb_id,
                    EntryOrigin::Ui,
                    now,
                    false,
                ))],
                now,
            )
            .await
            .expect("apply_list_changes (add)");

        // 3. The reconcile job fetches it.
        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &read_activity,
            Duration::ZERO,
            run(),
        )
        .await;
        let listing = provider
            .get_torrents()
            .await
            .expect("get_torrents after the fetch");
        record_owned_ids(&store, &listing, &added, tmdb_id).await;
        let owned = counted_records(&store).await;
        let hash = match owned.as_slice() {
            [(hash, rec)] if holds_only_the_film(rec, tmdb_id) => hash.clone(),
            _ => panic!(
                "[{label}] the first reconcile run should record one owned copy, of Sintel (tmdb \
                 {tmdb_id}); the store holds {}",
                describe_owned(&owned)
            ),
        };
        *fetched.lock().unwrap_or_else(|e| e.into_inner()) = Some(hash.clone());
        eprintln!("[{label}] the reconcile run fetched Sintel as {hash} ✓");

        // 4. observe verifies it.
        assert!(
            observe_until_verified(&engine, &provider, &store, &added, tmdb_id, &hash).await,
            "[{label}] Sintel ({hash}) should verify via observe within the poll window"
        );
        eprintln!("[{label}] observe verified it ✓");

        // The reconcile job removes no torrent in the account whose files DMM has not read yet
        // (`keeping::list_rule_removals`). The scan loop places a fetched torrent's files when it
        // first sees it complete, but a scan tick also mirrors the account into the store, so this
        // test places only its own copy's files, as a tick would: the file the fetch checked is a
        // copy of the film it was fetched for, with no TMDB search (`placing::place_torrent`).
        let ids = common::poll_until_listed(
            || find_ids_by_hash(&provider, &hash),
            16,
            Duration::from_secs(2),
        )
        .await
        .unwrap_or_else(|why| panic!("[{label}] the verified copy {hash} should be listed: {why}"));
        let mut infos = Vec::new();
        for id in &ids {
            common::record_added_id(&added, id);
            let info = torrent_info_retrying_not_found(
                provider.as_ref(),
                id,
                &common::INFO_NOT_FOUND_BACKOFF,
            )
            .await
            .unwrap_or_else(|e| panic!("[{label}] get_torrent_info({id}) failed: {e}"));
            infos.push(info);
        }
        let rec = store
            .get_torrent(hash.clone())
            .await
            .unwrap_or_else(|| panic!("[{label}] Sintel's copy {hash} should have a record"));
        let request = rec
            .fetched_for
            .and_then(|f| rec.copy_of(f.kind, f.tmdb_id))
            .unwrap_or_else(|| {
                panic!("[{label}] Sintel's copy {hash} should hold the film it was fetched for")
            })
            .request;
        let unread = Placed {
            titles: Vec::new(),
            files: Vec::new(),
        };
        let tmdb_down = std::sync::atomic::AtomicBool::new(false);
        let numberings = Default::default();
        let placing = place_torrent(
            &infos[0],
            Some(&request),
            &unread,
            &[],
            &numberings,
            &tmdb,
            &tmdb_down,
        );
        let placed = match placing.await {
            Placing::Done(placed) => placed,
            Placing::TmdbUnavailable => {
                panic!("[{label}] placing Sintel's copy {hash} asked TMDB, which failed")
            }
            Placing::SizesUnknown => unreachable!("no correction was given"),
        };
        assert!(
            placed
                .files
                .iter()
                .any(|f| f.placement == Placement::Film { tmdb_id }),
            "[{label}] a file of Sintel's copy {hash} should be placed as the film: {placed:?}"
        );
        let placed_files = store
            .update_torrent(hash.clone(), move |rec| {
                rec.titles = placed.titles;
                rec.files = Files::Read(placed.files);
                true
            })
            .await
            .expect("update_torrent");
        assert!(
            placed_files,
            "[{label}] Sintel's copy {hash} should still have its record"
        );

        // 5. The entry comes off the list, and the title starts leaving.
        let left_at = debridmoviemapper::now_unix_secs();
        store
            .apply_list_changes(
                vec![ListChange::Remove {
                    user_id: ADMIN_ID.to_string(),
                    media_type: MediaType::Movie,
                    tmdb_id,
                    reason: LeftReason::Removed,
                }],
                left_at,
            )
            .await
            .expect("apply_list_changes (remove)");
        assert!(
            store
                .all_leaving()
                .await
                .iter()
                .any(|(mt, id, _)| *mt == MediaType::Movie && *id == tmdb_id),
            "[{label}] Sintel should have a leaving time once its entry is removed"
        );
        eprintln!("[{label}] the entry is removed and Sintel is leaving ✓");

        // The delay holds the removal back: Sintel left its list just now, so a run with a day's
        // delay keeps the copy and deletes nothing.
        let deletes_before = own_adds.deleted();
        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &read_activity,
            Duration::ZERO,
            WatchlistRun {
                config: &a_day,
                ..run()
            },
        )
        .await;
        assert!(
            store
                .get_torrent(hash.clone())
                .await
                .is_some_and(|rec| rec.counts()),
            "[{label}] a run with a removal delay of 86400 s should keep Sintel's owned record"
        );
        let ids = common::poll_until_listed(
            || find_ids_by_hash(&provider, &hash),
            16,
            Duration::from_secs(2),
        )
        .await
        .unwrap_or_else(|why| {
            panic!(
                "[{label}] a run with a removal delay of 86400 s should leave Sintel's copy {hash} \
                 listed: {why}"
            )
        });
        for id in &ids {
            common::record_added_id(&added, id);
        }
        assert_eq!(
            own_adds.deleted(),
            deletes_before,
            "[{label}] a run with a removal delay of 86400 s should delete nothing"
        );
        eprintln!("[{label}] a run with a removal delay of a day keeps it ✓");

        // 6. The guard: the removing run deletes every copy the store owns of a title it removes,
        // so it is reached only while the store holds exactly the Sintel copy the first run
        // fetched, listed under ids this run's adds returned. A failure here panics before it, and
        // the cleanup still runs.
        let owned = counted_records(&store).await;
        let recorded = fetched.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(
            matches!(
                owned.as_slice(),
                [(h, rec)] if Some(h) == recorded.as_ref() && holds_only_the_film(rec, tmdb_id)
            ),
            "[{label}] refusing the removing run: the store must hold exactly the Sintel copy \
             {recorded:?} the first run fetched, but holds {}",
            describe_owned(&owned)
        );
        let added_by_run = own_adds.added();
        assert!(
            ids.iter().all(|id| added_by_run.contains(id)),
            "[{label}] refusing the removing run: Sintel's copy {hash} is listed as {ids:?}, but \
             this run's adds returned {added_by_run:?}"
        );
        let deletes_before_removal = own_adds.deleted().len();
        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &read_activity,
            Duration::ZERO,
            run(),
        )
        .await;
        // A listing without the hash proves nothing on its own: with the copy missing from its own
        // listing, the removing run deletes nothing and still forgets the record. So the deletes it
        // made are checked, through the wrapper that made them.
        let mut removed = own_adds.deleted().split_off(deletes_before_removal);
        removed.sort();
        // The removing run deleted these, whether or not the assertion below passes; the cleanup
        // needn't delete them again (TorBox answers that with a 500).
        for id in &removed {
            common::forget_added_id(&added, id);
        }
        let mut expected = ids.clone();
        expected.sort();
        assert_eq!(
            removed, expected,
            "[{label}] the removing run should delete Sintel's copy {hash} under each id it is \
             listed as"
        );
        if let Err(why) = common::poll_until_gone(
            || find_ids_by_hash(&provider, &hash),
            16,
            Duration::from_secs(2),
        )
        .await
        {
            panic!("[{label}] Sintel's copy {hash} should leave the listing once deleted: {why}");
        }
        let owned = counted_records(&store).await;
        assert!(
            owned.is_empty(),
            "[{label}] the removing run should drop Sintel's owned record; the store holds {}",
            describe_owned(&owned)
        );
        eprintln!("[{label}] the removing run deleted it ✓");
        assert!(
            own_adds.refused().is_empty(),
            "[{label}] the test provider refused to change {:?}, which this run did not add",
            own_adds.refused()
        );
        assert!(
            own_adds.adopted().is_empty(),
            "[{label}] an add returned {:?}, which a listing showed before this run added it",
            own_adds.adopted()
        );
    };

    // Cleanup, also after a failed assertion, through the wrapper: delete by id the torrents of the
    // store's Sintel records the body saw listed, then sweep by hash those records and the copy the
    // first run fetched, then the temp store. A record for any other title is left alone: the guard
    // would not let the removing run touch it, so neither does the cleanup.
    let cleanup = async {
        let mut hashes = movie_hashes(&counted_records(&store).await, tmdb_id);
        let recorded = fetched.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(h) = recorded {
            if !hashes.contains(&h) {
                hashes.push(h);
            }
        }
        common::delete_ids_then_sweep(&provider, &common::added_ids(&added), &hashes).await;
        remove_temp_store(&dbp);
    };
    with_cleanup(body, cleanup).await;
}

/// A new, empty store in the temp directory for `test` on `label`'s provider, and its path. A file
/// an earlier run with the same process id left at that path is deleted first, so the store never
/// starts with another run's records.
fn open_temp_store(test: &str, label: &str) -> (Store, PathBuf) {
    let mut path = std::env::temp_dir();
    path.push(format!("dmm_{test}_{label}_{}.redb", std::process::id()));
    remove_temp_store(&path);
    let store = Store::open(path.to_str().unwrap()).unwrap();
    (store, path)
}

/// Delete a store [`open_temp_store`] made, and the `.corrupt` copy `Store::open` may set aside.
fn remove_temp_store(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{}.corrupt", path.display()));
}

/// The acquisition engine the service builds, over `store`: `scraper`, TMDB's title check, the
/// HTTP probe and the default preferences, with 5 add attempts, a 30-minute stall timeout and a
/// 10-minute dead timeout.
fn acquisition_engine(
    provider: &Arc<dyn DebridProvider>,
    scraper: &Arc<dyn Scraper>,
    tmdb: &Arc<TmdbClient>,
    store: &Store,
) -> AcquisitionEngine {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let validator: Arc<dyn TitleValidator> = Arc::new(TmdbTitleValidator { tmdb: tmdb.clone() });
    let prober: Arc<dyn Prober> = Arc::new(HttpProber { http });
    AcquisitionEngine::new(
        provider.clone(),
        scraper.clone(),
        validator,
        prober,
        store.clone(),
        test_config(),
    )
}

/// Every setting at its default: 5 add attempts, a 30 min stall timeout and a 10 min dead timeout.
/// The token and key are never read.
fn test_config() -> debridmoviemapper::config::ConfigHandle {
    debridmoviemapper::config::ConfigHandle::new(
        debridmoviemapper::config::Config::from_parts(
            None,
            Some("unused".into()),
            Some("unused".into()),
            None,
            None,
            None,
        )
        .unwrap(),
    )
}

/// Drive `observe` over a fresh listing every 2 s, for up to 20 listings, until it has settled the
/// record of the torrent `hash` as `Verified`. Each listing's ids of the torrents of the store's
/// records for the movie `tmdb_id` go into `added`, and the ids of torrents `observe` deleted come
/// out of it.
/// Sintel is a small, widely-cached torrent, so it should verify within a few listings. Returns
/// whether it verified.
async fn observe_until_verified(
    engine: &AcquisitionEngine,
    provider: &Arc<dyn DebridProvider>,
    store: &Store,
    added: &AddedIds,
    tmdb_id: u64,
    hash: &str,
) -> bool {
    for _ in 0..20 {
        let torrents = provider.get_torrents().await.expect("get_torrents");
        record_owned_ids(store, &torrents, added, tmdb_id).await;
        let deleted = engine.observe(&torrents).await;
        forget_deleted_ids(&torrents, &deleted, added);
        if matches!(
            store.get_torrent(hash.to_string()).await.map(|r| r.status),
            Some(OwnedStatus::Verified)
        ) {
            return true;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    false
}

/// The records of the torrents the store counts as part of the library, one per torrent.
async fn counted_records(store: &Store) -> Vec<(String, TorrentRecord)> {
    store
        .all_torrents()
        .await
        .into_iter()
        .filter(|(_, rec)| rec.counts())
        .collect()
}

/// The title the torrent `hash` was fetched for, as the tree names it: the held title its record's
/// `fetched_for` names.
async fn fetched_title(store: &Store, hash: &str) -> Option<MediaMetadata> {
    let rec = store.get_torrent(hash.to_string()).await?;
    let fetched_for = rec.fetched_for?;
    rec.titles
        .iter()
        .find(|t| t.kind == fetched_for.kind && t.tmdb_id == fetched_for.tmdb_id)
        .map(HeldTitle::metadata)
}

/// Whether `rec` holds the movie `tmdb_id` and nothing else, as one copy of it.
fn holds_only_the_film(rec: &TorrentRecord, tmdb_id: u64) -> bool {
    matches!(rec.titles.as_slice(), [t] if t.kind == MediaKind::Movie && t.tmdb_id == tmdb_id)
}

/// The store's records as `hash (tmdb ids, status)`, for a failure message.
fn describe_owned(owned: &[(String, TorrentRecord)]) -> String {
    if owned.is_empty() {
        return "no owned record".to_string();
    }
    owned
        .iter()
        .map(|(hash, rec)| {
            let ids: Vec<u64> = rec.titles.iter().map(|t| t.tmdb_id).collect();
            format!("{hash} (tmdb {ids:?}, {:?})", rec.status)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The hashes of the records in `owned` that hold the movie `tmdb_id`, in `owned`'s order.
fn movie_hashes(owned: &[(String, TorrentRecord)], tmdb_id: u64) -> Vec<String> {
    owned
        .iter()
        .filter(|(_, rec)| rec.holds(MediaKind::Movie, tmdb_id))
        .map(|(hash, _)| hash.clone())
        .collect()
}

/// Record in `added` the id of every listed torrent that carries the hash of one of the test's own
/// (fresh) store's records for the movie `tmdb_id` (Sintel's, in these tests).
async fn record_owned_ids(
    store: &debridmoviemapper::store::Store,
    torrents: &[debridmoviemapper::rd_client::Torrent],
    added: &AddedIds,
    tmdb_id: u64,
) {
    let hashes = movie_hashes(&counted_records(store).await, tmdb_id);
    for t in torrents
        .iter()
        .filter(|t| hashes.iter().any(|h| t.hash.eq_ignore_ascii_case(h)))
    {
        common::record_added_id(added, &t.id);
    }
}

/// Forget from `added` the id of every listed torrent (in the `torrents` `observe` was given) whose
/// hash is in `deleted`, the hashes `observe` returned as deleted (it deletes a rejected release
/// under every listing id), so the cleanup doesn't delete them again.
fn forget_deleted_ids(
    torrents: &[debridmoviemapper::rd_client::Torrent],
    deleted: &std::collections::HashSet<String>,
    added: &AddedIds,
) {
    for t in torrents
        .iter()
        .filter(|t| deleted.contains(&t.hash.to_ascii_lowercase()))
    {
        common::forget_added_id(added, &t.id);
    }
}

// --- Offline checks of the helpers above and in `common` (no network; plain `cargo test`) ---

fn media(hash: &str, path: &str) -> VfsNode {
    VfsNode::MediaFile {
        file_size: 1,
        locator: debridmoviemapper::provider::FileLocator {
            hash: hash.to_string(),
            torrent_id: "1".to_string(),
            file_id: 1,
            file_path: path.to_string(),
            link: None,
        },
    }
}

fn dir(children: Vec<(&str, VfsNode)>) -> VfsNode {
    VfsNode::Directory {
        children: children
            .into_iter()
            .map(|(name, node)| (name.to_string(), node))
            .collect(),
    }
}

#[test]
fn movies_has_torrent_needs_that_torrent_under_movies() {
    // Another title's .mp4 under Movies/, and the acquired torrent under Shows/: any-.mp4 passes,
    // but the acquired torrent is not under Movies/.
    let root = dir(vec![
        (
            "Movies",
            dir(vec![(
                "Other (2010)",
                dir(vec![("other.mp4", media("aaaa", "other.mp4"))]),
            )]),
        ),
        (
            "Shows",
            dir(vec![(
                "Sintel",
                dir(vec![("sintel.mp4", media("BBBB", "sintel.mp4"))]),
            )]),
        ),
    ]);
    assert!(vfs_has_media_file(&root, ".mp4"));
    assert!(!movies_has_torrent(&root, "bbbb"));

    let root = dir(vec![(
        "Movies",
        dir(vec![(
            "Sintel (2010)",
            dir(vec![("sintel.mp4", media("BBBB", "sintel.mp4"))]),
        )]),
    )]);
    assert!(
        movies_has_torrent(&root, "bbbb"),
        "the hash comparison ignores case"
    );
}

#[tokio::test]
async fn with_cleanup_runs_cleanup_when_the_body_panics() {
    use futures_util::FutureExt;
    use std::sync::atomic::{AtomicBool, Ordering};

    let cleaned = AtomicBool::new(false);
    let outcome = std::panic::AssertUnwindSafe(with_cleanup::<()>(
        async { panic!("an assertion in the body failed") },
        async { cleaned.store(true, Ordering::SeqCst) },
    ))
    .catch_unwind()
    .await;
    assert!(outcome.is_err(), "the body's panic should propagate");
    assert!(
        cleaned.load(Ordering::SeqCst),
        "cleanup should run although the body panicked"
    );
}

#[tokio::test(start_paused = true)]
async fn poll_until_listed_waits_for_a_late_listing() {
    let calls = std::cell::Cell::new(0u32);
    let ids = common::poll_until_listed(
        || {
            calls.set(calls.get() + 1);
            let n = calls.get();
            async move {
                match n {
                    1 => Err("HTTP 500".to_string()),
                    2 => Ok(Vec::new()),
                    _ => Ok(vec!["42".to_string()]),
                }
            }
        },
        16,
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(ids, Ok(vec!["42".to_string()]));
    assert_eq!(calls.get(), 3, "polling stops once the torrent is listed");
}

#[tokio::test(start_paused = true)]
async fn poll_until_listed_says_when_the_torrent_was_missing() {
    let err = common::poll_until_listed(
        || async { Ok::<_, String>(Vec::new()) },
        3,
        Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(err.contains("missing from all 3 listings"), "{err}");
    assert!(!err.contains("errored"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn poll_until_listed_says_when_the_listing_errored() {
    let err = common::poll_until_listed(
        || async { Err::<Vec<String>, _>("HTTP 503") },
        3,
        Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(err.contains("all 3 listings errored"), "{err}");
    assert!(err.contains("HTTP 503"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn poll_until_listed_reports_both_outcomes_when_they_mix() {
    let calls = std::cell::Cell::new(0u32);
    let err = common::poll_until_listed(
        || {
            calls.set(calls.get() + 1);
            let n = calls.get();
            async move {
                if n.is_multiple_of(2) {
                    Err("HTTP 502".to_string())
                } else {
                    Ok(Vec::new())
                }
            }
        },
        4,
        Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(err.contains("missing from 2 listings"), "{err}");
    assert!(err.contains("2 listings errored"), "{err}");
    assert!(err.contains("HTTP 502"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn poll_until_listed_waits_at_most_its_window() {
    let start = tokio::time::Instant::now();
    let _ = common::poll_until_listed(
        || async { Ok::<_, String>(Vec::new()) },
        16,
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(start.elapsed(), Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn poll_until_gone_waits_for_a_late_delete() {
    let calls = std::cell::Cell::new(0u32);
    let gone = common::poll_until_gone(
        || {
            calls.set(calls.get() + 1);
            let n = calls.get();
            async move {
                match n {
                    1 => Ok(vec!["42".to_string()]),
                    2 => Err("HTTP 500".to_string()),
                    _ => Ok(Vec::new()),
                }
            }
        },
        16,
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(gone, Ok(()));
    assert_eq!(
        calls.get(),
        3,
        "polling stops once a listing leaves the torrent out"
    );
}

#[tokio::test(start_paused = true)]
async fn poll_until_gone_says_what_was_still_listed() {
    let err = common::poll_until_gone(
        || async { Ok::<_, String>(vec!["42".to_string()]) },
        3,
        Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(err.contains("still listed in all 3 listings"), "{err}");
    assert!(err.contains("42"), "{err}");
    assert!(!err.contains("errored"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn poll_until_gone_never_takes_an_erroring_listing_for_gone() {
    let err = common::poll_until_gone(
        || async { Err::<Vec<String>, _>("HTTP 503") },
        3,
        Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(err.contains("all 3 listings errored"), "{err}");
    assert!(err.contains("HTTP 503"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn poll_until_gone_reports_both_outcomes_when_they_mix() {
    let calls = std::cell::Cell::new(0u32);
    let err = common::poll_until_gone(
        || {
            calls.set(calls.get() + 1);
            let n = calls.get();
            async move {
                if n.is_multiple_of(2) {
                    Err("HTTP 502".to_string())
                } else {
                    Ok(vec![n.to_string()])
                }
            }
        },
        4,
        Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(err.contains("still listed in 2 listings"), "{err}");
    assert!(err.contains("[\"3\"]"), "the last listing's ids: {err}");
    assert!(err.contains("2 listings errored"), "{err}");
    assert!(err.contains("HTTP 502"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn poll_until_gone_waits_at_most_its_window() {
    let start = tokio::time::Instant::now();
    let _ = common::poll_until_gone(
        || async { Ok::<_, String>(vec!["42".to_string()]) },
        16,
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(start.elapsed(), Duration::from_secs(30));
}

// --- Offline checks of `common::OwnAddsOnlyProvider` (what the watchlist test may change) ---

/// A provider with no account behind it. Its listing holds the ids [`list`](Self::list) last set.
/// Each add returns the id [`add_returns`](Self::add_returns) last set, once, else the next id
/// ("1", "2", ...), as TorBox returns an existing torrent's id for an add of a hash already in the
/// account. It records every id it is asked to delete or to select files on. With `fail_adds`
/// every add fails, and with `fail_deletes` every delete.
#[derive(Debug, Default)]
struct FakeAccount {
    adds: std::sync::atomic::AtomicU32,
    listed: std::sync::Mutex<Vec<String>>,
    next_add_id: std::sync::Mutex<Option<String>>,
    deleted: std::sync::Mutex<Vec<String>>,
    selected: std::sync::Mutex<Vec<String>>,
    fail_adds: bool,
    fail_deletes: bool,
}

impl FakeAccount {
    fn list(&self, ids: &[&str]) {
        *self.listed.lock().unwrap() = ids.iter().map(|id| id.to_string()).collect();
    }

    fn add_returns(&self, id: &str) {
        *self.next_add_id.lock().unwrap() = Some(id.to_string());
    }

    fn deleted(&self) -> Vec<String> {
        self.deleted.lock().unwrap().clone()
    }

    fn selected(&self) -> Vec<String> {
        self.selected.lock().unwrap().clone()
    }
}

/// The error the fake's failing calls return, built without any I/O.
fn fake_error() -> reqwest::Error {
    reqwest::Client::new()
        .get("http://[")
        .build()
        .expect_err("an unparseable URL can't build a request")
}

#[async_trait::async_trait]
impl DebridProvider for FakeAccount {
    fn name(&self) -> &'static str {
        "fake"
    }
    async fn get_torrents(
        &self,
    ) -> Result<Vec<debridmoviemapper::rd_client::Torrent>, reqwest::Error> {
        Ok(self
            .listed
            .lock()
            .unwrap()
            .iter()
            .map(|id| listed_torrent(id, OTHER_HASH, "Other.Film.2010.1080p"))
            .collect())
    }
    async fn get_torrent_info(
        &self,
        id: &str,
    ) -> Result<debridmoviemapper::rd_client::TorrentInfo, reqwest::Error> {
        Ok(debridmoviemapper::rd_client::TorrentInfo {
            id: id.to_string(),
            ..Default::default()
        })
    }
    async fn add_magnet(
        &self,
        _magnet: &str,
    ) -> Result<debridmoviemapper::rd_client::AddMagnetResponse, reqwest::Error> {
        if self.fail_adds {
            return Err(fake_error());
        }
        let id = match self.next_add_id.lock().unwrap().take() {
            Some(id) => id,
            None => (self.adds.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1).to_string(),
        };
        Ok(debridmoviemapper::rd_client::AddMagnetResponse {
            id,
            uri: String::new(),
        })
    }
    async fn select_files(&self, torrent_id: &str, _file_ids: &str) -> Result<(), reqwest::Error> {
        self.selected.lock().unwrap().push(torrent_id.to_string());
        Ok(())
    }
    async fn delete_torrent(&self, torrent_id: &str) -> Result<(), reqwest::Error> {
        self.deleted.lock().unwrap().push(torrent_id.to_string());
        if self.fail_deletes {
            return Err(fake_error());
        }
        Ok(())
    }
    async fn resolve_url(
        &self,
        _loc: &debridmoviemapper::provider::FileLocator,
    ) -> Result<String, debridmoviemapper::error::AppError> {
        Ok(String::new())
    }
    async fn invalidate(&self, _loc: &debridmoviemapper::provider::FileLocator) {}
}

const SOME_MAGNET: &str = "magnet:?xt=urn:btih:1111111111111111111111111111111111111111";

#[tokio::test]
async fn own_adds_only_deletes_an_id_this_run_added_and_records_it() {
    let fake = Arc::new(FakeAccount::default());
    let provider = common::OwnAddsOnlyProvider::new(fake.clone());
    let id = provider.add_magnet(SOME_MAGNET).await.unwrap().id;
    provider.delete_torrent(&id).await.unwrap();
    assert_eq!(fake.deleted(), vec![id.clone()]);
    assert_eq!(provider.added(), vec![id.clone()]);
    assert_eq!(provider.deleted(), vec![id]);
    assert!(provider.refused().is_empty());
}

#[tokio::test]
async fn own_adds_only_refuses_to_delete_an_id_this_run_did_not_add() {
    let fake = Arc::new(FakeAccount::default());
    let provider = common::OwnAddsOnlyProvider::new(fake.clone());
    provider.add_magnet(SOME_MAGNET).await.unwrap();
    assert!(provider.delete_torrent("7").await.is_err());
    assert!(
        fake.deleted().is_empty(),
        "a refused delete never reaches the provider"
    );
    assert_eq!(provider.refused(), vec!["7".to_string()]);
    assert!(provider.deleted().is_empty());
}

#[tokio::test]
async fn own_adds_only_refuses_to_select_files_on_an_id_this_run_did_not_add() {
    let fake = Arc::new(FakeAccount::default());
    let provider = common::OwnAddsOnlyProvider::new(fake.clone());
    let id = provider.add_magnet(SOME_MAGNET).await.unwrap().id;
    assert!(provider.select_files("7", "1").await.is_err());
    assert!(
        fake.selected().is_empty(),
        "a refused selection never reaches the provider"
    );
    assert_eq!(provider.refused(), vec!["7".to_string()]);
    provider.select_files(&id, "1").await.unwrap();
    assert_eq!(fake.selected(), vec![id]);
}

#[tokio::test]
async fn own_adds_only_does_not_record_a_delete_that_failed() {
    let fake = Arc::new(FakeAccount {
        fail_deletes: true,
        ..Default::default()
    });
    let provider = common::OwnAddsOnlyProvider::new(fake.clone());
    let id = provider.add_magnet(SOME_MAGNET).await.unwrap().id;
    assert!(provider.delete_torrent(&id).await.is_err());
    assert_eq!(
        fake.deleted(),
        vec![id],
        "an allowed delete reaches the provider"
    );
    assert!(
        provider.deleted().is_empty(),
        "a delete that failed is not recorded"
    );
    assert!(provider.refused().is_empty());
}

#[tokio::test]
async fn own_adds_only_adopts_an_add_that_returns_an_id_already_listed() {
    let fake = Arc::new(FakeAccount::default());
    let provider = common::OwnAddsOnlyProvider::new(fake.clone());
    // The torrent was in the account before this run added anything, and TorBox answers an add of
    // its hash with its id.
    fake.list(&["7"]);
    provider.get_torrents().await.unwrap();
    fake.add_returns("7");
    assert_eq!(provider.add_magnet(SOME_MAGNET).await.unwrap().id, "7");
    assert_eq!(provider.adopted(), vec!["7".to_string()]);
    assert!(provider.added().is_empty(), "an adopted id is not added");
    assert!(provider.delete_torrent("7").await.is_err());
    assert!(provider.select_files("7", "1").await.is_err());
    assert!(
        fake.deleted().is_empty() && fake.selected().is_empty(),
        "neither call reaches the provider"
    );
    assert_eq!(provider.refused(), vec!["7".to_string(), "7".to_string()]);
}

#[tokio::test]
async fn own_adds_only_keeps_an_added_id_a_later_listing_shows() {
    let fake = Arc::new(FakeAccount::default());
    let provider = common::OwnAddsOnlyProvider::new(fake.clone());
    fake.list(&["7"]);
    provider.get_torrents().await.unwrap();
    let id = provider.add_magnet(SOME_MAGNET).await.unwrap().id;
    fake.list(&["7", &id]);
    provider.get_torrents().await.unwrap();
    provider.delete_torrent(&id).await.unwrap();
    assert_eq!(fake.deleted(), vec![id.clone()]);
    assert_eq!(provider.added(), vec![id]);
    assert!(provider.adopted().is_empty());
    assert!(provider.refused().is_empty());
}

#[tokio::test]
async fn own_adds_only_records_nothing_for_a_failed_add() {
    let fake = Arc::new(FakeAccount {
        fail_adds: true,
        ..Default::default()
    });
    let provider = common::OwnAddsOnlyProvider::new(fake.clone());
    assert!(provider.add_magnet(SOME_MAGNET).await.is_err());
    assert!(provider.added().is_empty());
    assert!(provider.adopted().is_empty());
    assert!(provider.delete_torrent("1").await.is_err());
    assert!(
        fake.deleted().is_empty(),
        "nothing was added, so nothing may be deleted"
    );
}

// --- Offline check of `movie_hashes` (what the watchlist test's cleanup sweeps) ---

/// The record of a torrent added directly that holds the one title `tmdb_id` of `kind`.
fn owned_movie(tmdb_id: u64, kind: MediaKind) -> TorrentRecord {
    let media_type = match kind {
        MediaKind::Movie => MediaType::Movie,
        MediaKind::Series => MediaType::Show,
    };
    TorrentRecord::single_title(&TitleCopy {
        request: debridmoviemapper::store::AcquireRequest {
            imdb_id: "tt0000001".to_string(),
            tmdb_id,
            kind,
            season: None,
            episode: None,
            original_language: None,
            spoken_languages: None,
            metadata: debridmoviemapper::vfs::MediaMetadata {
                title: String::new(),
                year: None,
                media_type,
                external_id: None,
            },
        },
        origin: debridmoviemapper::torrents::Origin::AddedDirectly,
        added_at: 0,
        status: OwnedStatus::Verified,
        provides: Vec::new(),
        quality: None,
    })
}

#[test]
fn movie_hashes_keeps_only_that_movies_records() {
    let owned = vec![
        ("aaaa".to_string(), owned_movie(45745, MediaKind::Movie)),
        // A show can share a movie's numeric TMDB id.
        ("bbbb".to_string(), owned_movie(45745, MediaKind::Series)),
        ("cccc".to_string(), owned_movie(603, MediaKind::Movie)),
        ("dddd".to_string(), owned_movie(45745, MediaKind::Movie)),
    ];
    assert_eq!(
        movie_hashes(&owned, 45745),
        vec!["aaaa".to_string(), "dddd".to_string()]
    );
    assert!(movie_hashes(&[], 45745).is_empty());
}

#[tokio::test]
async fn with_cleanup_runs_cleanup_and_returns_the_body_value() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let cleaned = AtomicBool::new(false);
    let value = with_cleanup(async { 7 }, async { cleaned.store(true, Ordering::SeqCst) }).await;
    assert_eq!(value, 7);
    assert!(cleaned.load(Ordering::SeqCst));
}

// --- Offline checks of `common::delete_ids_then_sweep_with` (the cleanup core) ---

/// One scripted listing per call (the last one repeats), each `Ok(vec![(id, hash)])` or an error.
type Listing = Result<Vec<(String, String)>, String>;

fn listed(entries: &[(&str, &str)]) -> Listing {
    Ok(entries
        .iter()
        .map(|(id, hash)| (id.to_string(), hash.to_string()))
        .collect())
}

/// Run the cleanup core against scripted listings, with every delete succeeding; returns its
/// outcome, the ids it deleted (in order) and how many listings it made.
async fn sweep(
    listings: Vec<Listing>,
    ids: &[&str],
    hashes: &[&str],
) -> (Result<(), String>, Vec<String>, usize) {
    sweep_failing(listings, ids, hashes, &[]).await
}

/// [`sweep`], with every delete of an id in `failing` failing. The returned ids are every delete
/// attempted, failed ones included.
async fn sweep_failing(
    listings: Vec<Listing>,
    ids: &[&str],
    hashes: &[&str],
    failing: &[&str],
) -> (Result<(), String>, Vec<String>, usize) {
    let calls = std::cell::Cell::new(0usize);
    let deleted = std::cell::RefCell::new(Vec::new());
    let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
    let hashes: Vec<String> = hashes.iter().map(|s| s.to_string()).collect();
    let outcome = common::delete_ids_then_sweep_with(
        || {
            let n = calls.get();
            calls.set(n + 1);
            let listing = listings[n.min(listings.len() - 1)].clone();
            async move { listing }
        },
        |id: String| {
            let ok = !failing.contains(&id.as_str());
            deleted.borrow_mut().push(id);
            async move { ok }
        },
        &ids,
        &hashes,
        3,
        Duration::from_secs(2),
    )
    .await;
    (outcome, deleted.into_inner(), calls.get())
}

const OTHER_HASH: &str = "1111111111111111111111111111111111111111";

#[tokio::test(start_paused = true)]
async fn cleanup_deletes_a_known_id_the_lagging_listing_leaves_out() {
    // TorBox's listing can lag an add: the torrent the body added isn't listed yet. Cleanup must
    // still delete it by the id `add_magnet` returned, not trust the listing alone.
    let (outcome, deleted, listings) = sweep(vec![listed(&[])], &["42"], &[SINTEL_HASH]).await;
    assert_eq!(outcome, Ok(()));
    assert_eq!(deleted, vec!["42".to_string()]);
    assert_eq!(listings, 1, "a clean listing ends the sweep");
}

#[tokio::test(start_paused = true)]
async fn cleanup_deletes_what_the_listing_shows_and_rechecks() {
    let upper = SINTEL_HASH.to_ascii_uppercase();
    let (outcome, deleted, listings) = sweep(
        vec![
            listed(&[("1", OTHER_HASH), ("7", upper.as_str())]),
            listed(&[("1", OTHER_HASH)]),
        ],
        &[],
        &[SINTEL_HASH],
    )
    .await;
    assert_eq!(outcome, Ok(()));
    assert_eq!(
        deleted,
        vec!["7".to_string()],
        "only the matching hash (case-insensitively), never another torrent"
    );
    assert_eq!(listings, 2, "a second listing confirms the delete");
}

#[tokio::test(start_paused = true)]
async fn cleanup_warns_when_every_listing_errors() {
    let (outcome, deleted, listings) =
        sweep(vec![Err("HTTP 503".to_string())], &["42"], &[SINTEL_HASH]).await;
    let why = outcome.unwrap_err();
    assert!(why.contains(SINTEL_HASH), "{why}");
    assert!(why.contains("42"), "{why}");
    assert!(why.contains("HTTP 503"), "{why}");
    assert_eq!(
        deleted,
        vec!["42".to_string()],
        "the known id is deleted even though no listing succeeds"
    );
    assert_eq!(listings, 3, "it retries the listing");
}

#[tokio::test(start_paused = true)]
async fn cleanup_warns_when_the_torrent_stays_listed() {
    let (outcome, deleted, listings) =
        sweep(vec![listed(&[("7", SINTEL_HASH)])], &[], &[SINTEL_HASH]).await;
    let why = outcome.unwrap_err();
    assert!(why.contains("deleted but still listed"), "{why}");
    assert!(why.contains('7') && why.contains(SINTEL_HASH), "{why}");
    assert_eq!(
        deleted,
        vec!["7".to_string()],
        "a deleted torrent isn't deleted again"
    );
    assert_eq!(listings, 3, "it waits for a listing without the torrent");
}

#[tokio::test(start_paused = true)]
async fn cleanup_retries_a_delete_that_failed() {
    let (outcome, deleted, listings) = sweep_failing(
        vec![listed(&[("42", SINTEL_HASH)])],
        &["42"],
        &[SINTEL_HASH],
        &["42"],
    )
    .await;
    let why = outcome.unwrap_err();
    assert!(why.contains("still listed"), "{why}");
    assert!(!why.contains("deleted but"), "{why}");
    assert_eq!(
        deleted,
        vec!["42".to_string(); 4],
        "the first delete, then one on each listing that still shows it"
    );
    assert_eq!(listings, 3);
}

#[tokio::test(start_paused = true)]
async fn cleanup_does_not_delete_again_an_id_it_deleted() {
    // TorBox's listing can lag a delete too: right after the cleanup deleted the known id, the
    // listing still shows it. Deleting it again gets TorBox's 500 DATABASE_ERROR, which its client
    // retries five times, so the sweep waits for a listing without it instead.
    let (outcome, deleted, listings) = sweep(
        vec![listed(&[("42", SINTEL_HASH)]), listed(&[])],
        &["42"],
        &[SINTEL_HASH],
    )
    .await;
    assert_eq!(outcome, Ok(()));
    assert_eq!(deleted, vec!["42".to_string()], "one delete per torrent");
    assert_eq!(listings, 2);
}

#[tokio::test(start_paused = true)]
async fn cleanup_does_not_delete_again_a_swept_torrent_it_deleted() {
    let (outcome, deleted, listings) = sweep(
        vec![
            listed(&[("7", SINTEL_HASH)]),
            listed(&[("7", SINTEL_HASH)]),
            listed(&[]),
        ],
        &[],
        &[SINTEL_HASH],
    )
    .await;
    assert_eq!(outcome, Ok(()));
    assert_eq!(deleted, vec!["7".to_string()], "one delete per torrent");
    assert_eq!(listings, 3);
}

#[tokio::test(start_paused = true)]
async fn cleanup_recovers_from_an_erroring_listing() {
    let (outcome, _, listings) = sweep(
        vec![Err("HTTP 502".to_string()), listed(&[])],
        &[],
        &[SINTEL_HASH],
    )
    .await;
    assert_eq!(outcome, Ok(()));
    assert_eq!(listings, 2);
}

#[tokio::test(start_paused = true)]
async fn cleanup_with_nothing_to_clean_lists_nothing() {
    let (outcome, deleted, listings) = sweep(vec![listed(&[])], &[], &[]).await;
    assert_eq!(outcome, Ok(()));
    assert!(deleted.is_empty());
    assert_eq!(listings, 0);
}

#[tokio::test(start_paused = true)]
async fn cleanup_sweeps_at_most_its_window() {
    let start = tokio::time::Instant::now();
    let _ = sweep(vec![Err("HTTP 503".to_string())], &[], &[SINTEL_HASH]).await;
    assert_eq!(
        start.elapsed(),
        Duration::from_secs(4),
        "3 listings, 2 s apart"
    );
}

// --- Offline checks of `common::sintel_leftovers` (what the pre-clean deletes) ---

fn listed_torrent(id: &str, hash: &str, name: &str) -> debridmoviemapper::rd_client::Torrent {
    debridmoviemapper::rd_client::Torrent {
        id: id.to_string(),
        filename: name.to_string(),
        hash: hash.to_string(),
        ..Default::default()
    }
}

fn ids_of(torrents: &[&debridmoviemapper::rd_client::Torrent]) -> Vec<String> {
    torrents.iter().map(|t| t.id.clone()).collect()
}

const SINTEL_RELEASE: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
const SINTEL_COLLECTION: &str = "3333333333333333333333333333333333333333";

#[test]
fn sintel_leftovers_deletes_only_sintel_copies() {
    let upper = SINTEL_RELEASE.to_ascii_uppercase();
    let listing = vec![
        listed_torrent("1", OTHER_HASH, "Other.Film.2010.1080p"),
        // A scraped Sintel release an earlier acquire test left (hashes compare case-insensitively).
        listed_torrent("2", &upper, "Sintel.2010.1080p.BluRay"),
        // A scraped release whose name doesn't mention Sintel: reported, never deleted.
        listed_torrent("3", SINTEL_COLLECTION, "Open.Movie.Collection"),
        // The lifecycle tests' own torrent, whatever it is called.
        listed_torrent("4", SINTEL_HASH, "sintel-1024-surround"),
        // Named Sintel but not one of the scraped releases: not the tests' to delete.
        listed_torrent(
            "5",
            "4444444444444444444444444444444444444444",
            "Sintel.Fan.Edit",
        ),
    ];
    let candidates = [SINTEL_RELEASE.to_string(), SINTEL_COLLECTION.to_string()];
    let found = common::sintel_leftovers(&listing, &candidates);
    assert_eq!(ids_of(&found.delete), vec!["2", "4"]);
    assert_eq!(ids_of(&found.unnamed), vec!["3"]);
}

#[test]
fn sintel_leftovers_without_a_scrape_deletes_only_sintel_hash() {
    let listing = vec![
        listed_torrent("2", SINTEL_RELEASE, "Sintel.2010.1080p.BluRay"),
        listed_torrent("4", SINTEL_HASH, "Sintel"),
        listed_torrent("6", "", "Sintel"),
    ];
    let found = common::sintel_leftovers(&listing, &[]);
    assert_eq!(ids_of(&found.delete), vec!["4"]);
    assert!(found.unnamed.is_empty());
}

#[test]
fn record_added_id_keeps_each_id_once() {
    let added = common::AddedIds::default();
    common::record_added_id(&added, "42");
    common::record_added_id(&added, "42");
    common::record_added_id(&added, "43");
    assert_eq!(
        common::added_ids(&added),
        vec!["42".to_string(), "43".to_string()]
    );
}

#[test]
fn forget_deleted_ids_drops_the_ids_observe_deleted() {
    let added = common::AddedIds::default();
    for id in ["1", "2", "3"] {
        common::record_added_id(&added, id);
    }
    let listing = vec![
        listed_torrent(
            "1",
            &SINTEL_RELEASE.to_ascii_uppercase(),
            "Sintel.2010.720p",
        ),
        listed_torrent("2", SINTEL_HASH, "Sintel"),
        // A second listing id of the rejected hash: `observe` deletes it under every id.
        listed_torrent("3", SINTEL_RELEASE, "Sintel.2010.720p"),
    ];
    // `observe` returns the lowercased hashes whose listed torrents it deleted.
    let deleted: std::collections::HashSet<String> = [SINTEL_RELEASE.to_string()].into();
    forget_deleted_ids(&listing, &deleted, &added);
    assert_eq!(common::added_ids(&added), vec!["2".to_string()]);
}

#[test]
fn forget_added_id_drops_only_that_id() {
    let added = common::AddedIds::default();
    common::record_added_id(&added, "42");
    common::record_added_id(&added, "43");
    common::forget_added_id(&added, "42");
    common::forget_added_id(&added, "44");
    assert_eq!(common::added_ids(&added), vec!["43".to_string()]);
}
