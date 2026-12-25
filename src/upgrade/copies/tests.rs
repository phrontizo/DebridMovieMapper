use super::*;
use crate::provider::MockProvider;
use crate::release;
use crate::scraper::MockScraper;
use crate::store::AcquireRequest;
use crate::torrents::Origin;
use crate::upgrade::test_support::*;
use std::sync::Arc;

#[tokio::test]
async fn current_show_hashes_reflects_store_and_excludes_same_id_movie() {
    // Consolidation must see the CURRENT show membership, not a stale
    // tick-start snapshot. The helper reflects live store state and excludes a movie sharing
    // the numeric tmdb id.
    let store = mem_store().await;
    let series_req = |tmdb: u64| AcquireRequest {
        imdb_id: "tt9".into(),
        tmdb_id: tmdb,
        kind: MediaKind::Series,
        season: Some(1),
        episode: Some(1),
        original_language: Some("eng".into()),
        spoken_languages: Some(vec![]),
        metadata: movie_meta(),
    };
    let rec = |req: AcquireRequest| TitleCopy {
        request: req,
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![(1, 1)],
        quality: None,
    };
    store
        .put_read("se1".into(), rec(series_req(100)))
        .await
        .unwrap();
    store
        .put_read("se2".into(), rec(series_req(100)))
        .await
        .unwrap();
    // A MOVIE sharing tmdb 100 must NOT be folded into the show set.
    store
        .put_read(
            "mov".into(),
            TitleCopy {
                request: movie_req_for(100, "tt1"),
                ..rec(series_req(100))
            },
        )
        .await
        .unwrap();
    // A different show id.
    store
        .put_read("other".into(), rec(series_req(200)))
        .await
        .unwrap();

    let app = app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider::default()),
        store.clone(),
    );
    let mut got = current_show_hashes(&app, 100).await;
    got.sort();
    assert_eq!(got, vec!["se1".to_string(), "se2".to_string()]);

    // Reflects a mid-tick membership change: prune se1, stage a fresh higher-quality copy.
    store.remove_owned("se1".into()).await.unwrap();
    store
        .put_read("se1new".into(), rec(series_req(100)))
        .await
        .unwrap();
    let mut got2 = current_show_hashes(&app, 100).await;
    got2.sort();
    assert_eq!(got2, vec!["se1new".to_string(), "se2".to_string()]);
}

#[test]
fn scrape_sample_prefers_a_record_with_an_imdb_id() {
    let with_id = |hash: &str, imdb: &str| {
        (
            hash.to_string(),
            TitleCopy {
                request: AcquireRequest {
                    imdb_id: imdb.into(),
                    ..movie_req()
                },
                origin: Origin::AddedDirectly,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
    };
    // First record has no id; a later one does → that later one is chosen.
    let owned = vec![with_id("a", ""), with_id("z", "tt7")];
    assert_eq!(scrape_sample(&owned).unwrap().request.imdb_id, "tt7");
    // None have an id → falls back to the first (so the no-imdb skip still fires cleanly).
    let owned = vec![with_id("a", ""), with_id("z", "")];
    assert_eq!(scrape_sample(&owned).unwrap().request.imdb_id, "");
    // Empty group → None.
    assert!(scrape_sample(&[]).is_none());
}

#[test]
fn only_a_file_unchecked_for_its_languages_keeps_its_source_tier() {
    use crate::languages::Why;
    let prefs = &crate::config::AcquisitionConfig::default().prefs;
    let web = &QualitySummary::of(&release::parse(&web_1080_candidate()));
    let bluray = |unverified: bool| QualitySummary {
        cached: true,
        source_tier: 6_000,
        resolution: 1080,
        unverified,
        ..Default::default()
    };
    for why in [Why::Subtitles, Why::AssumedSound] {
        assert!(!keeps_the_tier(
            web,
            &bluray(true),
            Standing::Unchecked(why),
            prefs
        ));
        assert!(keeps_the_tier(
            web,
            &bluray(false),
            Standing::Unchecked(why),
            prefs
        ));
    }
    for standing in [
        Standing::Unchecked(Why::Tracks),
        Standing::Unchecked(Why::LanguageUnknown),
        Standing::Unjudged,
        Standing::Due,
    ] {
        assert!(
            keeps_the_tier(web, &bluray(true), standing, prefs),
            "{standing:?}"
        );
    }
}

/// A known resolution stays a floor in the baseline too: owning a 1080p copy with an untagged
/// source and a 720p WEB copy, the baseline is the 1080p one, so a 720p candidate — which
/// would "improve" the 720p WEB copy — is never adopted and the swap never prunes the 1080p
/// copy.
#[tokio::test]
async fn best_owned_quality_keeps_an_unknown_copys_resolution_as_a_floor() {
    let store = mem_store().await;
    let rec = |resolution: u16, tier: i64| TitleCopy {
        request: movie_req(),
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![],
        quality: Some(QualitySummary {
            cached: true,
            source_tier: tier,
            resolution,
            unverified: false,
            ..Default::default()
        }),
    };
    store
        .put_read("a720web".into(), rec(720, 3_000))
        .await
        .unwrap();
    store.put_read("b1080".into(), rec(1080, 0)).await.unwrap();
    let app = app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider::default()),
        store.clone(),
    );
    let best = best_owned_quality(
        &UpgradePass::new(&app),
        MediaKind::Movie,
        27205,
        &["a720web".into(), "b1080".into()],
    )
    .await
    .map(|(best, _)| best)
    .expect("a baseline exists");
    assert_eq!((best.resolution, best.source_tier), (1080, 0));
    let prefs = &app.config.get().acquisition.prefs;
    let cand = |resolution: u16, tier: i64| QualitySummary {
        cached: true,
        source_tier: tier,
        resolution,
        unverified: false,
        ..Default::default()
    };
    assert_eq!(
        points::improvement(&best, &cand(720, 6_000), prefs),
        points::Improvement::None,
        "a 720p BluRay must not prune the 1080p copy"
    );
    assert_eq!(
        points::improvement(&best, &cand(1080, 3_000), prefs),
        points::Improvement::Upgrade,
        "a known 1080p release improves on both copies"
    );
    // Among unknown copies too: a REMUX copy with an untagged resolution doesn't make the 1080p
    // one prunable by a 720p release.
    store
        .put_read("cremux".into(), rec(0, 8_000))
        .await
        .unwrap();
    let best = best_owned_quality(
        &UpgradePass::new(&app),
        MediaKind::Movie,
        27205,
        &["b1080".into(), "cremux".into()],
    )
    .await
    .map(|(best, _)| best)
    .expect("a baseline exists");
    assert_eq!(best.resolution, 1080);
}

#[tokio::test]
async fn best_owned_quality_picks_best_copy_known_before_unknown() {
    let store = mem_store().await;
    let rec = |tier: i64| TitleCopy {
        request: movie_req(),
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![],
        quality: Some(QualitySummary {
            cached: true,
            source_tier: tier,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        }),
    };
    // "aweb" sorts BEFORE "zremux" — the old code baselined off the first (worse) copy.
    store.put_read("aweb".into(), rec(3_000)).await.unwrap();
    store.put_read("zremux".into(), rec(8_000)).await.unwrap();
    let app = app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider::default()),
        store.clone(),
    );
    let best = best_owned_quality(
        &UpgradePass::new(&app),
        MediaKind::Movie,
        27205,
        &["aweb".into(), "zremux".into()],
    )
    .await
    .map(|(best, _)| best)
    .expect("both qualities known");
    assert_eq!(
        best.source_tier, 8_000,
        "baseline must be the BEST owned copy (REMUX), not the lexicographically-first (WEB)"
    );

    // An unknown-quality copy (no recorded quality) is the LOWEST quality: it never becomes the
    // baseline while a known copy exists…
    let mut unknown = rec(3_000);
    unknown.quality = None;
    store
        .put_read("bunknown".into(), unknown.clone())
        .await
        .unwrap();
    let partial = rec(0); // source untagged → unknown
    store.put_read("cpartial".into(), partial).await.unwrap();
    let best = best_owned_quality(
        &UpgradePass::new(&app),
        MediaKind::Movie,
        27205,
        &[
            "aweb".into(),
            "bunknown".into(),
            "cpartial".into(),
            "zremux".into(),
        ],
    )
    .await
    .map(|(best, _)| best)
    .expect("a baseline exists");
    assert_eq!(
        best.source_tier, 8_000,
        "known before unknown: REMUX is the baseline"
    );
    // …and a title owned ONLY as unknown copies baselines as unknown, so any known cached
    // within-ceiling candidate is an improvement.
    let best = best_owned_quality(
        &UpgradePass::new(&app),
        MediaKind::Movie,
        27205,
        &["bunknown".into()],
    )
    .await
    .map(|(best, _)| best)
    .expect("unknown baseline");
    assert!(points::is_unknown_quality(&best));
    assert_eq!(
        points::improvement(
            &best,
            &QualitySummary {
                cached: true,
                source_tier: 3_000,
                resolution: 720,
                unverified: false,
                ..Default::default()
            },
            &app.config.get().acquisition.prefs
        ),
        points::Improvement::Upgrade
    );
    // No owned record at all → no baseline.
    assert!(best_owned_quality(
        &UpgradePass::new(&app),
        MediaKind::Movie,
        27205,
        &["gone".into()]
    )
    .await
    .is_none());
}
