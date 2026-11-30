//! Live test of `JellyfinClient` against the server in `JELLYFIN_URL`, with the key in
//! `JELLYFIN_API_KEY`. It skips when either is unset or blank.
//!
//! The reads send only GET requests (`/Users`, `/Items` and `/System/Info`) and never sign in:
//! `authenticate` is tested against the loopback server only. One test writes, and it skips unless
//! `JELLYFIN_LIVE_WRITE=1` is set, so the command that runs every ignored test of this file stays
//! read-only (`a_played_item_marked_played_again_with_its_own_date_reads_back_the_same`). The
//! server may be someone's home server, so the output holds counts and "ok" alone. It never prints
//! a user name, a title, an id, a path, a date, the key or the server's address, and no assertion
//! message formats an item or an error that could carry one.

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

/// The one write the owner allowed against their server (decision 1 of task 9), as narrow as it
/// can be. For the first user the server lists, it finds an item that user has already played, with
/// a date and no resume position, and marks it played again with the date it has
/// (`JellyfinClient::mark_played`). It then reads the item back and checks that it is still played,
/// with no resume position, and with that date to the second. If it differs, it sends the original
/// date once more and fails. The write can change only the part of a second the stored date had.
/// It never marks an unplayed item, sets a position or marks anything unplayed, and sends no other
/// request that is not a GET. It skips, with a line that says why, unless `JELLYFIN_LIVE_WRITE=1` is
/// set, and when no such item exists. It prints "ok" or the skip line, and nothing about the server.
#[tokio::test]
#[ignore]
async fn a_played_item_marked_played_again_with_its_own_date_reads_back_the_same() {
    let test = "a_played_item_marked_played_again_with_its_own_date_reads_back_the_same";
    if common::token("JELLYFIN_LIVE_WRITE").as_deref() != Some("1") {
        println!(
            "skipping {test}: it writes to the server, and runs only with JELLYFIN_LIVE_WRITE=1"
        );
        return;
    }
    let (Some(url), Some(key)) = (
        common::token("JELLYFIN_URL"),
        common::token("JELLYFIN_API_KEY"),
    ) else {
        println!("skipping {test}: JELLYFIN_URL or JELLYFIN_API_KEY not set");
        return;
    };
    let client = JellyfinClient::new(url, key, String::new())
        .unwrap_or_else(|_| panic!("JELLYFIN_URL or JELLYFIN_API_KEY is malformed"));
    let users = client
        .users()
        .await
        .unwrap_or_else(|e| panic!("users: {}", scrubbed(e)));
    let Some(user) = users.first() else {
        println!("skipping {test}: the server lists no user");
        return;
    };
    let items = client
        .user_items(&user.id)
        .await
        .unwrap_or_else(|e| panic!("user_items: {}", scrubbed(e)));
    let Some((item, at)) = items.iter().find_map(|i| {
        let at = i
            .last_played_at
            .filter(|_| i.played && i.position_secs == 0)?;
        Some((i, at))
    }) else {
        println!("skipping {test}: the first user has no played item with a date and no position");
        return;
    };

    client
        .mark_played(&user.id, &item.id, Some(at))
        .await
        .unwrap_or_else(|e| panic!("mark_played: {}", scrubbed(e)));
    let back = client
        .user_item(&user.id, &item.id)
        .await
        .unwrap_or_else(|e| panic!("user_item: {}", scrubbed(e)));
    let same = back
        .as_ref()
        .is_some_and(|b| b.played && b.position_secs == 0 && b.last_played_at == Some(at));
    if !same {
        let _ = client.mark_played(&user.id, &item.id, Some(at)).await;
        panic!("the item read back differs from what was written");
    }
    println!("ok");
}
