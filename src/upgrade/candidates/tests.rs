use super::*;
use crate::config::AcquisitionConfig;
use crate::provider::MockProvider;
use crate::release::RawCandidate;
use crate::scraper::MockScraper;
use crate::store::AcquireRequest;
use crate::upgrade::test_support::*;
use std::sync::Arc;

#[test]
fn rank_cached_pack_candidates_orders_by_score_and_drops_uncached_and_owned() {
    use crate::config::AcquisitionConfig;
    let prefs = AcquisitionConfig::default().prefs;
    let uncached = RawCandidate {
        name: "Torrentio".into(),
        description: "Show.S01.1080p.BluRay.x265".into(), // no RD+/⚡ → uncached → dropped
        info_hash: "hunc".into(),
        file_idx: None,
        file_name: None,
    };
    let owned_pack = RawCandidate {
        name: "Torrentio".into(),
        description: "Show.S01.1080p.WEB-DL.x265\nRD+".into(),
        info_hash: "howned".into(), // already owned → dropped
        file_idx: None,
        file_name: None,
    };
    // remux_candidate (REMUX, hnew) outscores web_1080_candidate (WEB, hweb); both cached.
    let raws = vec![
        web_1080_candidate(),
        remux_candidate(),
        uncached,
        owned_pack,
    ];
    let owned = ["howned".into()];
    let ranked = rank_cached_pack_candidates(&raws, &prefs, &owned, &Default::default());
    let hashes: Vec<_> = ranked.iter().map(|r| r.info_hash.clone()).collect();
    assert_eq!(
        hashes,
        vec!["hnew", "hweb"],
        "best-score (REMUX) first, WEB second; uncached + already-owned excluded"
    );
}

/// The pack rankers order as acquisition does (`release::rank_key`): at one resolution a pack
/// with a source tag goes before an untagged HEVC one, whose source earns nothing. An untagged
/// pack is recorded with an unknown source, which phase (a2) then splits into singles.
#[test]
fn rank_cached_pack_candidates_puts_a_tagged_pack_before_an_untagged_one() {
    use crate::config::AcquisitionConfig;
    let prefs = AcquisitionConfig::default().prefs;
    let pack = |description: &str, hash: &str| RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: description.into(),
        info_hash: hash.into(),
        file_idx: None,
        file_name: None,
    };
    let untagged = pack("Show.S01.1080p.HEVC.x265-GRP\nRD+", "huntagged");
    let web = pack("Show.S01.1080p.WEB.h264-GRP\nRD+", "hweb");
    let ranked = rank_cached_pack_candidates(&[untagged, web], &prefs, &[], &Default::default());
    let hashes: Vec<_> = ranked.iter().map(|r| r.info_hash.as_str()).collect();
    assert_eq!(hashes, vec!["hweb", "huntagged"]);
}

#[test]
fn rank_cached_pack_candidates_dedups_repeated_info_hash() {
    use crate::config::AcquisitionConfig;
    let prefs = AcquisitionConfig::default().prefs;
    // The same infohash returned twice (Torrentio does this under differing source/title
    // strings) must appear ONCE in the ranked output — otherwise a failed+blacklisted first
    // entry would be re-added/re-probed/re-blacklisted from its duplicate.
    let dup = |desc: &str| RawCandidate {
        name: "Torrentio".into(),
        description: desc.into(),
        info_hash: "hdup".into(),
        file_idx: None,
        file_name: None,
    };
    let raws = vec![
        dup("Show.S01.1080p.WEB-DL.x265\nRD+"),
        dup("Show.S01.1080p.WEB.x265\n\u{26a1}"),
    ];
    let ranked = rank_cached_pack_candidates(&raws, &prefs, &[], &Default::default());
    assert_eq!(
        ranked.len(),
        1,
        "a repeated infohash must be deduped to a single ranked entry"
    );
    assert_eq!(ranked[0].info_hash, "hdup");
}

/// A cached REMUX 1080p candidate with the given hash and (optional) addon-reported file name.
fn remux_named(hash: &str, file_name: Option<&str>) -> RawCandidate {
    RawCandidate {
        info_hash: hash.into(),
        file_name: file_name.map(String::from),
        ..remux_candidate()
    }
}

/// In place of a copy of a ruled-out kind a release whose source or resolution is untagged may be
/// taken (rule 22 of the points design). Adopted, it would be recorded as unknown and replaced by
/// the WEB release on the next pass (downloaded twice). So `rank_changes` orders as acquisition
/// does (`release::rank_key`): a tagged source first at the same resolution, though the untagged
/// encode is HEVC, and the one of no known resolution last.
#[tokio::test]
async fn rank_changes_puts_a_tagged_source_first_in_place_of_a_ruled_out_copy() {
    let app = app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider::default()),
        mem_store().await,
    );
    let raw = |hash: &str, name: &str| RawCandidate {
        name: "Torrentio".into(),
        description: format!("{name}\nRD+"),
        info_hash: hash.into(),
        file_idx: Some(0),
        file_name: Some(format!("{name}.mkv")),
    };
    let raws = vec![
        raw("huntagged", "M.2020.1080p.HEVC.x265-GRP"),
        raw("hweb", "M.2020.1080p.WEB.h264-GRP"),
        raw("hunknown", "M.2020.BluRay.x265-GRP"),
    ];
    let bar = passing(q2160_remux());
    let ranked = rank_changes(
        &UpgradePass::new(&app),
        MediaKind::Movie,
        27205,
        &raws,
        &bar,
        &[],
        &movie_req(),
    )
    .await
    .unwrap();
    let got: Vec<_> = ranked.iter().map(|r| r.info_hash.as_str()).collect();
    assert_eq!(got, vec!["hweb", "huntagged", "hunknown"]);
    let prefs = &app.config.get().acquisition.prefs;
    let acquisition: Vec<_> = release::rank(raws.iter().map(release::parse).collect(), prefs)
        .into_iter()
        .map(|r| r.info_hash)
        .collect();
    assert_eq!(acquisition, got, "acquisition's order");
}

#[tokio::test]
async fn rank_changes_skips_known_unverifiable_containers() {
    // The upgrade pass only adopts a release whose tracks PASS the probe, and the probe can never
    // read an `.avi` — so a candidate whose addon-reported file name is a non-MKV/MP4 container
    // is dropped up front (no wasted add + cached-poll + probe). A candidate with NO file name
    // is kept: its container is unknown until staged, and the probe decides.
    let app = app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider::default()),
        mem_store().await,
    );
    let baseline = q1080_web();
    let raws = vec![
        remux_named("havi", Some("M.2020.1080p.REMUX.avi")),
        remux_named("hnone", None),
        remux_named("hmkv", Some("M.2020.1080p.REMUX.mkv")),
        remux_named("hmp4", Some("M.2020.1080p.REMUX.mp4")),
    ];
    let ranked = rank_changes(
        &UpgradePass::new(&app),
        MediaKind::Movie,
        27205,
        &raws,
        &passing(baseline),
        &[],
        &movie_req(),
    )
    .await
    .unwrap();
    let hashes: Vec<_> = ranked.iter().map(|r| r.info_hash.as_str()).collect();
    assert!(
        !hashes.contains(&"havi"),
        "a known-unverifiable (.avi) candidate must be skipped: {hashes:?}"
    );
    for kept in ["hnone", "hmkv", "hmp4"] {
        assert!(hashes.contains(&kept), "{kept} must be ranked: {hashes:?}");
    }
}

/// For an UNKNOWN-quality owned copy any known cached candidate of as many points is an
/// improvement, one in the wrong audio language too, which acquisition only puts last. The
/// upgrade pass drops it explicitly: a release tagged only with
/// other languages (`Rus` + 🇷🇺 on an English-original title) never replaces the user's copy of
/// unknown quality — untagged audio tracks would let it pass the probe. Correctly-tagged and
/// untagged releases still qualify.
#[tokio::test]
async fn rank_changes_drops_wrong_language_candidates_for_an_unknown_current() {
    let app = app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider::default()),
        mem_store().await,
    );
    let cand = |hash: &str, tag: &str, flag: &str| RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: format!("M.2020.1080p.BluRay.x264.{tag}\n👤 50 💾 8 GB\n{flag}\nRD+"),
        info_hash: hash.into(),
        file_idx: Some(0),
        file_name: Some(format!("M.2020.1080p.BluRay.x264.{tag}.mkv")),
    };
    let raws = vec![
        cand("hrus", "Rus", "🇷🇺"),
        cand("heng", "ENG", "🇬🇧"),
        cand("hplain", "GRP", ""),
    ];
    for baseline in [
        QualitySummary::unknown(),
        QualitySummary {
            cached: true,
            source_tier: 0,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        },
    ] {
        let ranked = rank_changes(
            &UpgradePass::new(&app),
            MediaKind::Movie,
            27205,
            &raws,
            &passing(baseline.clone()),
            &[],
            &movie_req(),
        )
        .await
        .unwrap();
        let mut hashes: Vec<_> = ranked.iter().map(|r| r.info_hash.as_str()).collect();
        hashes.sort_unstable();
        assert_eq!(
            hashes,
            vec!["heng", "hplain"],
            "{baseline:?}: the wrong-language release is not a candidate"
        );
    }
}

#[test]
fn rank_cached_pack_candidates_skips_known_unverifiable_containers() {
    // Same rule where a pack is ranked, to gather singles or to replace another: a pack whose
    // reported file is a non-MKV/MP4 container can never pass the staging probe, so it isn't
    // staged.
    let prefs = AcquisitionConfig::default().prefs;
    let raws = vec![
        remux_named("havi", Some("S.S01E01.1080p.REMUX.avi")),
        remux_named("hnone", None),
        remux_named("hmkv", Some("S.S01E01.1080p.REMUX.mkv")),
    ];
    let ranked = rank_cached_pack_candidates(&raws, &prefs, &[], &Default::default());
    let hashes: Vec<_> = ranked.iter().map(|r| r.info_hash.as_str()).collect();
    assert!(!hashes.contains(&"havi"), "{hashes:?}");
    assert!(
        hashes.contains(&"hnone") && hashes.contains(&"hmkv"),
        "{hashes:?}"
    );
}

#[test]
fn single_episode_streams_are_told_apart_from_packs() {
    let stream = |description: &str| RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: description.into(),
        info_hash: "h".into(),
        file_idx: None,
        file_name: None,
    };
    assert!(is_single_episode_stream(&stream(
        "Show.S01E01.1080p.WEB\nRD+"
    )));
    // A pack's name has no episode code (its file line does) or a range.
    assert!(!is_single_episode_stream(&stream(
        "Show.S01.1080p.WEB\nShow.S01E01.1080p.WEB.mkv\nRD+"
    )));
    assert!(!is_single_episode_stream(&stream(
        "Show.S01E01-E10.1080p\nRD+"
    )));
    assert!(!is_single_episode_stream(&stream(
        "Show Complete Series\nRD+"
    )));
    // The other range forms of a season pack's name.
    for pack in [
        "Show.S01E01-10.1080p.WEB-DL\nRD+",
        "Show.S01E01-S01E10.1080p\nRD+",
        "Show S01E01-08 of 08\nRD+",
        "Show.S01E01~E10.1080p\nRD+",
        // The `NxM` and separated `S01.E01` ranges: `parse_se_all` leaves a range to another
        // episode undecoded, or gives both endpoints of an explicit second code, so none of
        // them reads as a single without `EPISODE_RANGE_RE` knowing these forms.
        "Show 1x01-10 1080p\nRD+",
        "Show 1x01~10 1080p\nRD+",
        "Show 1x01-1x10 1080p\nRD+",
        "Show.S01.E01-10.1080p\nRD+",
        "Show.S01.E01-E10.1080p\nRD+",
        "Show.S01.E01-S01.E10.1080p\nRD+",
        // A separated second code of the same season gives both endpoints too.
        "Show S01E01 - S01E10 1080p\nRD+",
        "Show.S01E01.S01E10.1080p\nRD+",
    ] {
        assert!(!is_single_episode_stream(&stream(pack)), "{pack}");
    }
    // A resolution or a dot after a single episode's code is not a range.
    for single in [
        "Show.S01E05-720p.WEB\nRD+",
        "Show.S01E05.1080p.WEB\nRD+",
        "Show.S01E05 - 1080p\nRD+",
        "Show.1x05.720p.HDTV\nRD+",
        "Show - 1x05 - Title 720p\nRD+",
        "Show.S01.E05.1080p.WEB\nRD+",
        // An absolute-numbered single (no code, a trailing ` - NN` number), which acquisition
        // and phase (a) adopt as a single.
        "[Group] Show - 05 (1080p) [ABCD1234]\nRD+",
        "[Group] Show S2 - 05 (1080p)\nRD+",
    ] {
        assert!(is_single_episode_stream(&stream(single)), "{single}");
    }
    // A batch of absolute numbers is a pack.
    for pack in [
        "[Group] Show - 01-12 [Batch] (1080p)\nRD+",
        "[Group] Show (01-12) (1080p)\nRD+",
    ] {
        assert!(!is_single_episode_stream(&stream(pack)), "{pack}");
    }
}

#[test]
fn pack_streams_are_told_apart_by_their_torrent_name() {
    let stream = |description: &str| RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: description.into(),
        info_hash: "h".into(),
        file_idx: None,
        file_name: None,
    };
    for pack in [
        // A season token and no episode: Torrentio's file line names the episode inside.
        "Show.S01.1080p.BluRay.x265\nShow.S01E05.1080p.BluRay.x265.mkv\nRD+",
        "Show Season 2 1080p WEB\nRD+",
        "Show.S01-S03.1080p\nRD+",
        // A range, or more than one episode code.
        "Show.S01E01-E10.1080p\nRD+",
        "Show.S01E01-10.1080p\nRD+",
        "Show 1x01-10 1080p\nRD+",
        "Show.S01E01E02.1080p\nRD+",
        "Show S01E01 - S01E10 1080p\nRD+",
    ] {
        assert!(is_pack_stream(&stream(pack)), "{pack}");
    }
    for not_a_pack in [
        "Show.S01E05.1080p.WEB\nRD+",
        "Show.S01.E05.1080p.WEB\nRD+",
        "Show - 1x05 - Title 720p\nRD+",
        // An episode word or a trailing episode number beside the season token.
        "Show Season 1 Episode 5 1080p\nRD+",
        "Show.S01.Ep05.1080p\nRD+",
        "[Group] Show S2 - 05 [1080p]\nRD+",
        // No code and no season token: unknown until staged.
        "Show Complete Series 1080p\nRD+",
        "Show.2019.Complete.1080p.BluRay.x265\nRD+",
        // A resolution after a single episode's code is not a range.
        "Show.S01E05-720p.WEB\nRD+",
    ] {
        assert!(!is_pack_stream(&stream(not_a_pack)), "{not_a_pack}");
    }
}

// ── pack candidates owned under another title ─────────────────────────────────────────────

#[tokio::test]
async fn rank_changes_skips_a_candidate_owned_under_another_title() {
    let store = mem_store().await;
    own_under_another_title(&store, "hnew").await;
    let (app, ..) = unknown_movie_app(&store, vec![]);
    let ranked = rank_changes(
        &UpgradePass::new(&app),
        MediaKind::Movie,
        27205,
        &[remux_candidate()],
        &passing(q1080_web()),
        &["hold".to_string()],
        &movie_req(),
    )
    .await
    .unwrap();
    assert!(ranked.is_empty(), "{ranked:?}");
}

#[tokio::test]
async fn rank_changes_skips_a_candidate_whose_record_is_only_shown() {
    let store = mem_store().await;
    only_shown_under_another_title(&store, "hnew").await;
    let (app, ..) = unknown_movie_app(&store, vec![]);
    let ranked = rank_changes(
        &UpgradePass::new(&app),
        MediaKind::Movie,
        27205,
        &[remux_candidate()],
        &passing(q1080_web()),
        &["hold".to_string()],
        &movie_req(),
    )
    .await
    .unwrap();
    assert!(ranked.is_empty(), "{ranked:?}");
}

/// Rule 29 per episode: a release turned away for (1, 2) is not a candidate for that slot,
/// and is one for (1, 4).
#[tokio::test]
async fn a_release_turned_away_for_one_episode_is_staged_only_for_another() {
    let store = mem_store().await;
    turn_away(
        &store,
        "hx",
        crate::turned_away::fixtures::episode(SHOW_TMDB, 1, 2),
    )
    .await;
    let app = app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider::default()),
        store.clone(),
    );
    let pass = UpgradePass::new(&app);
    let ranked_for = |episode: u32| {
        let pass = &pass;
        async move {
            let req = AcquireRequest {
                imdb_id: "tt9".into(),
                tmdb_id: SHOW_TMDB,
                kind: MediaKind::Series,
                season: Some(1),
                episode: Some(episode),
                original_language: Some("eng".into()),
                spoken_languages: Some(vec![]),
                metadata: show_meta(),
            };
            rank_changes(
                pass,
                MediaKind::Series,
                SHOW_TMDB,
                &[single_candidate(episode, "hx", "1080p", "1080p.WEB-DL")],
                &passing(q_sd_web_unverified()),
                &[],
                &req,
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.info_hash)
            .collect::<Vec<_>>()
        }
    };
    assert!(ranked_for(2).await.is_empty(), "turned away for (1, 2)");
    assert_eq!(ranked_for(4).await, ["hx"]);
}
