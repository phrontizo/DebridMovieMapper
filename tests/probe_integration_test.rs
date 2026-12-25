//! Live probe integration test (`#[ignore]`; requires API tokens).
//!
//! Guards the CDN range-response handling: `probe_tracks` must read the front window and parse a
//! cached file's tracks against BOTH providers' CDNs. The two behave differently on a ranged GET —
//! **Real-Debrid replies `206 Partial Content`**, **TorBox replies `200 OK`** (it ignores the
//! `Range` header and streams from byte 0). Before the fix the probe required `206` and mapped
//! TorBox's `200` to `Transient`, so every TorBox probe deferred forever; now it accepts a `200`
//! for the offset-0 front read (mirroring `dav_fs::fetch_cdn_range`, which always handled it).
//! It also checks that a sound track was read, so that `languages::judge` can judge the file, and
//! that the codec and the size of the image were.
//!
//! Uses the Creative-Commons *Sintel* torrent (cached on both services), and cleans up after itself,
//! also when a step fails. Each sub-test skips cleanly if its token (`RD_API_TOKEN` /
//! `TORBOX_API_KEY`) is unset.
//!
//! Run with: `cargo test --test probe_integration_test -- --ignored --show-output`
//! libtest captures a passing test's stderr, and `--show-output` prints it, so a WARNING from the
//! cleanup (`common::cleanup_added`) that a Sintel copy may be left in the account is seen.

mod common;

use common::{
    cleanup_added, cleanup_by_hash, record_added_id, sintel_magnet, with_cleanup, AddedIds,
    SINTEL_HASH,
};
use debridmoviemapper::acquire::locator_for;
use debridmoviemapper::config::{AudioReq, SubReq};
use debridmoviemapper::languages::{judge, Standing, Why};
use debridmoviemapper::probe::{probe_tracks, LangReq, ProbeError, Probed, TrackKind};
use debridmoviemapper::provider::{DebridProvider, ProviderKind};
use debridmoviemapper::vfs::is_video_file;
use std::sync::Arc;
use std::time::Duration;

/// Add Sintel, resolve its video file's CDN url through the real provider path, probe it, clean up
/// (also when Sintel never resolves).
async fn run_probe(provider: Arc<dyn DebridProvider>, label: &str) {
    cleanup_by_hash(&provider, SINTEL_HASH).await;
    // The cleanup deletes the added torrent by its id first, so a lagging listing can't hide it.
    let added = AddedIds::default();
    let outcome = with_cleanup(
        probe_sintel(&provider, &added, label),
        cleanup_added(&provider, &added, SINTEL_HASH),
    )
    .await;
    assert!(
        !matches!(
            outcome,
            Err(ProbeError::Transient | ProbeError::Busy | ProbeError::Refused)
        ),
        "[{label}] probe deferred ({outcome:?}) — the CDN's range response was NOT read; \
         this is exactly the bug the 200-handling fix addresses"
    );
    match &outcome {
        Ok(probed) => println!(
            "[{label}] probe OK — {} track(s) parsed, video {:?}",
            probed.tracks.len(),
            probed.video
        ),
        Err(e) => {
            println!("[{label}] probe reached a non-deferring verdict: {e:?} (fetch succeeded)")
        }
    }
    // A file whose tracks could not be parsed is judged as one with no tracks.
    let english = LangReq {
        audio: AudioReq::Original,
        subtitle: SubReq::Lang("en".into()),
        original_language: Some("en".into()),
        spoken_languages: vec!["en".into()],
    };
    let probed = outcome.unwrap_or_default();
    assert_ne!(
        judge(&probed.tracks, &english, false),
        Standing::Unchecked(Why::Tracks),
        "[{label}] no sound track was read from Sintel, so its languages can't be judged"
    );
    let sounds: Vec<_> = probed
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Audio)
        .map(|t| (t.format, t.channels))
        .collect();
    println!("[{label}] sound tracks: {sounds:?}");
    assert!(
        sounds.iter().any(|(format, _)| format.is_some()),
        "[{label}] the format of Sintel's sound was not read"
    );
    assert_ne!(
        probed.video.codec, None,
        "[{label}] the codec of Sintel was not read"
    );
    assert_ne!(
        probed.video.resolution(),
        None,
        "[{label}] the size of Sintel's image was not read"
    );
}

/// Add Sintel, wait until its video file resolves to a CDN url, and probe that url.
async fn probe_sintel(
    provider: &Arc<dyn DebridProvider>,
    added: &AddedIds,
    label: &str,
) -> Result<Probed, ProbeError> {
    let id = provider
        .add_magnet(&sintel_magnet())
        .await
        .expect("add_magnet")
        .id;
    record_added_id(added, &id);
    println!("[{label}] add_magnet -> id={id}");

    // Poll until the file list resolves, the torrent is downloaded, and the locator resolves to a
    // CDN url (RD: needs the per-file link to populate after selection; TorBox: cached/instant).
    let mut resolved: Option<String> = None;
    for _ in 0..40 {
        if let Ok(info) = provider.get_torrent_info(&id).await {
            let video = info.files.iter().find(|f| is_video_file(&f.path)).cloned();
            if let Some(video) = video {
                // Select all video files (RD needs this to download + mint links; TorBox no-op).
                let ids = info
                    .files
                    .iter()
                    .filter(|f| is_video_file(&f.path))
                    .map(|f| f.id.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let _ = provider.select_files(&id, &ids).await;
                if info.status == "downloaded" {
                    let locator = locator_for(&info, SINTEL_HASH, &video.path);
                    if let Ok(url) = provider.resolve_url(&locator).await {
                        resolved = Some(url);
                        break;
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }

    let url = resolved
        .unwrap_or_else(|| panic!("[{label}] Sintel never reached a resolvable downloaded video"));

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    // The crux: the probe must READ the CDN response (RD 206 / TorBox 200) and reach a verdict —
    // it must NOT defer with `Transient`. (`Transient` is precisely what the old code returned for
    // TorBox's Range-ignoring 200.) Any other outcome — tracks parsed, or an accept-verdict like
    // TracksNotFound/Unsupported when the header isn't in the front window — means the fetch worked.
    probe_tracks(&http, &url).await
}

#[tokio::test]
#[ignore]
async fn probe_works_through_real_debrid_cdn() {
    let kind = ProviderKind::RealDebrid;
    if let Some(provider) = common::provider(kind, "probe_works_through_real_debrid_cdn") {
        run_probe(provider, common::label(kind)).await;
    }
}

#[tokio::test]
#[ignore]
async fn probe_works_through_torbox_cdn() {
    let kind = ProviderKind::TorBox;
    if let Some(provider) = common::provider(kind, "probe_works_through_torbox_cdn") {
        run_probe(provider, common::label(kind)).await;
    }
}
