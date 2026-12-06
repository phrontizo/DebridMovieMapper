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
They are Claude's reading of them, and the owner has not seen them in this form.

- "The library" is the films and shows that are held. It does nothing itself: it does not look, fetch or identify.
- "The debrid service" is where the library's files are kept, which is TorBox or Real-Debrid. The Settings page, setup's connections screen and the About page may name the two. The Settings page also says "token", since that is what the admin types.
- "DMM" is the program, and it is the one that looks, fetches, identifies, tries again and removes. The pages never call it "the service" or "we". The About page and the README give its full name once, as "DebridMovieMapper (DMM)".
- The pages say "film" and never "movie", except inside a name: the folder `Movies/`, another product's name, or DebridMovieMapper.
- The pages never say "torrent" or "cached", and say "debrid" only in "the debrid service".
- The pages never say "the provider" or "the UI". A place where something was done on a page reads "here".
- A title whose name is not known reads "Title not known yet", never a TMDB number. The pages do not mention IMDB.
- DMM fetches a copy, and the pages say "fetch" for that act and never "download" in any form: "What can be fetched", "being fetched (42%)" (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- A page names a day DMM will act only when DMM will act then. A film that was not found names the day DMM looks again ("DMM looks again on 7 Dec."); a show says "DMM keeps looking.", since DMM goes on to a show's other episodes sooner than any one miss says (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- A notice calls such a title "The title", as in "The title is off your list.". A card and a heading name a thing, and "Title not known yet" does that; a sentence about the title needs a subject that reads as one.
- On My watchlist, where every title is the viewer's, a card never says "your list": it names the others, "Also on Jo's list" or "Also on James's and Jo's lists", after the title's state when it has one, "Kept forever, also on Jo's list", and as a sentence of its own after a state that ends in a full stop, "Not found yet. DMM looks again on 7 Dec. Also on Jo's list.", or that holds a colon, after which "also" would read as said of what follows it: "Cannot be fetched: its details are incomplete. Also on Jo's list.".
  Every other page names the viewer's list in words that parse with any number of others: "On your list and Jo's", "On your list and on James's and Jo's".
  A title another lister keeps and the viewer does not says whose keep it is, so that the line does not read as the viewer's own mark: "Also on Jo's list, where it is kept forever", "Also on James's and Jo's lists, kept forever by Jo", and elsewhere "On your list and Jo's, kept forever by Jo" (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- The Settings page says "account" as well as "token", and the users page speaks of Jellyfin accounts. The library, the watchlist, a title's page, the Finished titles page and setup's library step do not say "account".
- The About page may also name Torrentio, where it credits what DMM works with.

## Decisions

Claude made these choices on 1 December 2026, on the owner's instruction to fix what the audit of 30 November 2026 found.
The owner has not approved them one by one.
Each line gives what a choice marks and why, so that a later change can be held to it.
Every colour is a token at the top of `src/ui/static/app.css`, defined once for the light theme and once for the dark one, and no rule below the tokens names a colour of its own.
The radii, the spacing steps and the text sizes are tokens there too, defined once for both themes.
Below the tokens, every radius is a radius token, 0, or `50%` for an initial's circle; every margin, padding, gap and inset is a spacing step, 0 or `auto`; and every text size is a step of the type scale, but for a form control, which takes the size of the text around it.
The least height of what can be pressed is a target token.
A width, a height and a line height are written where they are used.

### Colour

The posters carry the colour, and the page around them stays quiet.
The neutrals are warm: paper and ink in the light theme, and a dim room in the dark one, a warm near-black that is not a blue-black.
No value is GitHub's, Trakt's or any other product's palette.

- `--bg` is the page, and the words on any filled colour, so a ribbon or a filled button needs no colour of its own for its text.
- `--bg-bar` is the navigation bar, a notice, the pressed view, a button held down and an initial's circle: one step off the page, so a band reads as a band.
  A button held down takes it with its words in `--text`, filled or plain, so a press shows on every button that can be pressed, nothing moves, and the words keep their contrast.
- `--text` is everything a person reads, at well over 4.5 to 1 in both themes, a ticked box, and the edge of a filter under the pointer.
- `--text-dim` is what is secondary (a year, a card's reason, a hint, a table's head) and the ribbon of a plain fact, so a neutral ribbon reads as no state.
- `--border` is a table's rules and the edge of a box, a notice or a badge; it is faint, since a box groups things and cannot be pressed.
- `--border-control` is the edge of a text box, a select, a plain button, the view switch and a filter, at 3 to 1 or more against the page and the bar, so that a person with low vision can find each control.
- `--poster-bg` is a poster that has no image, with the title's name on it in `--text`.
- `--accent`, a deep petrol between blue and green and nearer blue, marks a link, the current page and the current filter, the focus ring, the outline of the viewer's own titles, a screen's one main action, and "Fetching", and since it reads as a link in both themes and sits far from red, amber and green, it is never taken for a state.
- `--problem`, a red, marks what a person may have to act on: "Not found yet", a refusal, a refused field and the words of a refused tick, a failure to read another service (such as "Search got no answer from TMDB." or "Your progress could not be read just now."), and a button that confirms a deletion.
  It also marks "Cannot be fetched", since that and "Not found yet" both say that a listed title has no copy and DMM is not getting one, and the person may want to remove it (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- `--caution`, an amber, marks "Leaving", setup's "No list: leaves" and a note of caution beside a setting, on setup's connections screen or on the page that confirms a move: something goes unless someone acts.
- `--good`, a green, marks "Kept forever" and a notice that says what the person did was done.

Each state has one colour everywhere, so that a family member can learn what a colour means, and on every poster the same ribbon: a title's page carries on its poster the ribbon its card carries, and the status sentence under the name stays in ink, since text in the accent would pass for a link.
One case differs for a while: after a check on a title's page finds that a listed title has no IMDB id, the page drawn again says "Cannot be fetched" while the title's card says "Waiting" until a run marks the title (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
"Fetching" is DMM at work, so it takes the accent; a plain fact ("Collection", "Unmatched", "Not in the library") is neutral.
"Fetching" is kept for a title whose copy is coming in, and a listed title the library holds no copy of yet is "Waiting", a plain fact and neutral, since nothing is at work on it until DMM's next run (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
The outline of the viewer's own titles stands two pixels off the poster, so that it is read against the page and not against the poster, and My watchlist draws none, since every card there is the viewer's.
It is one pixel wide, half the focus ring's two, so that a person tabbing through a page does not take a poster for the thing that has the focus.
A card's name stands 0.75 rem below its poster, so that a focused name's ring keeps at least a step of the spacing scale from that outline and the two do not read as one thick line.
A refused tick has no edge a colour could mark, so its words take the problem colour, with the keyboard's focus or without it.
A ticked box is in `--text` and not in the accent: a table can hold dozens of ticks, and the accent would then be on the screen dozens of times.
Each state colour reaches 4.5 to 1 as text on the page, so the same pair holds on a ribbon or a filled button, where the words are in `--bg`.
A screen has at most one filled button, where the eye lands first: Sign in, Search on the search page, the add button on the page of a title the viewer does not list, the button that takes a setup step forward, and the confirming button of a confirmation page, in the problem colour when it deletes.
Every other button is plain, a card's buttons and each Save on the Settings page among them.
Every pair of text and background reaches 4.5 to 1 in both themes, and every control's edge and the focus ring reach 3 to 1.
A new colour belongs only when it marks something no token marks; it then joins the tokens for both themes and is checked against those ratios.
A new radius, space, text size or target belongs only when no step of its scale fits a new role; it then joins its scale as a token, with its reason in this section.

### Shape

- 4 pixels (`--radius-mark`) round a mark: a ribbon, or the "Set" badge beside a secret.
- 6 pixels (`--radius-control`) round a control: a text box, a select, a button, the view switch.
- 8 pixels (`--radius-box`) round a box, a poster, a notice and the sign-in card.

The radius grows with the size of the thing, so its shape says what kind of thing it is.
A full pill (`--radius-pill`) is only for a filter, which can be pressed, and a circle is only for a person's initial, so each of the two shapes means one thing.
Setup's step markers are plain numbered text in a row, the current step in the strong weight and a finished one with its tick, since they cannot be pressed and must not look as if they could.
Nothing has a shadow, a gradient or a glow, so nothing on the pages seems to float.
A test finds no gradient and no shadow in the stylesheet, not even a gradient of one colour, since axe cannot work out the contrast of text that lies over one.

### Spacing

The spacing scale is 0.25, 0.5, 0.75, 1, 1.5, 2 and 3 rem (`--space-1` to `--space-7`), and every margin, padding, gap and inset is one of its steps, 0 or `auto`.
Seven steps are enough to set a line apart from a line, a group from a group and a section from a section, and rem follows the text size a person has set.
One-pixel and two-pixel lines are not on the scale.
Nor is the scroll margin of a notice in a card, the window's height less 14 rem, since it places the notice by the window and not by the text (under Layout; added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).

### Targets

Everything that can be pressed has a least height, in one of two tokens:

- 2 rem (`--target-mouse`), 32 pixels, with a mouse on a wide screen: a mouse points to the pixel, and a card or a row of the users page stays compact.
- 2.75 rem (`--target-thumb`), 44 pixels, on a screen under 40 rem wide or under a finger (`pointer: coarse`): 44 pixels is the smallest a thumb presses without missing, and the audit asked for it.

The two hold for a button, a text box, a select, a navigation link, a filter, the view switch, the label of a tick, and a link that stands alone outside a sentence, such as the users table's Remove or the footer's About.
A card's name is the one exception: it is a link as high and as wide as its words, with the year inside it, because the poster above it or beside it is a link to the same page, at least 44 by 44 (at least 144 by 216 pixels in the grid and 48 by 72 in the rows), and is the target that opens the title, which WCAG's rule for target size allows where another control on the page does the same at full size; a name's box made as high as a target leaves a blank line under a name of one line and hardly any under one of two, so the step under a name is the spacing scale's, and an unmatched item's name is set the same way, so that the names of one row start on one line (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
A target gets its height from that least height and its padding, never from a larger text, so the type scale stays as it is.
A button that waits on another service keeps at least the width and the height it has at rest, and grows to hold its waiting words.
The script sets that width and height from code at the press, so that the page keeps no room for words a person may never see.
What gives way is the control beside the button in its own row, a select or a text box, and the script holds that row's form at no more than the width its controls take on one line at rest, so that nothing outside the row moves, a table's columns among them.
Where the button stands beside its select, as "Link" does on the users page and an admin's "Add" to another user's list does on a title's page, the select is about 30 pixels narrower while the button waits, and the button's left edge moves left by as much; nothing else on the page moves.
Two buttons side by side on a card or in a line of a box stand 0.5 rem apart (`--space-2`), 8 pixels, and so do the rows the admin's navigation wraps into, so that a thumb presses one and not both.
Under a thumb a filter's sides are a step wider, 1 rem, so that the shortest, "All", is wider than it is high and stays a pill, not a circle, which is an initial's shape.
A switch's or a tick's box on the Settings page and on setup's screens stands level with the first line of its words, also when they wrap; under a thumb a single line of words sits in the middle of its 45 pixels, and with a mouse a pixel and a half above the middle of its 32.
A tick in a table, whose label fills its cell, has its box in the middle of the cell's height.

### Type

The type scale has six steps, one for each role the pages have:

- 0.75 rem (`--size-mark`): a ribbon, a badge, an initial, and the small buttons of a card, of a box on a title's page and of the titles that left a list.
- 0.875 rem (`--size-small`): secondary lines, labels, tables, filters, a card's name and its progress line, the name on a card's poster with no image, the view switch, setup's steps, the footer, and `code`, which holds a variable's name on setup's settings screen and the webhook's address on the users page.
- 1 rem (`--size-body`): the body, and a box's heading.
- 1.125 rem (`--size-heading`): a section's heading.
- 1.5 rem (`--size-page`): a page's heading.
- 2 rem (`--size-title`): a title's name on its own page.

Nothing a person must read is under 12 pixels.
There are two weights, 400 and 600.
600 marks a heading, a table's head, the name that heads a user's or a title's block where a table is drawn as blocks, where the person is (the current page, the current step, the pressed view), a ribbon, an initial, a title's name on a poster with no image or where a sentence follows it, and the viewer's own progress on a title's page, which is the page's main fact about the viewer.

### Typeface

The pages use the device's own face (`system-ui`, then the platforms' own).
The content security policy lets no font come from another host, a font served from here would be one more file for no gain the owner asked for, and the owner has no preference.

### Layout

- A card in the grid shows the line that says who lists the title and why, small and dimmed as in the rows, so that a family member reads "On Jo's list" and never has to guess which J a circle means; the initials repeat it at a glance and are hidden from a screen reader.
- My watchlist opens on what a person picks up next: "Continue watching", then "Up to date", the shows with an episode coming, then "Not started", which in a household is the long backlog, then "Watched".
  Inside a group the title played most recently comes first, under "Up to date" the show whose next episode airs soonest, and under "Not started" the title put on the list most recently, since a tracker leads with what to watch next and the alphabet says nothing of that.
  A card of a show under way says where the viewer stopped, "Last watched S01E06" or "Partway through S01E07", in the place where a card of a show they are up to date with says what airs next, since a person picking a show up again wants the episode they are up to.
  Every card there is the viewer's, so it names only the others who list the title and draws only their initials, and a plain title nobody else lists has no such line: the line is there to tell a family member who else wants the title (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
- A change to a list made from a card brings the person back to that card, since on a phone a library of a few hundred titles is a long way to scroll back.
  The notice is drawn in the card under its buttons, where the press was made, in a notice's colours and the card's small text, and it carries the card's id, so the browser lands on the notice.
  Its scroll margin is the window's height (`100svh`, the window with the browser's bars shown, after `100vh` for a browser that does not know it) less 14 rem, the room the tallest notice a card can carry needs in the narrowest card, so the notice stands near the bottom of the window with as much of its card above it as fits: the whole card in a desktop's window of 800 pixels, nearly all of it on a phone, and on a window 560 pixels high the name, the lines and the buttons.
  This is the one scroll margin of the pages off the spacing scale, since it places the notice by the window and not by the text.
  When the change took the card off the page, as a removal does on My watchlist, the notice stands under the heading, where every other page draws its notice, and the page opens at its top, since there is no card to come back to.
  A title's page has no cards, so its notice stays under the name (added with the fixes of 6 December 2026; the owner asked for the fix and has not seen it in this form).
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
- On a desktop, an admin's "Add to the list of" is one row: its label, a select as wide as the longest name, and its button.
- On setup's screens a group's fields are as wide as a section of the Settings page, 44 rem, so a hint's lines are about as long as there: the section's own padding leaves its fields 670 pixels against setup's 704.
