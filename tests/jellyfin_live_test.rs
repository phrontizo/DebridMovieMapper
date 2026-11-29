//! Read-only live test of `JellyfinClient`'s reads against the server in `JELLYFIN_URL`, with the
//! key in `JELLYFIN_API_KEY`. It skips when either is unset or blank.
//!
//! It sends only GET requests (`/Users`, `/Items` and `/System/Info`) and never signs in:
//! `authenticate` is tested against the loopback server only. The server may be someone's home
//! server, so the output holds counts and "ok" alone. It never prints a user name, a title, an id,
//! a path, a date, the key or the server's address, and no assertion message formats an item or
//! an error that could carry one.

mod common;

use debridmoviemapper::error::AppError;
use debridmoviemapper::jellyfin_client::{JellyfinClient, JellyfinItem, JellyfinKind};
use std::collections::HashSet;

/// What a failed call says, with nothing taken from the server. A reqwest error is shown without
/// its URL and through its own Display, which leaves out its causes (a connect error's `Debug`
/// names the server's address). An error status is shown by its status alone. Any other error is
/// reduced to a fixed label: an `Upstream` message can quote the answer, as a serde message
/// repeats a value it could not read.
fn scrubbed(e: AppError) -> String {
    match e {
        AppError::Http(e) => format!("HTTP request error: {}", e.without_url()),
        AppError::UpstreamStatus { status, .. } => format!("the server answered {status}"),
        AppError::Upstream(_) => {
            "an answer the client could not use (its text is withheld, since it can quote the \
             server's data)"
                .to_string()
        }
        _ => "an unexpected error (its text is withheld)".to_string(),
    }
}

/// The server's own count of the movies and episodes `user_id` can see, read with `limit=0`, so
/// the test can check that `user_items` followed every page.
async fn server_item_count(url: &str, key: &str, user_id: &str) -> u64 {
    let resp = reqwest::Client::new()
        .get(format!("{url}/Items"))
        .header("Authorization", format!("MediaBrowser Token=\"{key}\""))
        .query(&[
            ("userId", user_id),
            ("recursive", "true"),
            ("includeItemTypes", "Movie,Episode"),
            ("limit", "0"),
        ])
        .send()
        .await
        .unwrap_or_else(|e| panic!("the count request: {}", e.without_url()));
    assert!(
        resp.status().is_success(),
        "the count request answered {}",
        resp.status()
    );
    let body: serde_json::Value = resp
        .json()
        .await
        .unwrap_or_else(|e| panic!("the count answer: {}", e.without_url()));
    body["TotalRecordCount"]
        .as_u64()
        .expect("the count answer has a TotalRecordCount")
}

/// `server_id` names the same server twice in a row: the settings record keeps it to tell a new
/// address or key for the same server from another server. It sends `GET /System/Info` alone, and
/// the output is "ok" alone: no message formats the id.
#[tokio::test]
#[ignore]
async fn the_server_id_is_stable_across_two_reads() {
    let test = "the_server_id_is_stable_across_two_reads";
    let (Some(url), Some(key)) = (
        common::token("JELLYFIN_URL"),
        common::token("JELLYFIN_API_KEY"),
    ) else {
        println!("skipping {test}: JELLYFIN_URL or JELLYFIN_API_KEY not set");
        return;
    };
    let client = JellyfinClient::new(url, key, String::new())
        .unwrap_or_else(|_| panic!("JELLYFIN_URL or JELLYFIN_API_KEY is malformed"));
    let read = || async {
        client
            .server_id()
            .await
            .unwrap_or_else(|e| panic!("server_id: {}", scrubbed(e)))
    };
    let (first, second) = (read().await, read().await);
    assert!(!first.is_empty(), "an empty id");
    assert!(first == second, "the two reads differ");
    println!("ok");
}

fn count(items: &[JellyfinItem], kind: JellyfinKind, f: impl Fn(&JellyfinItem) -> bool) -> usize {
    items.iter().filter(|i| i.kind == kind && f(i)).count()
}

#[tokio::test]
#[ignore]
async fn jellyfin_reads_users_and_the_first_users_items() {
    let test = "jellyfin_reads_users_and_the_first_users_items";
    let (Some(url), Some(key)) = (
        common::token("JELLYFIN_URL"),
        common::token("JELLYFIN_API_KEY"),
    ) else {
        println!("skipping {test}: JELLYFIN_URL or JELLYFIN_API_KEY not set");
        return;
    };
    let mount = common::token("JELLYFIN_RCLONE_MOUNT_PATH").unwrap_or_default();
    let url = url.trim_end_matches('/').to_string();
    let client = JellyfinClient::new(url.clone(), key.clone(), mount.clone())
        .unwrap_or_else(|_| panic!("JELLYFIN_URL or JELLYFIN_API_KEY is malformed"));

    let users = client
        .users()
        .await
        .unwrap_or_else(|e| panic!("users: {}", scrubbed(e)));
    println!("users: {}", users.len());
    assert!(!users.is_empty(), "a Jellyfin server has at least one user");
    assert!(
        users.iter().all(|u| !u.id.is_empty() && !u.name.is_empty()),
        "every user has an id and a name"
    );
    let user_id = &users[0].id;

    let items = client
        .user_items(user_id)
        .await
        .unwrap_or_else(|e| panic!("user_items: {}", scrubbed(e)));
    let ids: HashSet<&str> = items.iter().map(|i| i.id.as_str()).collect();
    let total = server_item_count(&url, &key, user_id).await;
    println!(
        "items: {} ({} distinct ids, the server counts {total})",
        items.len(),
        ids.len()
    );
    assert_eq!(ids.len(), items.len(), "no item is read twice");
    assert_eq!(items.len() as u64, total, "user_items read every page");

    let under_mount = |i: &JellyfinItem| {
        !mount.is_empty()
            && i.path
                .as_deref()
                .is_some_and(|p| p.starts_with(&format!("{}/", mount.trim_end_matches('/'))))
    };
    for (label, kind) in [
        ("movies", JellyfinKind::Movie),
        ("episodes", JellyfinKind::Episode),
    ] {
        println!(
            "{label}: {} | TMDB id {} | path {} | path under the mount {} | played {} | \
             resume position {} | last played {}",
            count(&items, kind, |_| true),
            count(&items, kind, |i| i.tmdb_id.is_some()),
            count(&items, kind, |i| i.path.is_some()),
            count(&items, kind, under_mount),
            count(&items, kind, |i| i.played),
            count(&items, kind, |i| i.position_secs > 0),
            count(&items, kind, |i| i.last_played_at.is_some()),
        );
    }
    println!(
        "episodes with a season and an episode number: {}",
        count(&items, JellyfinKind::Episode, |i| i.season.is_some()
            && i.episode.is_some())
    );
    assert!(
        items
            .iter()
            .all(|i| i.kind != JellyfinKind::Movie || (i.season.is_none() && i.episode.is_none())),
        "a movie has no season or episode number"
    );

    // One movie and one episode read on their own match what the listing said about them: the
    // single-item route reads the same fields, and an episode's TMDB id is its series' id.
    for kind in [JellyfinKind::Movie, JellyfinKind::Episode] {
        let Some(listed) = items.iter().find(|i| i.kind == kind) else {
            continue;
        };
        let alone = client
            .user_item(user_id, &listed.id)
            .await
            .unwrap_or_else(|e| panic!("user_item: {}", scrubbed(e)));
        assert!(
            alone.as_ref() == Some(listed),
            "user_item disagrees with the listing for a {kind:?}"
        );
    }
    let missing = client
        .user_item(user_id, "00000000000000000000000000000000")
        .await
        .unwrap_or_else(|e| panic!("user_item of an unknown id: {}", scrubbed(e)));
    assert!(missing.is_none(), "an unknown item id reads as None");
    println!("user_item: agrees with the listing; an unknown id reads as None");
}
