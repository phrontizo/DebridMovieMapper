//! The upgrade of one film.

use super::candidates::{ordering_prefs, rank_changes};
use super::checks::quality_as_read;
use super::copies::{
    being_read, best_owned_quality, copies_serving, dubs_among, due_a_search, film_standing,
    group_imdb_id, note_searched, serves_the_film, stays_unchecked, title_copy, ServedFile,
    NOT_READ_YET,
};
use super::library::{foresee, quality_promised, Replacing, Taking};
use super::memory::note_a_refusal;
use super::pass::{may_stage, MayAdd, UpgradePass, ENOUGH_REPLACED};
use super::picks::{decided, give_to_a_better_copy, holds_an_open_pick, live_pick, PickedSlot};
use super::staging::stage_and_verify;
use super::swap::{apply_upgrade, PrunePlan, ReplacedPrune, SwapSkip};
use super::UpgradeSkip;
use crate::acquire::FoundFor;
use crate::languages::Standing;
use crate::points;
use crate::release::QualitySummary;
use crate::scraper::MediaKind;
use crate::short_hash;
use crate::store::{movie_slot, OwnedStatus};
use crate::torrents::TitleCopy;
use crate::vfs::MediaType;
use std::time::Duration;
use tracing::info;

/// Stage + (idle-gated) swap a single movie title. Returns Err(reason) on a non-fatal skip.
pub(super) async fn try_upgrade_movie(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    owned_hashes: &[String],
    owned_rec: &TitleCopy,
    idle_window: Duration,
) -> Result<(), UpgradeSkip> {
    // Read first, since a copy is weighed by what its file counts as ([`weighed`]).
    let decided = decided(app).await?;
    // The film's copies (rules 5 and 39): the torrents among `owned_hashes` (those still in the
    // provider account, which the pass passes) that hold a copy of it, each read as the film's own
    // file ([`film_copy_of`]), whatever else the torrent holds. A torrent that holds the film only
    // beside another of its files is no copy of it, so it is neither weighed nor replaced.
    let mut group_owned: Vec<(String, TitleCopy)> = Vec::new();
    for h in owned_hashes {
        if let Some(r) = title_copy(app, h, MediaKind::Movie, tmdb_id).await {
            group_owned.push((h.clone(), r));
        }
    }
    let film_copies: Vec<String> = group_owned.iter().map(|(h, _)| h.clone()).collect();
    // 1. Baseline = the BEST quality across the film's copies — NOT an arbitrary one.
    //    The swap below replaces every copy of the film, so if a title has multiple copies,
    //    comparing against only the representative (lexicographically-first) copy could "upgrade"
    //    past the worse copy yet DELETE a better one — e.g. own {WEB 1080p, REMUX 1080p}, baseline off
    //    WEB, adopt a BluRay 1080p, prune the REMUX → a downgrade + loss. Best is by points
    //    (`best_owned_quality`). The bar counts as not read while any copy still has to be read for
    //    its picture, since the swap would delete that one too (rule 19). Checked BEFORE the scrape
    //    so a title with no copy left doesn't waste a scrape. (`owned_rec` is still used below for
    //    the request's imdb_id/metadata — only the quality BASELINE is widened here.) A copy an
    //    admin turned away for the film sets no bar (rule 24 of the releases design): the film is
    //    upgraded as though it held only its other copies, and when it holds no other, the
    //    reconcile job fetches it as a missing film. A pick is judged against its own quality
    //    (rule 17 of the releases design): while the film's slot holds a live pick, the picked copy
    //    alone sets the bar, and the swap leaves each of the others that is better than the new
    //    copy. Nor does a copy with the wrong sound
    //    set one (rule 20 of the unread-files design): beside other copies it is replaced with them,
    //    and when every copy not turned away has it, the bar is unknown quality, so the best release
    //    ready takes its place.
    //    A copy of a ruled-out kind sets it only where every other is one too, and then any release
    //    improves on it (rule 22 of the points design).
    // A copy of a pick still open is the pick job's, which swaps it in: reconsider the film once
    // the pick has ended, as a film with a `Pending` copy waits for `observe`.
    if holds_an_open_pick(decided, owned_hashes) {
        return Err(UpgradeSkip::Deferred(
            "a copy of the film belongs to a pick still open; deferring".into(),
        ));
    }
    let mut standings: std::collections::HashMap<&String, (String, Standing)> =
        std::collections::HashMap::new();
    for h in &film_copies {
        if let Some(found) = film_standing(app, decided, h, tmdb_id).await {
            standings.insert(h, found);
        }
    }
    let standing = |h: &String| standings.get(h).map_or(Standing::Unjudged, |(_, s)| *s);
    // A kept file holds the film's slot (rule 34 of the unread-files design).
    if film_copies.iter().any(|h| standing(h) == Standing::Kept) {
        return Err(UpgradeSkip::NoChange(
            "an admin keeps a copy of the film".into(),
        ));
    }
    let wrong_sound = |h: &String| standing(h) == Standing::WrongSound;
    let turned_away = &decided.turned_away;
    let picked: Option<String> = live_pick(decided, &movie_slot(tmdb_id))
        .and_then(|mark| {
            film_copies
                .iter()
                .find(|h| h.eq_ignore_ascii_case(&mark.hash))
        })
        .cloned();
    let refused = |h: &String| turned_away.refuses(h, MediaKind::Movie, tmdb_id, &[]);
    let not_refused = film_copies.iter().filter(|h| !refused(h));
    let (wrong_copies, right_copies): (Vec<String>, Vec<String>) =
        not_refused.cloned().partition(wrong_sound);
    // Nor does a copy that could not take the slot from the best checked one, such as an AVI of the
    // same resolution (ruling 43 of the points plan), or a dub, which takes no slot at all (ruling
    // 78), unless it is the one that serves the film (ruling 50). The swap then leaves it, unless
    // the new copy makes it redundant.
    let quality_of = |hash: &String| {
        let held = group_owned.iter().find(|(h, _)| h == hash);
        held.and_then(|(_, copy)| copy.quality.clone())
    };
    // One still to be read is not among them: its tracks may state a wanted language after all.
    let dubs = if film_copies.len() > 1 {
        let read = right_copies.iter();
        let read = read.filter(|h| !points::Rank::due(quality_of(h).as_ref()));
        let read = read.filter_map(|h| Some((h, &standings.get(h)?.0)));
        dubs_among(app, decided, read, &ordering_prefs(app, &owned_rec.request)).await
    } else {
        Default::default()
    };
    let (bar_copies, beside): (Vec<String>, Vec<String>) = match &picked {
        Some(pick) => right_copies.into_iter().partition(|h| h == pick),
        None => {
            let qualities: Vec<Option<QualitySummary>> =
                right_copies.iter().map(&quality_of).collect();
            let set_none = points::set_no_bar(&app.config.acquisition.prefs, &qualities);
            if set_none.contains(&true) || !dubs.is_empty() {
                let serves = serves_the_film(app, tmdb_id, &film_copies).await;
                // A copy with the wrong sound, or one turned away, loses the film to another at the
                // next repoint. Which one that is cannot be told here, but it is no dub.
                let goes_on_serving = serves.as_ref().filter(|hash| {
                    let copy = film_copies.iter().find(|h| h.eq_ignore_ascii_case(hash));
                    copy.is_some_and(|h| !refused(h) && !wrong_sound(h))
                });
                let mut set_none = set_none.into_iter();
                right_copies.into_iter().partition(|hash| {
                    let sets_none = set_none.next() == Some(true);
                    // When it cannot be told which copy serves, each of them may.
                    let may_be = |serves: Option<&String>| {
                        serves.is_none_or(|serves| serves.eq_ignore_ascii_case(hash))
                    };
                    if dubs.contains(hash) {
                        may_be(serves.as_ref())
                    } else {
                        !sets_none || may_be(goes_on_serving)
                    }
                })
            } else {
                (right_copies, Vec::new())
            }
        }
    };
    // With no copy to beat, any allowed release will do. Every copy has the wrong sound, or the film
    // plays from one turned away beside a dub, which counts as owned, so that nothing fetches it.
    let nothing_to_beat = bar_copies.is_empty() && !(wrong_copies.is_empty() && beside.is_empty());
    if bar_copies.is_empty() && !nothing_to_beat && !film_copies.is_empty() {
        return Err(UpgradeSkip::NoChange(
            "every copy of the film is turned away; it is fetched as a missing film".into(),
        ));
    }
    // The bar, with what the file of the copy that sets it counts as.
    let prefs = &app.config.acquisition.prefs;
    let (bar, bar_hash) = if nothing_to_beat {
        (ServedFile::with_no_bar(), None)
    } else {
        match best_owned_quality(app, MediaKind::Movie, tmdb_id, &bar_copies).await {
            Some((quality, hash)) => {
                let standing = standing(hash);
                (ServedFile { quality, standing }, Some(hash))
            }
            None => return Err(UpgradeSkip::NoChange("no owned copy left".into())),
        }
    };
    // A `Pending` copy is `observe`'s: it is still downloading or unchecked, and `observe` repoints
    // the film's slot to it once it settles. A swap now would prune it mid-download. Reconsider the
    // title once it has settled.
    if group_owned
        .iter()
        .any(|(_, r)| r.status == OwnedStatus::Pending)
    {
        return Err(UpgradeSkip::Deferred(
            "a copy of the film is still Pending; deferring".into(),
        ));
    }
    if bar.quality.kinds_due {
        return Err(UpgradeSkip::NoChange(NOT_READ_YET.into()));
    }
    // The files a search is made for, when they have the wrong sound and nothing else is held, when
    // the film has only copies of a ruled-out kind (a bar of one says so, since any other copy would
    // set it), or when the file that sets the bar was read and is unchecked (ruling AK of the
    // unread-files plan): each is searched for again only after a week, or once a changed setting
    // has settled (ruling 3 of the points plan).
    let ruled_out = !nothing_to_beat && points::is_ruled_out(&bar.quality, prefs);
    let file_of = |h: &'_ String| standings.get(h).map(|(path, _)| path);
    let searched_for: Vec<(&String, &String)> = if nothing_to_beat {
        let files = wrong_copies.iter();
        files.filter_map(|h| Some((h, file_of(h)?))).collect()
    } else if ruled_out {
        let of_the_kind = |h: &&String| {
            quality_of(h).is_some_and(|quality| points::is_ruled_out(&quality, prefs))
        };
        let files = bar_copies.iter().filter(of_the_kind);
        files.filter_map(|h| Some((h, file_of(h)?))).collect()
    } else if let Some(hash) = bar_hash.filter(|_| stays_unchecked(bar.standing, &bar.quality)) {
        standings
            .get(hash)
            .map(|(path, _)| (hash, path))
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    let nothing_replaces_them = || {
        for (hash, path) in searched_for.iter().filter(|_| ruled_out) {
            app.note_nothing_replaces(hash, path);
        }
    };
    if !searched_for.is_empty()
        && !searched_for
            .iter()
            .any(|(h, path)| due_a_search(app, decided, h, path, ruled_out))
    {
        nothing_replaces_them();
        return Err(UpgradeSkip::NoChange(
            "a replacement for its wrong sound, its ruled-out kind or its unchecked tracks was searched for less than a week ago".into(),
        ));
    }
    // Torrentio is IMDB-keyed: a record whose IMDB id never resolved (stored empty) can't be
    // scraped, so skip before the network call rather than issuing a fruitless empty-key request
    // every budgeted tick (mirrors `build_acquire_request`'s skip on the acquisition path). Resolve
    // the id from ANY owned copy in the group, not just the representative — a mixed group whose
    // representative is an empty-imdb mirror must still be upgradeable via an engine copy's id.
    let Some(imdb_id) = group_imdb_id(app, MediaKind::Movie, tmdb_id, owned_hashes).await else {
        return Err(UpgradeSkip::NoChange(
            "no imdb id in any owned copy; cannot scrape for upgrade".into(),
        ));
    };
    // Scrape/stage with the representative's metadata but the group-resolved IMDB id, so the staged
    // record carries a usable id even when the representative didn't.
    let req = crate::store::AcquireRequest {
        imdb_id: imdb_id.clone(),
        ..owned_rec.request.clone()
    };
    // 2. Scrape fresh candidates for this title, then rank the cached target-improvements not
    //    already owned/blacklisted (best first by `release::rank_key`). A scrape failure is
    //    transient → Deferred (retry next tick).
    let raws = app
        .scraper
        .find(&req.imdb_id, MediaKind::Movie, None, None)
        .await
        .map_err(|e| UpgradeSkip::Deferred(format!("scrape failed: {e}")))?;
    let ranked = rank_changes(
        app,
        MediaKind::Movie,
        tmdb_id,
        &raws,
        &bar,
        owned_hashes,
        &req,
    )
    .await?;
    let found_nothing = async || {
        for (hash, path) in &searched_for {
            note_searched(app, hash, path).await;
        }
        if !app.left_unjudged(&raws) {
            nothing_replaces_them();
        }
    };
    if ranked.is_empty() {
        found_nothing().await;
        return Err(UpgradeSkip::NoChange("no meaningful upgrade".into()));
    }
    let title = (MediaType::Movie, tmdb_id);
    let slots = [movie_slot(tmdb_id)];
    match give_to_a_better_copy(app, &title, &slots, &ranked, idle_window).await {
        PickedSlot::Stays => {}
        PickedSlot::Given => {
            return Err(UpgradeSkip::NoChange(
                "a better copy takes the slot of the pick".into(),
            ))
        }
        PickedSlot::BeingRead => {
            return Err(UpgradeSkip::Deferred(
                "a copy of the film is being read; deferring upgrade".into(),
            ))
        }
    }
    // The copies the swap replaces: all but those that set no bar beside the one that did. A torrent
    // that held a replaced copy is pruned only when rule 40 lets it go ([`prunable_after_swap`]);
    // otherwise only the slot moves.
    let supersede: Vec<String> = film_copies
        .iter()
        .filter(|h| !beside.contains(h))
        .cloned()
        .collect();
    // A copy that set no bar goes too once the new one, of quality `new`, makes it redundant.
    let replaced_by = |new: Option<&QualitySummary>| -> Vec<String> {
        let new = points::Weight::of(new, prefs);
        let goes = beside.iter().filter(|h| {
            let left = points::Weight::of(quality_of(h).as_ref(), prefs);
            new.makes_redundant(&left)
        });
        supersede.iter().chain(goes).cloned().collect()
    };
    // Ruling 29: no candidate is staged that dedup would remove again.
    let foreseen = foresee(app, &title, Replacing::Film, Taking::Every).await;
    // The swap prunes the superseded copies and repoints the film's slot, so a read of any copy
    // holds it back.
    let copies = copies_serving(app, MediaKind::Movie, tmdb_id, None).await;
    // Try ranked candidates best-first until one is adopted (in-tick fall-through), mirroring the
    // loops that look for a pack.
    for cand in ranked {
        let replaced = replaced_by(Some(&quality_promised(&cand)));
        if !foreseen.lasts(&cand, &replaced).await {
            continue;
        }
        // Read re-check before staging each candidate (mirrors `replace_pack`).
        if being_read(app, &copies, idle_window).await {
            return Err(UpgradeSkip::Deferred(
                "a copy of the film is being read; deferring upgrade".into(),
            ));
        }
        may_stage(app).await?;
        match app.may_add(MediaKind::Movie, tmdb_id, &cand.info_hash) {
            MayAdd::Yes => {}
            MayAdd::NotThisOne => continue,
            MayAdd::NoMore => return Err(UpgradeSkip::Deferred(ENOUGH_REPLACED.into())),
        }
        // The bar is asked again once the file was read (rule 17 of the points design).
        match stage_and_verify(app, tmdb_id, &req, &cand, &|file| {
            bar.gives_way_to(file, prefs)
        })
        .await
        {
            Ok(staged) => {
                let mut replaced = supersede.clone();
                if !beside.is_empty() {
                    // The new copy as its file was read, which its check has just stored.
                    let read = app.store.try_languages_of(&staged.hash).await;
                    let (read, _) = read.unwrap_or_default();
                    let path = &staged.slot_files[0].1;
                    let wanted = crate::languages::Wanted::of(prefs, &req);
                    let new = quality_as_read(&read, path, &QualitySummary::of(&cand), &wanted);
                    replaced = replaced_by(new.as_ref());
                }
                let swapped = apply_upgrade(
                    app,
                    staged,
                    PrunePlan::Replaced(ReplacedPrune {
                        title: (MediaType::Movie, tmdb_id),
                        found_for: FoundFor::Film,
                        replaced,
                        config: app.config.clone(),
                    }),
                    idle_window,
                )
                .await;
                match swapped {
                    Ok(()) => {}
                    Err(SwapSkip::Undone(reason)) => {
                        info!("upgrade: tmdb {tmdb_id} {reason}; trying the next release");
                        continue;
                    }
                    Err(skip) => return Err(skip.into()),
                }
                info!(
                    "upgrade: tmdb {} swapped to {}",
                    tmdb_id,
                    short_hash(&cand.info_hash)
                );
                return Ok(());
            }
            // Candidate-specific reject (already blacklisted where warranted) → try the next best.
            Err(UpgradeSkip::NoChange(_)) => continue,
            // Transient provider/probe glitch → stop; retry the whole title next tick. A busy
            // provider ends the pass.
            Err(skip @ (UpgradeSkip::Deferred(_) | UpgradeSkip::Busy(_))) => {
                if ruled_out {
                    note_a_refusal(app, &title, &FoundFor::Film, &cand.info_hash);
                }
                return Err(skip);
            }
        }
    }
    found_nothing().await;
    Err(UpgradeSkip::NoChange(
        "no acceptable upgrade candidate".into(),
    ))
}

#[cfg(test)]
mod tests;
