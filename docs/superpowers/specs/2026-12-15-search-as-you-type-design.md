# Search as you type: design

The owner asked on 14 December 2026 for every search box to search as the person types, without a press of Search.
That covers the Search page and the box "Search for the film or show it really is" on the change screens, both an admin's (`/ui/copy/{id}/change`) and a member's (`/ui/title/{m|s}/{id}/change`).
The owner agreed to the design below on 15 December 2026.

## Why

A person finds a title in fewer steps, and sees sooner when a spelling matches nothing.

## Goals

- Results come while the person types, on the Search page and on both change screens.
- Nothing a person can do today stops working, with the script or without it.

## Non-goals

- No change to what a search asks TMDB, how results are ordered, or what a card or a result says.
- No change to "More results", to the add buttons on the cards, or to the steps after a result is chosen.
- No suggestions drawn under the box; the results are the page's own list.

## Anti-goals

These would make it a failure even if it works:

- A page that needs the script. Every page works without it (`DESIGN.md`, `ui-tests/specs/no-script.spec.js`).
- An older answer drawn over a newer one, so the list does not match the box.
- A list that jumps while the person reads it, or a box that loses the cursor.
- A screen reader that speaks on every key.
- A history entry for every key, so Back walks through half-typed words.

## Constraints

- `app.js` holds no sentence of its own: every word it shows comes from the page the service drew.
- The content security policy allows a request to the service itself (`connect-src 'self'`) and no inline script or style.
- A search waits for TMDB 15 seconds at most, as now, and each search can be two TMDB searches when the words end in a year.
- Each search stores a title record for every result it shows, so that the result's page opens. More searches leave more of these. The daily maintenance deletes the ones nothing names (`Store::prune_unnamed_titles`), so they do not build up.
- Page wording follows `DESIGN.md`.

## Approaches

1. The script asks for the same address the form would load (`?q=…`, the form's other fields included) and puts the new page's results in place of the old ones. There is no new route, and one piece of server code draws the results for both the script and a page without it. A search's whole page is drawn on each request, which costs little beside the TMDB calls.
2. A route that answers with the results alone. The server would then draw results in two places that must be kept in step.
3. A route that answers with JSON, drawn by the script. The script would then hold the cards' markup and every sentence of the results, against the first constraint.

My call is approach 1, since it keeps one source for the results and needs no new route. The owner left the how to me.

## The design

- A search box that searches as the person types is marked so in its markup. The Search page's form and the change screens' form carry the mark; no other form does.
- The script searches once the person has stopped typing for 0.4 seconds and the box holds at least two characters once its spaces are trimmed. A search whose words equal the last search's makes no request.
- The request is for the form's own address with the form's fields, as a press of Search would send them. A newer search stops the one still on its way, and an answer that is not the newest is dropped, so an older answer never replaces a newer one.
- The answer's results take the place of the page's results. The heading, the form, the box, what was typed and where the cursor is stay as they are. A notice of an earlier list change goes with the old results.
- The address of the page becomes the one the search asked for, without a new history entry, so a reload or a Back to this page shows the same results.
- An empty box empties the results, and the address loses its query.
- While a search is on its way the Search button waits as it does when pressed: it says "Searching…", keeps its width and height, and is marked busy. It goes back to rest when the answer is drawn, or when the request fails.
- A request that fails (no answer, a status other than 200, or an answer with no results region) leaves the results as they were. Search and Enter still send the form as now.
- Once an answer is drawn, a screen reader hears one sentence, from a region of the page that only announces: the number of results, as "1 result." or "12 results.", or the sentence the results say in place of a list ("Nothing matches that. …", "Search got no answer from TMDB. …"). The page draws the sentence; the script only moves it into the region.
- Without the script, every page is as it is today.

## Left to the builder

- The names of the mark and of the results region in the markup.
- How the region that announces is hidden from sight, using what `app.css` already has where it can.
- How the script shares the button's waiting look with the code that draws it at a press.
- The browser tests that show each point above, in the four browsers, with the fixtures' TMDB stub held where a test needs an answer to come late.
