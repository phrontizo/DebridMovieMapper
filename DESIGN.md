# Design direction for the web UI

The owner gave this direction on 30 November 2026, in answer to five questions.
It is the direction for everything under `/ui`.
The words under the headings from Identity to Dial are the owner's, with nothing added.
The Wording section says which of its lines are the owner's.

## Identity

It's a movie and show watchlist.

## Personality and mood

It should feel like Trakt, but without any gamification.

## Colour

It should follow the light or dark setting of the device.
No preference on colour.

## Typography

No preference.

## Dial

ENERGY 1 / RHYTHM 1 / MOTION 1

## Wording

The owner set the first rule earlier, in the watchlists design and in the plan of the Settings page: the pages say "the library", and never "torrent" or "cached" for what it holds.

On 1 December 2026 the owner named the three things the pages talk about, in these words:

> The Library is the list of films and shows. The Debrid Service is TorBox or Real Debrid. DMM or Debrid Movie Mapper is probably what you mean by we. Use DMM and make sure it's referred to as DMM in the readme.

Asked whether the pages say "movie" or "film", the owner answered "Film".

The rules below apply those answers.
They are Claude's reading of them, and the owner read them in the follow-up of 6 December 2026 and agreed; on 7 December 2026 the owner read the second follow-up and agreed with the ten choices it named, which the Decisions list.
A line marked as added with the fixes of 6 December 2026, or with the search changes of 7 December 2026, came after the first reading, and its mark says whether the owner agreed with it in the second; one marked as added after the follow-up of 7 December 2026 came after both. A bullet of several lines carries the mark once, at its end, for the whole bullet, unless its later lines end with marks of their own: then each mark covers its own line, and a first line with none came before the first reading (this last clause added after the follow-up of 7 December 2026; the owner has not seen it).

- "The library" is the films and shows that are held. It does nothing itself: it does not look, fetch or identify.
- "The debrid service" is where the library's files are kept, which is TorBox or Real-Debrid. The Settings page, setup's connections screen and the About page may name the two. The Settings page also says "token", since that is what the admin types.
- "DMM" is the program, and it is the one that looks, fetches, identifies, tries again and removes. The pages never call it "the service" or "we". The About page and the README give its full name once, as "DebridMovieMapper (DMM)".
  Every page's title ends with " · DMM", as in "My watchlist · DMM" or "Sign in · DMM", so that a browser's tab says what the page belongs to, and every page shows the name "DMM" in plain text, where Layout says (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- The pages say "film" and never "movie", except inside a name: the folder `Movies/`, another product's name, or DebridMovieMapper.
- The pages never say "torrent" or "cached", and say "debrid" only in "the debrid service".
- A torrent that holds more than one title is "a set", never a collection: "a set of 24 films", or "a set of 3 titles" when it holds a show. A title on no list that its set keeps reads "In a set with Quantum of Solace, so it stays", and a copy's line on a title's page says "part of a set of 24 films" (this is the wording of the torrent-holds-files design of 8 December 2026, which the owner approved on 10 December 2026; the owner has not read the pages that use it). Such a title's ribbon reads "In a set" (added with the build of that design; the owner has not seen it).
- What the debrid service holds for one release is "a copy", and what it is made of are its "files". An admin's pages may show a copy's name at the debrid service and its files' names; a member's page never shows either (added with the build of 13 December 2026; the owner has not read it on the pages).
- A copy whose every video file a person said is not a film or an episode is "Set aside" on its ribbon, in the neutral colour of "Unmatched", and its line reads "Set aside: someone said this is not a film or an episode" (added with the build of 13 December 2026; the owner has not read it on the pages).
- What the release search finds for a title is "a release", and the one DMM would fetch is "DMM's choice". An admin may "pick" a release, "Never fetch this" turns one away, and "Allow again" undoes that; a member's page shows none of it (added with the build of 15 December 2026; the owner has not read it on the pages).
  A release a filter dropped names its filter: "A camera recording", "2160p, above the 1080p limit set in Settings", "Not ready and no one shares it" (added with the build of 15 December 2026, the limit's words with the build of 16 December 2026; the owner has not read it on the pages).
  A release that only the resolution limit keeps out offers "Pick anyway", a button that is not filled, with "DMM replaces it when a release within the limit turns up." beside it, and "Never fetch this"; no other filtered release offers a button (added with the build of 16 December 2026; the owner has not read it on the pages).
  When the search numbers an episode differently from TMDB, the list of its releases starts with "The search knows this episode as S05E09." (added with the build of 16 December 2026; the owner has not read it on the pages).
  A copy of a show none of whose episodes TMDB lists is said once on the show's page and once on the copy's page: "None of the episodes in this copy is one TMDB lists, so they are not in the library. Correct it if you know which they are." (added with the build of 16 December 2026; the owner has not read it on the pages).
  On the show's page that sentence stands under the copy's own line, which leads to the copy's page and says, as any copy's line does, how far a pick of it has got and whether it was marked as bad; a member's page says nothing of the copy (added with the build of 16 December 2026; the owner has not read it on the pages).
  A show with several such copies has their lines together and the sentence once, under the last of them: "None of the episodes in these copies is one TMDB lists, so they are not in the library. Correct them if you know which they are." (added with the build of 16 December 2026; the owner has not read it on the pages).
  A file whose name gives only episodes TMDB does not list is not in the library, so the copy's page and the screens that change the file say "Not shown: TMDB lists none of the episodes its name gives." where another file says "Shown as: S03E09 of Money Heist (2017)"; the confirming screen calls it "the file shown as nothing", and removing a correction that puts it back says "Correction removed: Money.Heist.S01E05.1080p.mkv goes back to not being shown, since TMDB lists none of the episodes its name gives." (added with the build of 16 December 2026; the owner has not read it on the pages).
  After a change that left such a file, the notice says it is not shown: "Changed: the file of Money Heist (2017) is now S03E09 of Money Heist (2017). The other file is not shown, since TMDB lists none of the episodes its name gives.", or "Changed: the file of Money Heist (2017) is not shown, since TMDB lists none of the episodes its name gives." when every file it changed is one (added with the build of 16 December 2026; the owner has not read it on the pages).
  A release that holds a whole season says how many episodes TMDB lists for it, "Season 2, all 10 episodes", or "Season 2, every episode" when TMDB does not say (added with the build of 15 December 2026; the owner has not read it on the pages).
  A release that holds only some of a season, because the search counts that season as two, says "Part of season 2" (added with the build of 16 December 2026; the owner has not read it on the pages).
- The pages never say "the provider" or "the UI". A place where something was done on a page reads "here".
- A title whose name is not known reads "Title not known yet", never a TMDB number. The pages do not mention IMDB.
- DMM fetches a copy, and the pages say "fetch" for that act and never "download" in any form: "What can be fetched", "being fetched (42%)" (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- A page names a day DMM will act only when DMM will act then. A film that was not found names the day DMM looks again ("DMM looks again on 7 Dec."); a show says "DMM keeps looking.", since DMM goes on to a show's other episodes sooner than any one miss says (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
- A notice calls such a title "The title", as in "The title is off your list.". A card and a heading name a thing, and "Title not known yet" does that; a sentence about the title needs a subject that reads as one.
- On My watchlist, where every title is the viewer's, a card never says "your list": it names the others, "Also on Jo's list" or "Also on James's and Jo's lists", after the title's state when it has one, "Kept forever, also on Jo's list", and as a sentence of its own after a state that ends in a full stop, "Not found yet. DMM looks again on 7 Dec. Also on Jo's list.", or that holds a colon, after which "also" would read as said of what follows it: "Cannot be fetched: its details are incomplete. Also on Jo's list.".
  Every other page names the viewer's list in words that parse with any number of others: "On your list and Jo's", "On your list and on James's and Jo's".
  A title another lister keeps and the viewer does not says whose keep it is, so that the line does not read as the viewer's own mark: "Also on Jo's list, where it is kept forever", "Also on James's and Jo's lists, kept forever by Jo", and elsewhere "On your list and Jo's, kept forever by Jo" (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
- A show on a list that misses episodes says them in place of its state, in the words of a title's state. It names up to three episodes by their codes and counts any more: "On your list, S02E05 not found yet, S02E06 and S02E07 waiting to be fetched. DMM keeps looking.", "5 episodes waiting to be fetched", and on My watchlist "S02E05 not found yet. DMM keeps looking. Also on Jo's list.". The reason an episode cannot be fetched closes the line as a sentence that names the show, so that it is not read as said of the episodes after it: "S02E01 cannot be fetched, S02E02 being fetched. The show's details are incomplete.".
- The Settings page says "account" as well as "token", and the users page speaks of Jellyfin accounts. The library, the watchlist, a title's page, the Finished titles page and setup's library step do not say "account".
- The About page may also name Torrentio, where it credits what DMM works with.

## Decisions

Claude made these choices on 1 December 2026, on the owner's instruction to fix what the audit of 30 November 2026 found.
The owner read them in the follow-up of 6 December 2026 and agreed with the eight choices it named: the palette and the rest of these Decisions, the words, My watchlist's four headings, a notice after every change, "Add to my list" above the overview, buttons that grow while they wait, tables drawn as blocks up to 768 pixels, and targets of 32 pixels with a mouse and 44 under a finger.
On 7 December 2026 the owner read the second follow-up and agreed with the ten choices it named: the search's results in TMDB's order, films and shows in turn, with a year's titles first; "More results", one page more at each press up to five, under a count of what matches; the hint's example, "Dune 2021"; an IMDB id or address taken by the search, which the README says, as the owner asked, and no page mentions; a waiting button back at rest after a minute; a card's name as high as its words, with its poster as the target; the bar in one row with "Menu" up to 48 rem, and DMM's name in the footer there; the order inside My watchlist's groups; the state words "Waiting", "Cannot be fetched", "DMM looks again on 7 Dec." and "DMM keeps looking.", and whose keep a title is; and a change made from a card landing on its notice, in the card.
A line marked as added with the fixes of 6 December 2026 came after the first reading: the owner asked for the fix, and the mark says whether the owner agreed with it in the follow-up of 7 December 2026 or has not seen it in this form; one marked as added with the search changes of 7 December 2026 came after the owner's report that two films could not be found, and the owner agreed with it in the follow-up of 7 December 2026; one marked as added after the follow-up of 7 December 2026 came after both, and the owner has not seen it. A bullet of several lines carries the mark once, at its end, for the whole bullet, unless its later lines end with marks of their own: then each mark covers its own line, and a first line with none came before the first reading (the clauses on the search changes and on a bullet whose lines carry marks of their own added after the follow-up of 7 December 2026; the owner has not seen them).
Each line gives what a choice marks and why, so that a later change can be held to it.
Every colour is a token at the top of `src/ui/static/app.css`, defined once for the light theme and once for the dark one, and no rule below the tokens names a colour of its own.
The radii, the spacing steps and the text sizes are tokens there too, defined once for both themes.
Below the tokens, every radius is a radius token, 0, or `50%` for an initial's circle; every margin, padding, gap and inset is a spacing step, 0 or `auto`; and every text size is a step of the type scale, but for a form control, which takes the size of the text around it.
A radio button and its dot take `50%` too, since a radio button is round on every device and people know it by that shape (added with the build of 15 December 2026; the owner has not read it on the pages).
The least height of what can be pressed is a target token.
A width, a height and a line height are written where they are used.

### Colour

The posters carry the colour, and the page around them stays quiet.
The neutrals are warm: paper and ink in the light theme, and a dim room in the dark one, a warm near-black that is not a blue-black.
No value is GitHub's, Trakt's or any other product's palette.

- `--bg` is the page, and the words on any filled colour, so a ribbon or a filled button needs no colour of its own for its text.
  The tick on a ticked box is in it too, as words on a filled colour are (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- `--bg-bar` is the navigation bar, a notice, the pressed view, a button held down and an initial's circle: one step off the page, so a band reads as a band.
  A button held down takes it with its words in `--text`, filled or plain, so a press shows on every button that can be pressed, nothing moves, and the words keep their contrast.
  The bar's "Menu" takes it while it is open, as the pressed view does (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- `--text` is everything a person reads, at well over 4.5 to 1 in both themes, a ticked box, and the edge of a filter under the pointer.
- `--text-dim` is what is secondary (a year, a card's reason, a hint, a table's head) and the ribbon of a plain fact, so a neutral ribbon reads as no state.
- `--border` is a table's rules and the edge of a box, a notice or a badge; it is faint, since a box groups things and cannot be pressed.
- `--border-control` is the edge of a text box, a select, a plain button, the view switch and a filter, at 3 to 1 or more against the page and the bar, so that a person with low vision can find each control.
  It is also the edge of an unticked box and of the bar's "Menu" (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- `--poster-bg` is a poster that has no image, with the title's name on it in `--text`.
- `--accent`, a deep petrol between blue and green and nearer blue, marks a link, the current page and the current filter, the focus ring, the outline of the viewer's own titles, a screen's one main action, and "Fetching", and since it reads as a link in both themes and sits far from red, amber and green, it is never taken for a state.
- `--problem`, a red, marks what a person may have to act on: "Not found yet", a refusal, a refused field and the words of a refused tick, a failure to read another service (such as "Search got no answer from TMDB." or "Your progress could not be read just now."), and a button that confirms a deletion.
  It also marks "Cannot be fetched", since that and "Not found yet" both say that a listed title has no copy and DMM is not getting one, and the person may want to remove it (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
  And it edges a refused tick's box, as it edges a refused text box, now that the stylesheet draws the box (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
  And it marks "DMM could not check. Try again.", which a title's page puts before the link that checks what can be fetched when that check fails, as a failure to read (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- `--caution`, an amber, marks "Leaving", setup's "No list: leaves" and a note of caution beside a setting or on setup's connections screen: something goes unless someone acts.
- `--good`, a green, marks "Kept forever" and a notice that says what the person did was done.

Each state has one colour everywhere, so that a family member can learn what a colour means, and on every poster the same ribbon: a title's page carries on its poster the ribbon its card carries, and the status sentence under the name stays in ink, since text in the accent would pass for a link.
A listed title the library holds no copy of, for which no run has recorded anything, says "Cannot be fetched" wherever it is drawn, its page from the first view and every card, when its record, as read from TMDB, has no IMDB id: each reads the record, and no page writes anything for it, since what DMM tries next is for DMM's runs alone to record. A record read again with an IMDB id makes the title "Waiting" again, and so does a copy of it that has left the account and holds one (added with the build of 16 December 2026; the owner has not read it on the pages); once a run has recorded a search that found nothing, or that the title has no IMDB id, what the run recorded decides instead, until a run tries the title again (added after the follow-up of 7 December 2026; the owner has not seen it).
One case differs for one view: when the page could not read the title from TMDB and the script's check finds a moment later that it has no IMDB id, the box says so under the "Waiting" ribbon; loaded again, the page says "Cannot be fetched" when TMDB answers for the record then, or within ten minutes from the check's answer, while the title's card says "Waiting" until a run marks it or its record is read (added after the follow-up of 7 December 2026; the owner has not seen it).
"Fetching" is DMM at work, so it takes the accent; a plain fact ("In a set", "Unmatched", "Not in the library") is neutral ("In a set" took the place of "Collection" with the build of the torrent-holds-files design of 8 December 2026; the owner has not seen it).
"Fetching" is kept for a title whose copy is coming in, and a listed title the library holds no copy of yet is "Waiting", a plain fact and neutral, since nothing is at work on it until DMM's next run (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
A show on a list that the library holds and that misses episodes carries one ribbon, that of the first of "Cannot be fetched", "Not found yet", "Fetching" and "Waiting" that any of those episodes is in, in that state's colour and in place of "Kept", so the poster says that something cannot be watched yet and the line under the name says what.
The outline of the viewer's own titles stands two pixels off the poster, so that it is read against the page and not against the poster, and My watchlist draws none, since every card there is the viewer's.
It is one pixel wide, half the focus ring's two, so that a person tabbing through a page does not take a poster for the thing that has the focus.
A card's name stands 0.75 rem below its poster, so that a focused name's ring keeps at least a step of the spacing scale from that outline and the two do not read as one thick line.
A refused tick's words take the problem colour, with the keyboard's focus or without it.
Its box, which the stylesheet now draws, is edged in the problem colour too, as a refused text box is, at 5.89 to 1 against the page in light and 6.95 in dark; the words were the mark while the box was the browser's own and had no edge a colour could mark (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
A ticked box is in `--text` and not in the accent: a table can hold dozens of ticks, and the accent would then be on the screen dozens of times.
The stylesheet draws every tick's box, since WebKit edges its own unticked box at 1.59 to 1 against the page in light and 1.85 in dark: unticked, a one-pixel edge in `--border-control` on the page's colour, 3.6 to 1 in light and 4.07 in dark; ticked, filled in `--text`, with the tick in `--bg` drawn as two edges of a small box turned by 45 degrees, since the stylesheet may load no image and nothing has a gradient; refused, edged in `--problem`; focused from the keyboard, the pages' focus ring, 2 pixels in the accent; a box that cannot be ticked has a faint edge (`--border`) on the bar's colour and, ticked, a fill of `--text-dim`, though no page draws one; and under forced colours the browser's own box comes back (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
The stylesheet draws a radio button the same way and for the same reason: as large as a tick's box, with the same edge on the page's colour, and chosen, an edge of `--text` round a dot of `--text`; under forced colours the browser's own comes back (added with the build of 15 December 2026; the owner has not read it on the pages).
Each state colour reaches 4.5 to 1 as text on the page, so the same pair holds on a ribbon or a filled button, where the words are in `--bg`.
A screen has at most one filled button, where the eye lands first: Sign in, Search on the search page, the add button on the page of a title the viewer does not list, the button that takes a setup step forward, and the confirming button of a confirmation page, in the problem colour when it deletes.
Every other button is plain, a card's buttons and each Save on the Settings page among them.
Every pair of text and background reaches 4.5 to 1 in both themes, and every control's edge and the focus ring reach 3 to 1.
A new colour belongs only when it marks something no token marks; it then joins the tokens for both themes and is checked against those ratios.
A new radius, space, text size or target belongs only when no step of its scale fits a new role; it then joins its scale as a token, with its reason in this section.

### Shape

- 4 pixels (`--radius-mark`) round a mark: a ribbon, or the "Set" badge beside a secret.
  A tick's box takes it too, since at 13 pixels it is as small as a mark, and 6 pixels would make it nearly round (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- 6 pixels (`--radius-control`) round a control: a text box, a select, a button, the view switch.
  The bar's "Menu" is a control and takes it too (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- 8 pixels (`--radius-box`) round a box, a poster, a notice and the sign-in card.

The radius grows with the size of the thing, so its shape says what kind of thing it is.
A full pill (`--radius-pill`) is only for a filter, which can be pressed, and a circle is only for a person's initial, so each of the two shapes means one thing.
A radio button is a circle too, the one exception, since that is the shape people know it by (added with the build of 15 December 2026; the owner has not read it on the pages).
Setup's step markers are plain numbered text in a row, the current step in the strong weight and a finished one with its tick, since they cannot be pressed and must not look as if they could.
Nothing has a shadow, a gradient or a glow, so nothing on the pages seems to float.
A test finds no gradient and no shadow in the stylesheet, not even a gradient of one colour, since axe cannot work out the contrast of text that lies over one.

### Spacing

The spacing scale is 0.25, 0.5, 0.75, 1, 1.5, 2 and 3 rem (`--space-1` to `--space-7`), and every margin, padding, gap and inset is one of its steps, 0 or `auto`.
Seven steps are enough to set a line apart from a line, a group from a group and a section from a section, and rem follows the text size a person has set.
One-pixel and two-pixel lines are not on the scale.
Nor is the scroll margin of a notice in a card, the window's height less 14 rem, or less 6 rem on a low window, since it places the notice by the window and not by the text (under Layout; added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).

### Targets

Everything that can be pressed has a least height, in one of two tokens:

- 2 rem (`--target-mouse`), 32 pixels, with a mouse on a wide screen: a mouse points to the pixel, and a card or a row of the users page stays compact.
- 2.75 rem (`--target-thumb`), 44 pixels, on a screen under 40 rem wide or under a finger (`pointer: coarse`): 44 pixels is the smallest a thumb presses without missing, and the audit asked for it.

The two hold for a button, a text box, a select, a navigation link, a filter, the view switch, the label of a tick, and a link that stands alone outside a sentence, such as the users table's Remove or the footer's About.
They hold for the bar's "Menu" too (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
They hold for the label of a radio button too (added with the build of 15 December 2026; the owner has not read it on the pages).
A card's name is the one exception: it is a link as high and as wide as its words, with the year inside it, because the poster above it or beside it is a link to the same page, at least 44 by 44 (at least 144 by 216 pixels in the grid and 48 by 72 in the rows), and is the target that opens the title, which WCAG's rule for target size allows where another control on the page does the same at full size; a name's box made as high as a target leaves a blank line under a name of one line and hardly any under one of two, so the step under a name is the spacing scale's, and an unmatched item's name is set the same way, so that the names of one row start on one line (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
A target gets its height from that least height and its padding, never from a larger text, so the type scale stays as it is.
A button that waits on another service keeps at least the width and the height it has at rest, and grows to hold its waiting words.
The script sets that width and height from code at the press, so that the page keeps no room for words a person may never see.
What gives way is the control beside the button in its own row, a select or a text box, and the script holds that row's form at no more than the width its controls take on one line at rest, so that nothing outside the row moves, a table's columns among them.
Where the button stands beside its select, as "Link" does on the users page and an admin's "Add" to another user's list does on a title's page, the select is about 30 pixels narrower while the button waits, and the button's left edge moves left by as much; nothing else on the page moves.
A button waits for a minute at most: after 60 seconds with no new page, as when the person stopped the request in the browser, the script puts its form back, the button's own words, marks and sizes, and it can be pressed again, since a person who pressed Stop should not have to load the page again (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
The request can still be running when the button goes back, and a second press then sends a second request, which each of these forms' handlers answers without harm (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
A search, an add, a title's page and its check of what can be fetched each wait for TMDB 15 seconds at most, and then answer as they do when TMDB fails, so a search and an add answer well inside that minute; setup's library step, its finished titles screen and "Finish setup" read TMDB with no such bound, and a request still runs when its button goes back only while Jellyfin is slow, as a reading of a user's watch state can be, or while a Settings save of a token for another account lists that account, which may take a minute (added after the follow-up of 7 December 2026; the owner has not seen it).
"More results" on the search page waits as a button does, since it asks TMDB as Search does: pressed, it says "Searching…", keeps its width and height so nothing on the page moves, cannot be pressed again, and is back at rest after the same minute or when the page comes back from the back-forward cache (added after the follow-up of 7 December 2026; the owner has not seen it).
Setup's library step, its finished titles screen and "Finish setup" are marked to wait as long as their work takes, since they read Jellyfin's watch state and TMDB for every title, which can rightly take minutes, and a button back at rest meanwhile would read as a failure; a stopped request on one of them still needs the page loaded again (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
Two buttons side by side on a card or in a line of a box stand 0.5 rem apart (`--space-2`), 8 pixels, so that a thumb presses one and not both.
Up to 48 rem the bar's three pages stand 0.75 rem apart, 12 pixels, which is what lets the row with "Menu" fit a window of 320 pixels, and the lines "Menu" opens stand 8 pixels apart; so do the rows of the bar, should a long name make it wrap, where before the admin's navigation wrapped into rows on a phone (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
Under a thumb a filter's sides are a step wider, 1 rem, so that the shortest, "All", is wider than it is high and stays a pill, not a circle, which is an initial's shape.
A switch's or a tick's box on the Settings page and on setup's screens stands level with the first line of its words, also when they wrap; under a thumb a single line of words sits in the middle of its 45 pixels, and with a mouse a pixel and a half above the middle of its 32.
A tick in a table, whose label fills its cell, has its box in the middle of the cell's height.

### Type

The type scale has six steps, one for each role the pages have:

- 0.75 rem (`--size-mark`): a ribbon, a badge, an initial, and the small buttons of a card, of a box on a title's page and of the titles that left a list.
- 0.875 rem (`--size-small`): secondary lines, labels, tables, filters, a card's name and its progress line, the name on a card's poster with no image, the view switch, setup's steps, the footer, and `code`, which holds a variable's name on setup's settings screen and the webhook's address on the users page.
  The bar's "Menu" takes it as the view switch does, the other control that changes what is shown rather than going to a page (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- 1 rem (`--size-body`): the body, and a box's heading.
- 1.125 rem (`--size-heading`): a section's heading.
- 1.5 rem (`--size-page`): a page's heading.
- 2 rem (`--size-title`): a title's name on its own page.

Nothing a person must read is under 12 pixels.
There are two weights, 400 and 600.
600 marks a heading, a table's head, the name that heads a user's or a title's block where a table is drawn as blocks, where the person is (the current page, the current step, the pressed view), a ribbon, an initial, a title's name on a poster with no image or where a sentence follows it, and the viewer's own progress on a title's page, which is the page's main fact about the viewer.
It also marks the name "DMM", which says what program the person is in (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).

### Typeface

The pages use the device's own face (`system-ui`, then the platforms' own).
The content security policy lets no font come from another host, a font served from here would be one more file for no gain the owner asked for, and the owner has no preference.

### Layout

- A card in the grid shows the line that says who lists the title and why, small and dimmed as in the rows, so that a family member reads "On Jo's list" and never has to guess which J a circle means; the initials repeat it at a glance and are hidden from a screen reader.
- My watchlist opens on what a person picks up next: "Continue watching", then "Up to date", the shows with an episode coming, then "Not started", which in a household is the long backlog, then "Watched".
  Inside a group the title played most recently comes first, under "Up to date" the show whose next episode airs soonest, and under "Not started" the title put on the list most recently, since a tracker leads with what to watch next and the alphabet says nothing of that.
  A card of a show under way says where the viewer stopped, "Last watched S01E06" or "Partway through S01E07", in the place where a card of a show they are up to date with says what airs next, since a person picking a show up again wants the episode they are up to.
  Every card there is the viewer's, so it names only the others who list the title and draws only their initials, and a plain title nobody else lists has no such line: the line is there to tell a family member who else wants the title (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
- Under its heading, and under a notice when there is one, My watchlist has a row of filters: "All", then "Fetching", "Waiting", "Not found yet" and "Cannot be fetched", what DMM is at work on first, then what waits for DMM, then the two a person may act on.
  Each says after its name how many titles it holds, "Fetching 2", and a show with episodes in two states counts under both.
  A state no title of the list is in has no filter, unless the page's address names it, and a list with no title in any state has no row and says its count of titles instead, so a person whose list is all in the library sees the page as before.
  A filter shows its titles as one list in the order the groups give them, with no heading and without the titles that left the list, and one that holds none says so and links to the whole list.
  When titles left the list in the last 7 days, a filtered page ends with "1 title left your list in the last 7 days. Show the whole list.", or "2 titles …", so a title removed under a filter can still be put back from the whole list; under a filter that holds none, the count joins the filter's own sentence, with the one link: "Nothing on your list is waiting to be fetched. 1 title left your list in the last 7 days. Show the whole list.".
- A change to a list made from a card brings the person back to that card, since on a phone a library of a few hundred titles is a long way to scroll back.
  The notice is drawn in the card under its buttons, where the press was made, in a notice's colours and the card's small text, and it carries the card's id, so the browser lands on the notice.
  Its scroll margin is the window's height (`100svh`, the window with the browser's bars shown, after `100vh` for a browser that does not know it) less 14 rem, so the notice stands near the bottom of the window with as much of its card above it as fits: the whole card in a desktop's window of 800 pixels, nearly all of it on a phone, and on a window 560 pixels high the name, the lines and the buttons.
  14 rem is the room the tallest notice a card can carry needs in the narrowest card, a card 9 rem wide: it was measured on the household's longest name, at 220 pixels, with 4 pixels to spare.
  A notice after a longer name runs its last lines below the window, while its start, which names the title, stays in view.
  On a window no higher than 30 rem, such as a phone held sideways at 740 by 340, 14 rem would leave the card's name above the window, so there the room is 6 rem, and the name, the buttons and the notice are in view.
  This is the one scroll margin of the pages off the spacing scale, in either room, since it places the notice by the window and not by the text.
  When the change took the card off the page, as a removal does on My watchlist, the notice stands under the heading, where every other page draws its notice, and the page opens at its top, since there is no card to come back to.
  A title's page has no cards, so its notice stays under the name (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
- In the rows, a card's small poster starts at the top of the card's text, level with the name, so that beside a card of six lines it does not float in the middle of the row (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- On a screen under 36 rem, a title's page puts its name across the width, then a poster 7 rem wide beside the lines about the title and the add button, then the overview, so that the name, those lines and the button are on the first screen of a phone, a very long name included.
  The poster keeps its ribbon, which wraps inside it.
- On a wider screen the poster stands at the left, and the name, the lines about the title, the add button and the overview follow one another at its right.
  The add button comes under the status line and before the overview, as on a phone, so that the order of the page is the order on the screen at every width and a keyboard meets the add button before the trailer's link.
- Under 48 rem, the users table and setup's tables of users and of titles are a box for each user or title, each cell on a line of its own under its column's name, and each tick with its own words, so that no form or tick hides past the edge of the screen.
  The widest of them is the users table with its Jellyfin column.
  In the browser suite, with the household's three users and the Jellyfin stub's accounts, the longest name thirty characters, it needed a window of 755 pixels as a table in Chromium and 746 in Firefox, so 48 rem leaves it room.
  The select that links a user to a Jellyfin account is at most 12 rem wide, and the name of the account a user is linked to, drawn as words above it, breaks anywhere, so a longer name cannot widen the table further.
  The size of a control keeps its own rule, so on a desktop window between 40 and 48 rem wide the boxes hold a mouse's controls, and under 40 rem a thumb's.
- In the browser suite, with the scenarios' users and names, no table scrolls inside its box at any width from 320 to 1024 pixels: a table that would is drawn as blocks up to the width at which it fits, and the Finished titles and Trakt tables fit at 320.
  Setup's table of titles grows by about 50 pixels with each user, so with more than about ten users it scrolls inside its box above 48 rem.
  A table's box (`.scroll`) stays as a net for such a table, with nothing drawn on it.
- The bar is one row at every width the browser suite measures, from 320 to 1024 pixels and 700 among them, for an admin and for a member, where on a phone the admin's took three rows, 165 of the iPhone's 664 pixels, and a member's two.
  Up to 48 rem, the tables' breakpoint, it holds My watchlist, Library, Search, and "Menu", which opens what else the bar holds under the row: an admin's Users, Finished titles and Settings, each on a line of its own, then the person's name and "Sign out" together on one more line.
  A name of one long word, up to the 40 characters a name may have, breaks inside that line rather than push the page sideways on a window of 320 pixels.
  48 rem and not 40, the targets' breakpoint, since an admin's full row needs about 725 pixels, with DMM's name set apart, and wrapped into two rows on a desktop window between 40 rem and that.
  With "Menu" closed the bar is 61 pixels high on both phones.
  "Menu" is an empty `details` whose `summary` opens the group that follows it in the markup, so one markup serves every width, no link is drawn twice, no script is needed, and the current page is marked inside the group as in the row.
  Above 48 rem the bar looks as it did, one row of the pages, then the person's name and "Sign out" at its end, with DMM's name now at its start (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
- Every page names DMM once, in plain text in the strong weight, never as a link and with no logo or mark: at the start of the bar above 48 rem, 2 rem from the first link where the links stand 1 rem apart, so that it does not read as one more link; in the footer before "About" up to 48 rem, where the bar's one row has no room for it; and above the heading of a page drawn without the bar, the sign-in page, setup's screens and an error page drawn for nobody, where the bar would stand (added with the fixes of 6 December 2026; the owner asked for the fix and agreed with it in the follow-up of 7 December 2026).
- On every step of setup "Back" comes after the step's own button, on a line of its own, so that a keyboard meets the step's button first (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- On the search page a hint stands under the box and its button, on a line of its own in a hint's small dim text, with a title a household knows as its example, "Dune 2021", since a person who does not find a title should learn there that a year narrows the search.
  The results come in TMDB's own order, films and shows taken in turn, and nothing TMDB returns is cut, since TMDB puts its closest matches first, where a sort by popularity cut the obscure film a person had typed the name of.
  When the query ends in a year, the titles of that year come first and those the words as typed find follow, since a person who adds a year means that year, and a title whose name ends in a year is still found.
  The box takes an IMDB id, or an IMDB address, and shows that one title, while no page mentions IMDB: a person who has the title open in IMDB's app can paste it, and the pages keep the Wording rule, so only the README says the box takes one, as the owner asked.
  Under the results, while TMDB has more, one line in the small dim text of a secondary line says how many titles are shown of how many match, and "More results" stands under it as a link that stands alone, at a target's least height, which leads to one page more and lands on the last title before the first new one, so that a person at the end of a long list goes on from there.
  With no year in the query, or a year search that has no more, that title is the last of the list; when a year search has more, it is the last title of that year, in the middle of the list, its new titles follow it, and below them stand again the titles the words as typed found, which the person has already seen, with any new ones of those at the end.
  The two stand 1.5 rem below the list, a step further than its cards stand from each other, so that they read as being about the whole list and not as part of its last row (added with the search changes of 7 December 2026, after the owner's report that two films could not be found; the owner agreed with it in the follow-up of 7 December 2026).
- When nothing matches, the search page says what can help, since an empty list should give the step that fills it: "Check the spelling, or try the title in its original language.", or, for a query that ends in a year, which the year search has already narrowed, "Try it without the year, or in its original language."; an IMDB id TMDB knows no title for gets "Try the title's name.", and the id of an episode or of a season finds its show, since a person who pastes an episode's address means the show.
  When TMDB gave no answer for a later page, the list is the pages every search answered whole, and above the count "Search got no answer from TMDB for more results. Try again in a minute." stands in the problem colour and the body's size, half a step above the count, since it is a failure to read another service and belongs to the list; "More results" stays under it and asks again (added after the follow-up of 7 December 2026; the owner has not seen it).
  The search box takes the focus when the page opens, so a person can type at once, but not on a page that "More results" or a list change made from a card leads to, since in WebKit the box's focus can win over the scroll to the card and leave the person at the top of the page (added with the fix of 15 December 2026; the owner has not read it on the pages).
- The Search page and a change's search for the right title search as the person types, since a person finds a title in fewer steps and sees sooner when a spelling matches nothing: once the box has not changed for 0.4 seconds and holds at least two characters, leaving out spaces at either end, the results for those words take the place of the page's own, with no press of Search, and words equal to those whose results are shown ask nothing (added with the search as you type of 15 December 2026; the owner has not read it on the pages).
  The heading, the form, what was typed and where the cursor is stay as they are, and the notice of an earlier list change goes with the old results (added with the search as you type of 15 December 2026; the owner has not read it on the pages).
  The address becomes the search's own without a new entry in the browser's history, so Back does not walk through half-typed words and a reload shows the same results; an empty box empties the results and takes the query out of the address (added with the search as you type of 15 December 2026; the owner has not read it on the pages).
  While a search is on its way, Search waits as it does when pressed, saying "Searching…" for a minute at most, and it can still be pressed: a press, or Enter, sends the form as before and stops the search on its way, as any other form sent or link followed does (added with the search as you type of 15 December 2026; the owner has not read it on the pages).
  On these two forms Search is at rest as wide as "Searching…" needs, since it waits at every pause, so that nothing moves while it waits, typed or pressed, the box beside it included; without the script it is as wide as its own words (added with the search as you type of 15 December 2026; the owner has not read it on the pages).
  An answer for words no longer in the box is never drawn, so the list always matches the box, and a search that fails leaves the results as they were (added with the search as you type of 15 December 2026; the owner has not read it on the pages).
  Once the results are drawn, a screen reader hears one sentence, from a line kept out of sight: "1 result." or "12 results.", counting the cards, or on a change's search the titles it lists, or else the sentence the results say in place of a list, such as "Nothing matches that. Check the spelling, or try the title in its original language."; nothing is said while the person types (added with the search as you type of 15 December 2026; the owner has not read it on the pages).
  Without the script the pages are as before, and a search is made by pressing Search (added with the search as you type of 15 December 2026; the owner has not read it on the pages).
- A copy's page, which only an admin is given, has the copy's name at the debrid service as its heading, then how it came to the library, how many files it has and their size, then a box of the titles it holds and a box of its files.
  Each file is a block of lines: its name and size, what DMM shows it as, who corrected it and what it was before when someone did, and its links, "Change", "Not a film or an episode" and "Remove this correction", in a row of their own at a target's least height.
  A release's name has no spaces to break at, so the heading and each file's name break anywhere.
  While DMM is still checking the copy, or has not read its files, the page says so in place of the links (added with the build of 13 December 2026; the owner has not read it on the pages).
- A copy's page offers "Mark as bad" in a row of its own under the line that says how the copy came to the library, and each file DMM shows as an episode offers "Mark this episode as bad" among its links; a film's file has no mark of its own, since the copy's mark covers it (added with the build of 15 December 2026; the owner has not read it on the pages).
  Each leads to a form headed with the same words, which names what is marked and says, a sentence a line, what the mark does and what DMM does next, then asks "Why is it bad?" with five radio buttons, "Wrong language", "Poor picture", "Poor sound", "Wrong version or cut" and "Something else", above one filled button, "Mark as bad", which says "Marking…" while it waits, and "Back to the copy" beside it (added with the build of 15 December 2026; the owner has not read it on the pages).
  What the mark does reads "DMM never fetches this release again.", "DMM never fetches this set again, for any of its titles." for a release that holds several titles, or "DMM never fetches this release again for S02E03." for an episode (added with the build of 15 December 2026; the owner has not read it on the pages).
  What DMM does next reads "DMM fetches a replacement and keeps this copy until one passes its checks.", "Nothing is fetched, since nobody lists it." for a title that is leaving or only came along with another, or "Nothing is fetched until setup is finished." (added with the build of 15 December 2026; the owner has not read it on the pages).
  For an episode the replacement is promised only where DMM would fetch one: a special reads "Nothing is fetched, since DMM does not fetch specials.", and an episode everyone who lists the show has watched reads "Nothing is fetched, since everyone who lists the show has watched it." (added with the build of 15 December 2026; the owner has not read it on the pages).
  A mark sent with no reason is drawn again with "Choose why it is bad." in the problem colour above the reasons (added with the build of 15 December 2026; the owner has not read it on the pages).
  Once the mark is written, the copy's page says in the good colour "Marked as bad." or "S02E03 marked as bad.", then what DMM does next; for an episode a link under it, "Pick another release for S02E03", leads to the show's page with that episode filled in for its releases, and is left out when nobody lists the show (added with the build of 15 December 2026; the owner has not read it on the pages).
  The mark then stays on the page as a line, "Marked as bad by Alex on 3 Dec: Poor sound." under the copy's facts, or "S02E03 marked as bad by Alex on 3 Dec: Wrong language." in the file's block, and nothing marked is offered a mark again (added with the build of 15 December 2026; the owner has not read it on the pages).
  A release turned away with "Never fetch this" was not marked as bad, so its copy's page words it as the title page does, "Never fetched since 3 Dec, by Alex." (added with the build of 15 December 2026; the owner has not read it on the pages).
  Once a search for a replacement has found nothing since the mark, the line ends "Nothing else was found." (added with the build of 15 December 2026; the owner has not read it on the pages).
- On a copy's page, each file shown as a film or an episode says in a line of its own, under "Shown as", what DMM read of its languages: "Sound: English, Russian. Subtitles: English.", each language once, in the order of the tracks (added with the build of 21 December 2026; the owner has not read it on the pages).
  A track that states no language, or one DMM only assumes is English, is "not stated", and a language the pages have no English name for is its code in capitals, "Sound: HAW." (added with the build of 21 December 2026; the owner has not read it on the pages).
  A file without a sound or a subtitle track says "No sound." or "No subtitles.", and one whose tracks could not be read says "DMM could not read its languages." (added with the build of 21 December 2026; the owner has not read it on the pages).
  A file that fails the check says so in one more line, "Its sound is not in the language set. DMM replaces it when it finds a better release." or "It has no subtitles in the language set. DMM replaces it when it finds one with the same picture or better.", and only the first sentence of either when DMM will not look for a replacement: while the upgrade engine is off, for a title that is leaving or that only came along with another, and while the lists cannot be read (added with the build of 21 December 2026; the owner has not read it on the pages).
  A set DMM could not split keeps the second sentence, and so does a file before setup is finished or in the day after a language change, since there the replacement only waits (added with the build of 21 December 2026; the owner has not read it on the pages).
  A file DMM has not read yet says "DMM has not checked its languages yet.", and a file DMM never reads, such as an AVI, says nothing of its languages (added with the build of 21 December 2026; the owner has not read it on the pages).
  While what DMM read of the files cannot be read, the box of files says once, in the problem colour, if it holds a film or episode file DMM reads, "The languages of this copy's files could not be read." (added with the build of 21 December 2026; the owner has not read it on the pages).
- A change of a copy is three screens at one address: the search for the right title, the Search page's form with its one filled button, whose results are links in TMDB's order, "Harbour Master (2018) · Film", and the title the file is already shown as in plain words; the season and episode of a show chosen for one file, filled in from the file's name; and the screen that says, a sentence a line, what the change does to the files, the lists, the fetches and the plays, with one filled button, "Change it", and "Back to the copy" beside it.
  Removing a correction has the same confirming screen, with "Remove the correction".
  A refusal stands in the problem colour where the button would be, and the screen then has no button.
  A change sent and refused is drawn again as it is now, with the refusal above its sentences and its button (added with the build of 13 December 2026; the owner has not read it on the pages).
- A member's title page offers the change of a title on their own list once they have started it: under "What the library holds", in a row of its own at a target's least height, "This is not Skyfall?", and on a show's page also "One episode is something else?", which leads to the episodes they started, by season, each a link.
  An admin's title page draws neither, since an admin changes a copy from the copy's page.
  The steps are a copy's change at the title's own address, headed with the title's name, or the episode's code and the show's name, with "Back to the title" in place of "Back to the copy"; none of them names a file, a release or a copy, and the confirming sentences call the member's list "your list" and their play "Your play".
  When DMM cannot tell which file the member watched, the refusal says that an admin can correct it (added with the build of 13 December 2026; the owner has not read it on the pages).
- An admin's title page ends with a box, "Releases", that lists nothing until "Show the releases" is pressed, since each list is a search of the release search and of TMDB; on a show's page a season and an episode come before the button, filled in with the first episode of the latest season the library holds (added with the build of 15 December 2026; the owner has not read it on the pages).
  The list counts what the search found, "6 releases found, best first.", and draws each release as a block: its name, which breaks anywhere; what it holds, its resolution, source, codec, size and sound language; whether it is ready now, with its score; its marks; "How it scored"; and its buttons (added with the build of 15 December 2026; the owner has not read it on the pages).
  The marks are small words in the dim colour inside a faint edge, "In the library", "DMM's choice", "Picked", "Never fetched since 3 Dec: Poor sound", "Failed a check on 2 Dec: its sound is not in the language set" and "Corrected to another title", since they state facts about the release and are not controls (added with the build of 15 December 2026; the owner has not read it on the pages).
  A release a filter dropped comes last, its whole block in the dim colour, with the filter's words in place of its score and no button, so the list shows everything the search found and the reason DMM would never fetch it; its marks stay, so the library's copy above the highest resolution still reads "In the library" (added with the build of 15 December 2026; the owner has not read it on the pages).
  "How it scored", drawn with a plain button's edge as the bar's "Menu" is, opens under the release a row for each part of its score, with its points to the right, and the score last; the row for how many share it reads "Shared by 30", so that "Source: BluRay" is the only "source" in it (added with the build of 15 December 2026; the owner has not read it on the pages).
  A title TMDB gives no IMDB id cannot be searched, and the box says "This title cannot be searched: its details are incomplete.", as the pages word that title elsewhere (added with the build of 15 December 2026; the owner has not read it on the pages).
  "Pick this release" and "Never fetch this" are plain buttons, so the page keeps one filled button at most; a release turned away offers "Allow again" in their place, and one that holds several seasons says "This release holds several seasons, so it cannot be picked." (added with the build of 15 December 2026; the owner has not read it on the pages).
  After a pick, the page says "DMM fetches the release you picked. This page says how far it has got.", the line of the copy under "What the library holds" says "Picked: being fetched (42%)" or how far it has got, and the title's ribbon reads "Fetching" until the pick is done (added with the build of 15 December 2026; the owner has not read it on the pages).
  A pick of the copy the library already holds has nothing to fetch, so its line says "Picked: being checked" from the start, and a pick that passed keeps those words until it is swapped in (added with the build of 15 December 2026; the owner has not read it on the pages).
  A copy marked as bad ends its line under "What the library holds" with "marked as bad", as a pick ends it with "Picked" (added with the build of 15 December 2026; the owner has not read it on the pages).
  "Show the releases" and the copy page's "Pick another release for S02E03" lead to the box itself, so the page opens on the list (added with the build of 15 December 2026; the owner has not read it on the pages).
  A pick that failed says so on that line for seven days, "The pick failed: DMM could not check it. The library keeps the copy it had." (added with the build of 15 December 2026; the owner has not read it on the pages).
  Below the box, "Releases DMM never fetches for this title" lists each release turned away, with its reason, who turned it away and when, and "Allow again" (added with the build of 15 December 2026; the owner has not read it on the pages).
- On a desktop, an admin's "Add to the list of" is one row: its label, a select as wide as the longest name, and its button.
- On setup's screens a group's fields are as wide as a section of the Settings page, 44 rem, so a hint's lines are about as long as there: the section's own padding leaves its fields 670 pixels against setup's 704.
