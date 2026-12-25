//! The screens of a change of what a copy's files are, drawn by a copy's page for an admin and by a
//! title's page for a member changing a title on their own list: the search for the right title,
//! the season and episode of a show chosen for one file or one episode, the screen that says what
//! the change does and confirms it, and a refusal in place of any of them. A copy's page draws the
//! screens that keep a file whatever its languages, or stop keeping it, with the same parts.

use super::copy::{record_name, sentences_for, To, CHANGING, CHECKING};
use super::not_found;
use crate::correcting::{Plan, Refused, Target};
use crate::scraper::MediaKind;
use crate::torrents::TitleRef;
use crate::ui::html::{layout, Nav, Notice};
use crate::ui::http::{page, Form};
use crate::ui::title_search::{
    find_by_imdb, imdb_number, query_of, read_searches, results_region, results_said, searches_of,
    store_stubs, year_of, Hit, HINT, NO_MATCH, NO_MATCH_WITH_YEAR, NO_NUMBER_MATCH, RESULTS,
    SEARCHING, UNAVAILABLE,
};
use crate::ui::Ctx;
use crate::users::UserRecord;
use crate::vfs::MediaType;
use dav_server::body::Body;
use hyper::{Response, StatusCode};
use maud::{html, Markup};
use std::collections::HashMap;
use tracing::warn;

/// What one page's screens say, and how they are drawn and logged.
pub(super) struct Words {
    /// The sentence of a refusal on a screen loaded, which changed nothing and does not say so.
    pub(super) unsent: fn(Refused) -> &'static str,
    /// The sentence of a refusal of a change sent, which says that nothing was changed.
    pub(super) sent: fn(Refused) -> &'static str,
    /// The status a screen drawn with a refusal answers with.
    pub(super) status: fn(Refused) -> StatusCode,
    /// The words of the link back to the page the screens belong to.
    pub(super) back: &'static str,
    /// What the season and episode screen asks about: "Which episode of Breaking Bad (2008) is
    /// {which}?".
    pub(super) which: &'static str,
    /// The class of the screens' article.
    pub(super) class: &'static str,
    /// Who a warn line of the confirming screen names, as "A copy's confirming screen".
    pub(super) asker: &'static str,
    /// Who a warn line of the search names, as "A copy's search".
    pub(super) searcher: &'static str,
}

/// The screens of one change: the request, the page they belong to, the heading and the lines that
/// say what is changed, and the fields that name it, which every form and link carries.
pub(super) struct Steps<'a> {
    pub(super) ctx: &'a Ctx,
    pub(super) words: &'static Words,
    /// The address of the page the screens belong to: the way back, under which the forms are
    /// sent.
    pub(super) base: String,
    pub(super) heading: String,
    pub(super) subject: Markup,
    pub(super) carried: Vec<(&'static str, String)>,
    /// Whether the screen answers a change sent, whose refusals say nothing was changed.
    pub(super) sent: bool,
}

/// What a confirming form sends and says: the address it is sent to (`change` or `undo`), its
/// fields, its button's words at rest and while it waits, and what the screen says when the plan
/// would change nothing: loaded, and after a change sent.
pub(super) struct Confirm {
    pub(super) step: &'static str,
    pub(super) fields: Vec<(&'static str, String)>,
    pub(super) button: &'static str,
    pub(super) busy: &'static str,
    pub(super) nothing: [&'static str; 2],
}

impl Steps<'_> {
    /// The sentence of `refused` on this screen.
    pub(super) fn say(&self, refused: Refused) -> &'static str {
        if self.sent {
            (self.words.sent)(refused)
        } else {
            (self.words.unsent)(refused)
        }
    }

    /// A screen of the change, with `body` under its heading and its subject.
    pub(super) fn screen(&self, status: StatusCode, body: Markup) -> Response<Body> {
        page(
            status,
            layout(
                &self.heading,
                Some(&self.ctx.user),
                Nav::None,
                html! {
                    article class=(self.words.class) {
                        h1 { (self.heading) }
                        (self.subject)
                        (body)
                    }
                },
            ),
        )
    }

    /// The screen with a refusal in the problem colour and the way back, and no button.
    pub(super) fn refused(&self, refused: Refused, sentence: &str) -> Response<Body> {
        self.stopped((self.words.status)(refused), sentence)
    }

    /// The screen with `sentence` in the problem colour and the way back, and no button, answering
    /// with `status`.
    pub(super) fn stopped(&self, status: StatusCode, sentence: &str) -> Response<Body> {
        self.screen(
            status,
            html! {
                p.problem role="alert" { (sentence) }
                p.alone { (self.back()) }
            },
        )
    }

    /// The screen with `sentence` as a plain notice and the way back, and no button: a step that
    /// was done already, which is no problem.
    pub(super) fn done_already(&self, sentence: &str) -> Response<Body> {
        self.screen(
            StatusCode::OK,
            html! {
                (Notice::plain(sentence))
                p.alone { (self.back()) }
            },
        )
    }

    /// The screen of `refused` in its own sentence.
    pub(super) fn refuse(&self, refused: Refused) -> Response<Body> {
        self.refused(refused, self.say(refused))
    }

    /// The address the change's forms are sent to: `…/change` or `…/undo`.
    pub(super) fn address(&self, step: &str) -> String {
        format!("{}/{step}", self.base)
    }

    /// The link back to the page the screens belong to, which changes nothing.
    fn back(&self) -> Markup {
        html! { a href=(self.base) { (self.words.back) } }
    }

    /// The search for the right title, with TMDB's films and shows for `q` when it is given, each a
    /// link that carries the choice, but `now`, the title a choice would change nothing to. The
    /// form is the Search page's, with its one filled button.
    pub(super) async fn search(&self, form: &Form, now: Option<TitleRef>) -> Response<Body> {
        let here = self.address("change");
        let query = query_of(form.get("q"));
        let carried: String = self
            .carried
            .iter()
            .map(|(field, value)| format!("{field}={value}&"))
            .collect();
        let found = if query.is_empty() {
            None
        } else {
            Some(search(self.ctx, &query, self.words.searcher).await)
        };
        // What a screen reader hears once `app.js` draws the results: how many lines the list
        // holds, `now`'s line without a link among them, or the sentence drawn in their place.
        let said = match &found {
            None => None,
            Some(Err(())) => Some(UNAVAILABLE.to_string()),
            Some(Ok((hits, _))) if hits.is_empty() => {
                Some(search_nothing(self.ctx, &query).to_string())
            }
            Some(Ok((hits, _))) => Some(results_said(hits.len())),
        };
        let results = match &found {
            None => html! {},
            Some(Err(())) => html! { p.problem { (UNAVAILABLE) } },
            Some(Ok((hits, _))) if hits.is_empty() => {
                html! { p.dim { (search_nothing(self.ctx, &query)) } }
            }
            Some(Ok((hits, further))) => html! {
                ul.picks {
                    @for hit in hits {
                        @let to = match hit.key.0 {
                            MediaType::Movie => To::Film(hit.key.1),
                            MediaType::Show => To::Show(hit.key.1),
                        };
                        @let title = TitleRef { kind: MediaKind::from(&hit.key.0), tmdb_id: hit.key.1 };
                        @let words = html! {
                            (hit.result.title.trim())
                            @if let Some(year) = year_of(hit.result.release_date.as_deref()) {
                                " (" (year) ")"
                            }
                            @if hit.key.0 == MediaType::Movie { " · Film" } @else { " · Show" }
                        };
                        li {
                            @if now == Some(title) {
                                (words) " · DMM shows it as this now"
                            } @else {
                                a href=(format!("{here}?{carried}to={}", to.value())) data-busy=(CHECKING) {
                                    (words)
                                }
                            }
                        }
                    }
                }
                @if *further {
                    p.dim { "Only TMDB's first results are shown. A year after the title narrows the search." }
                }
            },
        };
        self.screen(
            StatusCode::OK,
            html! {
                // It searches as the person types, into the results region (`data-live`), with
                // the carried fields.
                form method="get" action=(here) data-live=(RESULTS) role="search" class="search" data-busy=(SEARCHING) {
                    @for (field, value) in &self.carried {
                        input type="hidden" name=(field) value=(value);
                    }
                    label for="q" { "Search for the film or show it really is" }
                    input #q type="search" name="q" value=(query) maxlength="100" aria-describedby="q-hint" autofocus;
                    button.primary type="submit" { "Search" }
                    p class="hint" id="q-hint" { (HINT) }
                }
                (results_region(said.as_deref(), results))
                p.alone { (self.back()) }
            },
        )
    }

    /// The season and episode of the show `to` chosen for one file or one episode, filled in with
    /// `filled`, the season, the episode and the last episode, with what was not a season and
    /// episode said in the problem colour when `given`.
    pub(super) async fn episode(&self, to: To, filled: [String; 3], given: bool) -> Response<Body> {
        let To::Show(show) = to else {
            return not_found(Some(&self.ctx.user));
        };
        let show_name = self
            .ctx
            .app
            .store
            .get_title(MediaType::Show, show)
            .await
            .and_then(|r| record_name(&r))
            .unwrap_or_else(|| "the show".to_string());
        let [season, episode, last] = filled;
        self.screen(
            if given {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::OK
            },
            html! {
                p { "Which episode of " (show_name) " is " (self.words.which) "?" }
                @if given {
                    p.problem role="alert" { "Give the season and the episode as numbers, the last episode no earlier than the first." }
                }
                form.fields method="get" action=(self.address("change")) data-busy=(CHECKING) {
                    @for (field, value) in &self.carried {
                        input type="hidden" name=(field) value=(value);
                    }
                    input type="hidden" name="to" value=(to.value());
                    label for="season" { "Season" }
                    input #season type="text" inputmode="numeric" name="season" value=(season);
                    label for="episode" { "Episode" }
                    input #episode type="text" inputmode="numeric" name="episode" value=(episode);
                    label for="last" { "Last episode, when the file holds more than one" }
                    input #last type="text" inputmode="numeric" name="last" value=(last);
                    button.primary type="submit" { "Next" }
                }
                p.alone { (self.back()) }
            },
        )
    }

    /// The confirming screen of a change (rule 37) to `to`, named as `target`, of `planned`: the
    /// form carries the fields that name what is changed, the target and the plan's fingerprint
    /// (rule 38).
    pub(super) async fn confirm_change(
        &self,
        planned: Result<Plan, Refused>,
        problem: Option<Refused>,
        to: To,
        target: Target,
    ) -> Response<Body> {
        let mut fields = self.carried.clone();
        fields.push(("to", to.value()));
        if let Target::Episodes {
            season,
            first,
            last,
            ..
        } = target
        {
            fields.push(("season", season.to_string()));
            fields.push(("episode", first.to_string()));
            fields.push(("last", last.to_string()));
        }
        let confirm = Confirm {
            step: "change",
            fields,
            button: "Change it",
            busy: CHANGING,
            nothing: [
                (self.words.unsent)(Refused::NothingToChange),
                (self.words.sent)(Refused::NothingToChange),
            ],
        };
        self.confirming(planned, problem, confirm).await
    }

    /// A confirming screen of `planned`, a change or the removal of a correction: what it does, in
    /// sentences, and a form with one filled button. A plan refused draws its sentence in the
    /// problem colour and no button. `problem` is a refusal of the change just sent, drawn above
    /// the screen as it is now.
    pub(super) async fn confirming(
        &self,
        planned: Result<Plan, Refused>,
        problem: Option<Refused>,
        confirm: Confirm,
    ) -> Response<Body> {
        let plan = match planned {
            Ok(plan) => plan,
            Err(Refused::NothingToChange) => {
                let [unsent, sent] = confirm.nothing;
                return self.refused(
                    Refused::NothingToChange,
                    if self.sent { sent } else { unsent },
                );
            }
            Err(refused) => return self.refuse(refused),
        };
        let drawn = plan.fingerprint();
        if drawn.is_empty() {
            return self.refuse(Refused::Unsaved);
        }
        let users: HashMap<String, UserRecord> = match self.ctx.app.store.try_all_users().await {
            Ok(users) => users.into_iter().map(|u| (u.id.clone(), u)).collect(),
            Err(e) => {
                warn!("{} could not read the users: {e}", self.words.asker);
                return self.refuse(Refused::Unreadable);
            }
        };
        // Each copy's listing, so its files on nothing are said to be beside the title the tree
        // shows them beside.
        let listings: HashMap<String, crate::rd_client::TorrentInfo> = (self.ctx.app.store)
            .load_all_infos()
            .await
            .into_values()
            .map(|info| (info.hash.to_ascii_lowercase(), info))
            .collect();
        // The tree shows an extra an admin keeps, and every one while this cannot be read.
        let keeps = match self.ctx.app.store.try_all_keeps().await {
            Ok(keeps) => Some(keeps),
            Err(e) => {
                warn!("{} could not read the kept files: {e}", self.words.asker);
                None
            }
        };
        let viewer = Some(self.ctx.user.id.as_str());
        let said = sentences_for(&plan, &users, &listings, keeps.as_ref(), &|_| None, viewer);
        let status = problem.map_or(StatusCode::OK, self.words.status);
        let mut confirm = confirm;
        confirm.fields.push(("drawn", drawn));
        self.confirms(status, problem.map(self.words.sent), &said, &confirm)
    }

    /// A confirming screen that says `said`, what the step does, one sentence a line, above a form
    /// with one filled button that sends `confirm`'s fields, and the way back. `problem` is drawn
    /// above them in the problem colour.
    pub(super) fn confirms(
        &self,
        status: StatusCode,
        problem: Option<&str>,
        said: &[String],
        confirm: &Confirm,
    ) -> Response<Body> {
        self.screen(
            status,
            html! {
                @if let Some(problem) = problem {
                    p.problem role="alert" { (problem) }
                }
                ul.effects {
                    @for sentence in said {
                        li { (sentence) }
                    }
                }
                div.actions {
                    form.inline method="post" action=(self.address(confirm.step)) data-busy=(confirm.busy) {
                        @for (name, value) in &confirm.fields {
                            input type="hidden" name=(name) value=(value);
                        }
                        button.primary type="submit" { (confirm.button) }
                    }
                    (self.back())
                }
            },
        )
    }
}

/// What a search for `query` that found nothing says.
fn search_nothing(ctx: &Ctx, query: &str) -> &'static str {
    if imdb_number(query).is_some() {
        NO_NUMBER_MATCH
    } else if searches_of(query, ctx.now).len() > 1 {
        NO_MATCH_WITH_YEAR
    } else {
        NO_MATCH
    }
}

/// TMDB's films and shows for `query`, as the Search page finds them on its first page, and
/// whether TMDB has more; `Err` when TMDB gave no answer within the page's bound, logged at warn as
/// `searcher`'s. The titles found get a stored record when they have none, so the next screens can
/// name them.
async fn search(ctx: &Ctx, query: &str, searcher: &str) -> Result<(Vec<Hit>, bool), ()> {
    let tmdb = &ctx.app.tmdb_client;
    let (hits, further) = if let Some(number) = imdb_number(query) {
        let hits = find_by_imdb(tmdb, number, ctx.tmdb_wait, searcher).await?;
        (hits, false)
    } else {
        let searches = searches_of(query, ctx.now);
        let Some(found) = read_searches(tmdb, &searches, 1, ctx.tmdb_wait).await else {
            return Err(());
        };
        (found.hits, found.further)
    };
    store_stubs(&ctx.app.store, &hits).await;
    Ok((hits, further))
}
