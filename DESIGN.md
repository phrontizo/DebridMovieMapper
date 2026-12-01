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
- The Settings page says "account" as well as "token", and the users page speaks of Jellyfin accounts. The library, the watchlist, a title's page, the Finished titles page and setup's library step do not say "account".
- The About page may also name Torrentio, where it credits what DMM works with.
