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
  ...TITLES.map((key) => page(`title-${key.replaceAll('_', '-')}`, (s) => s.titles[key].path)),
  page('users', () => '/ui/users', false),
  page('finished', () => '/ui/finished', false),
  page('settings', () => '/ui/settings', false),
  page('about', () => '/ui/about'),
];

/** The sign-in page, which the household shows to anyone signed out. */
export const signInPage = page('signin', () => '/ui/signin');

/** The page an address with no page answers, with status 404. */
export const notFoundPage = page('not-found', () => '/ui/no-such-page');
