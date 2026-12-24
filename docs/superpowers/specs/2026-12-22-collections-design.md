# Collections: design

Status: approved by the owner on 22 December 2026.

The owner asked on 22 December 2026: "In the tmdb results, can there be the option of viewing movie collections? E.g. 1220566 is part of the Cairo Trilogy."
TMDB groups films into collections, and film 1220566, Eagles of the Republic (2025), is in "The Cairo Trilogy" with The Nile Hilton Incident (2017) and Cairo Conspiracy (2022).
DMM reads nothing of this today.

A choice marked "my call" is Claude's; the owner has not decided it.

## Why

A person who finds one film of a collection can add the rest without knowing their names or searching for each.

## Goals

- A film's page leads to the collection it is in.
- A search for a collection's name finds the collection.
- One press puts the rest of a collection on the person's list.

## Non-goals

- Shows: TMDB has no collections of shows.
- Following a collection, so that a film TMDB adds to it later goes on a list by itself.
- Collections on the library page, or on the screens that change which film a file is.

## Decided by the owner

- The pages say "collection".
- One button adds the films.
- DMM asks TMDB when a collection's page opens and keeps no copy of the collection.

## Approaches

1. Ask TMDB when the page opens. It needs no new table and always shows the films TMDB lists now. When TMDB does not answer, the page has no films to show. The owner chose this one.
2. Keep each collection in the database. The page would open while TMDB is down, at the cost of a new table and a refresh rule, and it could miss a film TMDB added since.

## What the pages do

### A film's page

1. A film in a collection has the line "Part of The Cairo Trilogy", which links to the collection's page.
2. The collection's number and name come with the details DMM already asks TMDB for, and are kept in the film's title record. A record stored before this build is fetched again the first time its page opens, as `TITLE_DETAILS_VERSION` already does for other new details.

### The collection's page

```
The Cairo Trilogy
3 films, 2017 to 2025

[ Add the 2 films not on your list ]

[poster] The Nile Hilton Incident (2017)   Not in the library    Add to my list
[poster] Cairo Conspiracy (2022)           Not in the library    Add to my list
[poster] Eagles of the Republic (2025)     On your list
```

3. The address is `/ui/collection/{id}`, open to every signed-in user.
4. It shows TMDB's name and summary, then the films in order of release, those with no date last. They are the cards the Search page draws, each with its own button.
5. The button counts the films it will add. With one left it says "Add the film not on your list", and with none left it is not drawn.
6. It leaves out a film the person has watched and no longer lists (my call). Adding a watched film starts a rewatch, and DMM would fetch it again. Such a film keeps the button on its own card. When any are left out, the button says "Add the 2 films you have not watched or listed".
7. A press adds exactly the films the button counted, even if TMDB's answer changed since the page was drawn. All go on the list in one write, or none do. Films added meanwhile are left as they are.
8. The page then says "Added 2 films to your list." and DMM looks for them at once, as after any add.
9. There is no confirming screen (my call), since the owner asked for one press and the button gives the number. The James Bond Collection has 27 films, and a press on it can add them all. Taking them off again is one press for each film.
10. When TMDB does not answer in the time the Search page allows, the page says so and offers to try again. A number TMDB does not know gets the usual "not found" page.

### Search

11. Collections that match stand above the films and shows, each with its poster, its name and a line such as "Collection · 3 films, 2017 to 2025". The years matter: a search for "Cairo Trilogy" also finds three Egyptian films of 1964 to 1973.
12. At most three are shown (my call): TMDB has 112 for "love".
13. A collection is shown only when its name holds every word typed, ignoring case, accents and punctuation (my call). TMDB also answers "dune" with The Princess Diaries Collection.
14. A year at the end of the search is left out when looking for collections.
15. TMDB's search does not say how many films a collection has, so each one shown costs one more request. The collections share the search's time limit. Once the films and shows are there, the page waits at most 2 seconds more for the collections (my call, 24 December 2026). One whose count does not come in time is shown without it, and when the search for collections fails, the films and shows are drawn as today.
16. A collection of one film is not shown in a search (my call).
17. A search by IMDB number shows no collections.

## Wording

`DESIGN.md` keeps "a set" for a torrent that holds several titles.
"Collection" now means TMDB's grouping of films and nothing else.
The wording test, which rejects "collection" on every page, is changed to allow it only where these rules use it, so a torrent can still not be called one.

## Left to the builder

- Where the line stands on a film's page, and how a collection's card differs from a film's, within `DESIGN.md`.
- The names of the routes' handlers and fields.
- Tests: unit tests against the fake TMDB, and browser tests of the new page, a film's page and Search, with the script and without it.
