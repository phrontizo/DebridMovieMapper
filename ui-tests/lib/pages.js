// The pages of the household scenario, each with a name for the screenshots and the measurements,
// its address in a scenario `s`, and whether a member (not an admin) can open it.

/** The content security policy every UI response carries (docs/modules/ui.md). */
export const POLICY =
  "default-src 'none'; style-src 'self'; script-src 'self'; connect-src 'self'; img-src 'self'; " +
  "form-action 'self'; frame-ancestors 'none'";

/** The one poster whose address fails on purpose: its 404 is the household's, not a fault. */
export const BROKEN_POSTER = '/ui/posters/w342/missing.jpg';

/** The titles of the household, by the name the control endpoint gives each. */
export const TITLES = [
  'listed',
  'leaving',
  'waiting',
  'not_found',
  'cannot_fetch',
  'kept',
  'in_a_set',
  'unsplit_set',
  'long_name',
  'no_poster',
  'broken_poster',
  'ended',
  'under_way',
  'season_coming',
  'fetching',
  'up_to_date',
  'partway',
  'search_only',
  'unfinished',
  'missing_episodes',
  'missing_cannot_fetch',
  'missing_fetching',
];

const page = (name, path, member = true) => ({ name, path, member });

/** Every page a signed-in user of the household can load with status 200. */
export const householdPages = [
  page('library', () => '/ui/library'),
  page('library-leaving', () => '/ui/library?show=leaving'),
  page('watchlist', () => '/ui/watchlist'),
  // A filter of My watchlist chosen in the address that holds none of the admin's titles: the row
  // with its chosen filter at 0, and the sentence that links back to the whole list.
  page('watchlist-waiting', () => '/ui/watchlist?show=waiting'),
  page('search', () => '/ui/search'),
  page('search-several', (s) => `/ui/search?q=${s.searches.several}`),
  page('search-none', (s) => `/ui/search?q=${s.searches.none}`),
  page('search-failing', (s) => `/ui/search?q=${s.searches.failing}`),
  // The view of two pages of a search whose second page TMDB refuses, which falls back to the first
  // and says so above "More results" (finding 47 of the follow-up).
  page('search-more-failing', (s) => `/ui/search?q=${s.searches.more_failing}&pages=2`),
  // The search that finds TMDB's collection above one of its films.
  page('search-collection', (s) => `/ui/search?q=${encodeURIComponent(s.searches.collection)}`),
  // TMDB's collection of four films, one of which the admin lists.
  page('collection', (s) => s.collection.path),
  ...TITLES.map((key) => page(`title-${key.replaceAll('_', '-')}`, (s) => s.titles[key].path)),
  // A copy's page, which only an admin is given: the item DMM could not identify, and the copy
  // with a file a person corrected. Then the screens of a change of that copy's film file: the
  // search for the right title with its results, the season and episode of a show found, the
  // screen that confirms the change to the first film found; and the screen that confirms the
  // removal of the correction.
  page('copy-unmatched', (s) => s.copies.unmatched, false),
  page('copy-corrected', (s) => s.copies.corrected, false),
  page('copy-change-search', (s) => `${s.copies.corrected}/change?file=0&q=${s.searches.several}`, false),
  page('copy-change-episode', (s) => `${s.copies.corrected}/change?file=0&to=s.302`, false),
  page('copy-change-confirm', (s) => `${s.copies.corrected}/change?file=0&to=m.301`, false),
  page('copy-undo-confirm', (s) => `${s.copies.corrected}/undo?file=1`, false),
  // The page of a pack whose episode files each say what DMM read of their languages: one passed,
  // one has the wrong sound, one lacks the wanted subtitles, one is not checked yet and one Alex
  // keeps whatever its languages. Then the form that marks one episode file of that pack as bad,
  // whose other file Alex marked already, with its five reasons; the screens that keep the file
  // without the wanted subtitles and that stop keeping the one Alex keeps; and a film's copy Alex
  // marked as bad, whose search found nothing else.
  page('copy-pack', (s) => s.copies.pack, false),
  page('copy-bad-form', (s) => `${s.copies.pack}/bad?file=2`, false),
  page('copy-keep', (s) => `${s.copies.pack}/keep?file=2`, false),
  page('copy-unkeep', (s) => `${s.copies.pack}/unkeep?file=4`, false),
  page('copy-marked-bad', (s) => s.copies.marked_bad, false),
  // The releases of a title, which only an admin's page lists: those of a film the library holds,
  // with a line of each mark and the greyed lines of a hard filter; those of an episode of a show,
  // with a pack of its season and a release of several seasons; and a film whose pick is being
  // fetched.
  page('title-releases', (s) => `${s.releases.film.path}?releases=1`, false),
  page('title-releases-show', (s) => `${s.releases.show.path}?releases=1&season=1&episode=2`, false),
  page('title-picked', (s) => s.releases.picked.path, false),
  // A show the search numbers differently, whose one copy lost its episodes: the list of an
  // episode the search knows by another number, under the sentence about the copy; and the copy's
  // page, which says so too.
  page('title-numbered', (s) => `${s.numbered.show.path}?releases=1&season=${s.numbered.season}&episode=${s.numbered.episode}`, false),
  page('copy-lost', (s) => s.numbered.copy, false),
  page('users', () => '/ui/users', false),
  page('finished', () => '/ui/finished', false),
  page('settings', () => '/ui/settings', false),
  page('about', () => '/ui/about'),
];

/** The sign-in page, which the household shows to anyone signed out. */
export const signInPage = page('signin', () => '/ui/signin');

/** The page an address with no page answers, with status 404. */
export const notFoundPage = page('not-found', () => '/ui/no-such-page');
