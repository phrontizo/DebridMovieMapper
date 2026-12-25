# Every control pressed

This page is generated: do not edit it by hand.
`ui-tests/lib/record.js` makes it from the walk of the browser suite (`ui-tests/specs/clickthrough.spec.js`), which opens every page the survey visits and presses every control on it once, each from a scenario nothing else has touched.
It walked in light in chromium, firefox, iphone, android, and their records agree on every row, so one table stands for all of them; a run whose projects differ fails and says where.
A page's frame, its navigation with "Sign out" and its footer, is pressed on the first page of each scenario and person, and every other page of theirs is held to draw the same frame.
No control is pressed while it cannot be seen: on a window up to 48 rem wide the walk opens the bar's "Menu" before it presses a control "Menu" holds, and a desktop presses "Menu" itself on a window of a phone's width, since above 48 rem it is not drawn.
A date a page shows is written `{date}`, since it is reckoned from the day of the run, so the page is the same from run to run.
The browser suite fails when a whole run's record differs from this page; to make it again, copy the page the run writes over this one, as `docs/development.md` says under "Browser suite".

Each table is a page and each row a control.
"Sent" is the method, the address and the names of the fields sent, never their values, with the fields the walk typed in or chose.
"Answer" gives the status of each answer, the first to what was sent and the last to where the browser ended up.
"The page there" gives its heading, setup's step, and its notice or its refusal when it shows one.
"Result" says whether the press did what its words promise, by the check the walk makes for it, whether it was refused for a reason the page gives, or whether it failed.
A link that leaves the pages is listed with where it leads, and not followed.

74 pages, 1319 controls on them, 785 presses.

## signin

In the `household` scenario, with nobody signed in: 1 control, 1 control pressed here.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Sign in" | POST /ui/signin (name, password); typed: name, password | 303, 200 | /ui/watchlist | "My watchlist" | Done: signs in |

## library

In the `household` scenario, signed in as the admin: 137 controls, 137 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is pressed here for every page of this scenario and person, which draw the same 9 controls.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "My watchlist" (navigation) | GET /ui/watchlist | 200 | /ui/watchlist | "My watchlist" | Done: shows the page it names |
| Link "Library" (navigation) | GET /ui/library | 200 | /ui/library | "Library" | Done: shows the page it names |
| Link "Search" (navigation) | GET /ui/search | 200 | /ui/search | "Search" | Done: shows the page it names |
| Button "Menu" (navigation) | nothing |  | /ui/library | "Library" | Done: opens what else the bar holds |
| Link "Users" (navigation) | GET /ui/users | 200 | /ui/users | "Users" | Done: shows the page it names |
| Link "Finished titles" (navigation) | GET /ui/finished | 200 | /ui/finished | "Finished titles" | Done: shows the page it names |
| Link "Settings" (navigation) | GET /ui/settings | 200 | /ui/settings | "Settings" | Done: shows the page it names |
| Button "Sign out" (navigation) | POST /ui/signout | 303, 200 | /ui/signin | "Sign in" | Done: signs out |
| Link "All" | GET /ui/library?show=all | 200 | /ui/library?show=all | "Library" | Done: shows the page it names |
| Link "Films" | GET /ui/library?show=movies | 200 | /ui/library?show=movies | "Library" | Done: shows the page it names |
| Link "Shows" | GET /ui/library?show=shows | 200 | /ui/library?show=shows | "Library" | Done: shows the page it names |
| Link "On my list" | GET /ui/library?show=mine | 200 | /ui/library?show=mine | "Library" | Done: shows the page it names |
| Link "Leaving" | GET /ui/library?show=leaving | 200 | /ui/library?show=leaving | "Library" | Done: shows the page it names |
| Button "Grid" | nothing |  | /ui/library | "Library" | Done: shows the titles in its view |
| Button "Rows" | nothing |  | /ui/library | "Library" | Done: shows the titles in its view |
| Link "Deep Field Fetching" (Deep Field (2025), hidden from a screen reader) | GET /ui/title/s/204 | 200 | /ui/title/s/204 | "Deep Field (2025)" | Done: shows the page it names |
| Link "Deep Field (2025)" (Deep Field (2025)) | GET /ui/title/s/204 | 200 | /ui/title/s/204 | "Deep Field (2025)" | Done: shows the page it names |
| Button "Keep forever" (Deep Field (2025)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=s.204#card-s-204 | "Library"; notice: "Deep Field is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Deep Field (2025)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=s.204#card-s-204 | "Library"; notice: "Deep Field is off your list." | Done: says the title is off the list |
| Link "Evergreen Kept" (Evergreen (2012), hidden from a screen reader) | GET /ui/title/m/105 | 200 | /ui/title/m/105 | "Evergreen (2012)" | Done: shows the page it names |
| Link "Evergreen (2012)" (Evergreen (2012)) | GET /ui/title/m/105 | 200 | /ui/title/m/105 | "Evergreen (2012)" | Done: shows the page it names |
| Button "Stop keeping" (Evergreen (2012)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=unkept&title=m.105#card-m-105 | "Library"; notice: "Evergreen is no longer kept forever." | Done: says the title is no longer kept forever |
| Button "Remove" (Evergreen (2012)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=m.105#card-m-105 | "Library"; notice: "Evergreen is off your list." | Done: says the title is off the list |
| Link "Far Meadow Cannot be fetched" (Far Meadow (2019), hidden from a screen reader) | GET /ui/title/s/206 | 200 | /ui/title/s/206 | "Far Meadow (2019)" | Done: shows the page it names |
| Link "Far Meadow (2019)" (Far Meadow (2019)) | GET /ui/title/s/206 | 200 | /ui/title/s/206 | "Far Meadow (2019)" | Done: shows the page it names |
| Button "Keep forever" (Far Meadow (2019)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=s.206#card-s-206 | "Library"; notice: "Far Meadow is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Far Meadow (2019)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=s.206#card-s-206 | "Library"; notice: "Far Meadow is off your list." | Done: says the title is off the list |
| Link "Harbour Lights" (Harbour Lights (2014), hidden from a screen reader) | GET /ui/title/s/201 | 200 | /ui/title/s/201 | "Harbour Lights (2014)" | Done: shows the page it names |
| Link "Harbour Lights (2014)" (Harbour Lights (2014)) | GET /ui/title/s/201 | 200 | /ui/title/s/201 | "Harbour Lights (2014)" | Done: shows the page it names |
| Button "Keep forever" (Harbour Lights (2014)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=s.201#card-s-201 | "Library"; notice: "Harbour Lights is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Harbour Lights (2014)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=s.201#card-s-201 | "Library"; notice: "Harbour Lights is off your list." | Done: says the title is off the list |
| Link "Holiday Video Unmatched" (Holiday Video, hidden from a screen reader) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Holiday.Video.2019.mkv" | Done: shows the page it names |
| Link "Holiday Video" (Holiday Video) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Holiday.Video.2019.mkv" | Done: shows the page it names |
| Link "Lost Signal Not found yet" (Lost Signal (2003), hidden from a screen reader) | GET /ui/title/m/104 | 200 | /ui/title/m/104 | "Lost Signal (2003)" | Done: shows the page it names |
| Link "Lost Signal (2003)" (Lost Signal (2003)) | GET /ui/title/m/104 | 200 | /ui/title/m/104 | "Lost Signal (2003)" | Done: shows the page it names |
| Button "Keep forever" (Lost Signal (2003)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=m.104#card-m-104 | "Library"; notice: "Lost Signal is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Lost Signal (2003)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=m.104#card-m-104 | "Library"; notice: "Lost Signal is off your list." | Done: says the title is off the list |
| Link "Low Tide" (Low Tide, hidden from a screen reader) | GET /ui/title/m/111 | 200 | /ui/title/m/111 | "Low Tide (2017)" | Done: shows the page it names |
| Link "Low Tide" (Low Tide) | GET /ui/title/m/111 | 200 | /ui/title/m/111 | "Low Tide (2017)" | Done: shows the page it names |
| Button "Keep forever" (Low Tide) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=m.111#card-m-111 | "Library"; notice: "Low Tide is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Low Tide) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=m.111#card-m-111 | "Library"; notice: "Low Tide is off your list." | Done: says the title is off the list |
| Link "Night Ferry" (Night Ferry (2015), hidden from a screen reader) | GET /ui/title/m/110 | 200 | /ui/title/m/110 | "Night Ferry (2015)" | Done: shows the page it names |
| Link "Night Ferry (2015)" (Night Ferry (2015)) | GET /ui/title/m/110 | 200 | /ui/title/m/110 | "Night Ferry (2015)" | Done: shows the page it names |
| Button "Keep forever" (Night Ferry (2015)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=m.110#card-m-110 | "Library"; notice: "Night Ferry is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Night Ferry (2015)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=m.110#card-m-110 | "Library"; notice: "Night Ferry is off your list." | Done: says the title is off the list |
| Link "Northern Lights Leaving {date}" (Northern Lights (2016), hidden from a screen reader) | GET /ui/title/m/102 | 200 | /ui/title/m/102 | "Northern Lights (2016)" | Done: shows the page it names |
| Link "Northern Lights (2016)" (Northern Lights (2016)) | GET /ui/title/m/102 | 200 | /ui/title/m/102 | "Northern Lights (2016)" | Done: shows the page it names |
| Button "Add to my list" (Northern Lights (2016)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=back&title=m.102#card-m-102 | "Library"; notice: "Northern Lights is back on your list." | Done: says the title is on the list |
| Link "Paper Kites Waiting" (Paper Kites (2021), hidden from a screen reader) | GET /ui/title/m/103 | 200 | /ui/title/m/103 | "Paper Kites (2021)" | Done: shows the page it names |
| Link "Paper Kites (2021)" (Paper Kites (2021)) | GET /ui/title/m/103 | 200 | /ui/title/m/103 | "Paper Kites (2021)" | Done: shows the page it names |
| Button "Add to my list" (Paper Kites (2021)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.103#card-m-103 | "Library"; notice: "Paper Kites is on your list." | Done: says the title is on the list |
| Link "Return to the Lighthouse In a set" (Return to the Lighthouse (2003), hidden from a screen reader) | GET /ui/title/m/116 | 200 | /ui/title/m/116 | "Return to the Lighthouse (2003)" | Done: shows the page it names |
| Link "Return to the Lighthouse (2003)" (Return to the Lighthouse (2003)) | GET /ui/title/m/116 | 200 | /ui/title/m/116 | "Return to the Lighthouse (2003)" | Done: shows the page it names |
| Button "Add to my list" (Return to the Lighthouse (2003)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.116#card-m-116 | "Library"; notice: "Return to the Lighthouse is on your list." | Done: says the title is on the list |
| Link "Slow Rivers Kept" (Slow Rivers (2022), hidden from a screen reader) | GET /ui/title/s/202 | 200 | /ui/title/s/202 | "Slow Rivers (2022)" | Done: shows the page it names |
| Link "Slow Rivers (2022)" (Slow Rivers (2022)) | GET /ui/title/s/202 | 200 | /ui/title/s/202 | "Slow Rivers (2022)" | Done: shows the page it names |
| Button "Keep forever" (Slow Rivers (2022)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=s.202#card-s-202 | "Library"; notice: "Slow Rivers is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Slow Rivers (2022)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=s.202#card-s-202 | "Library"; notice: "Slow Rivers is off your list." | Done: says the title is off the list |
| Link "Small Hours" (Small Hours (2020), hidden from a screen reader) | GET /ui/title/m/108 | 200 | /ui/title/m/108 | "Small Hours (2020)" | Done: shows the page it names |
| Link "Small Hours (2020)" (Small Hours (2020)) | GET /ui/title/m/108 | 200 | /ui/title/m/108 | "Small Hours (2020)" | Done: shows the page it names |
| Button "Add to my list" (Small Hours (2020)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.108#card-m-108 | "Library"; notice: "Small Hours is on your list." | Done: says the title is on the list |
| Link "Sparrow Hill" (Sparrow Hill (2011), hidden from a screen reader) | GET /ui/title/m/112 | 200 | /ui/title/m/112 | "Sparrow Hill (2011)" | Done: shows the page it names |
| Link "Sparrow Hill (2011)" (Sparrow Hill (2011)) | GET /ui/title/m/112 | 200 | /ui/title/m/112 | "Sparrow Hill (2011)" | Done: shows the page it names |
| Button "Add to my list" (Sparrow Hill (2011)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.112#card-m-112 | "Library"; notice: "Sparrow Hill is on your list." | Done: says the title is on the list |
| Link "Static" (Static (2018), hidden from a screen reader) | GET /ui/title/m/109 | 200 | /ui/title/m/109 | "Static (2018)" | Done: shows the page it names |
| Link "Static (2018)" (Static (2018)) | GET /ui/title/m/109 | 200 | /ui/title/m/109 | "Static (2018)" | Done: shows the page it names |
| Button "Keep forever" (Static (2018)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=m.109#card-m-109 | "Library"; notice: "Static is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Static (2018)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=m.109#card-m-109 | "Library"; notice: "Static is off your list." | Done: says the title is off the list |
| Link "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every…" (The Extraordinarily Long and Winding Chronicle of the Family…, hidden from a screen reader) | GET /ui/title/m/107 | 200 | /ui/title/m/107 | "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives (2017)" | Done: shows the page it names |
| Link "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every…" (The Extraordinarily Long and Winding Chronicle of the Family…) | GET /ui/title/m/107 | 200 | /ui/title/m/107 | "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives (2017)" | Done: shows the page it names |
| Button "Add to my list" (The Extraordinarily Long and Winding Chronicle of the Family…) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.107#card-m-107 | "Library"; notice: "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives is on your list." | Done: says the title is on the list |
| Link "The Last Lighthouse In a set" (The Last Lighthouse (2005), hidden from a screen reader) | GET /ui/title/m/117 | 200 | /ui/title/m/117 | "The Last Lighthouse (2005)" | Done: shows the page it names |
| Link "The Last Lighthouse (2005)" (The Last Lighthouse (2005)) | GET /ui/title/m/117 | 200 | /ui/title/m/117 | "The Last Lighthouse (2005)" | Done: shows the page it names |
| Button "Add to my list" (The Last Lighthouse (2005)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.117#card-m-117 | "Library"; notice: "The Last Lighthouse is on your list." | Done: says the title is on the list |
| Link "The Lighthouse Keeper" (The Lighthouse Keeper (2001), hidden from a screen reader) | GET /ui/title/m/106 | 200 | /ui/title/m/106 | "The Lighthouse Keeper (2001)" | Done: shows the page it names |
| Link "The Lighthouse Keeper (2001)" (The Lighthouse Keeper (2001)) | GET /ui/title/m/106 | 200 | /ui/title/m/106 | "The Lighthouse Keeper (2001)" | Done: shows the page it names |
| Button "Add to my list" (The Lighthouse Keeper (2001)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.106#card-m-106 | "Library"; notice: "The Lighthouse Keeper is on your list." | Done: says the title is on the list |
| Link "The Quiet Harbour" (The Quiet Harbour (2019), hidden from a screen reader) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Link "The Quiet Harbour (2019)" (The Quiet Harbour (2019)) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Button "Keep forever" (The Quiet Harbour (2019)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=m.101#card-m-101 | "Library"; notice: "The Quiet Harbour is kept forever." | Done: says the title is kept forever |
| Button "Remove" (The Quiet Harbour (2019)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=m.101#card-m-101 | "Library"; notice: "The Quiet Harbour is off your list." | Done: says the title is off the list |
| Link "Tidal Shift In a set" (Tidal Shift (2010), hidden from a screen reader) | GET /ui/title/m/118 | 200 | /ui/title/m/118 | "Tidal Shift (2010)" | Done: shows the page it names |
| Link "Tidal Shift (2010)" (Tidal Shift (2010)) | GET /ui/title/m/118 | 200 | /ui/title/m/118 | "Tidal Shift (2010)" | Done: shows the page it names |
| Button "Add to my list" (Tidal Shift (2010)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.118#card-m-118 | "Library"; notice: "Tidal Shift is on your list." | Done: says the title is on the list |
| Link "Tidewater" (Tidewater (2024), hidden from a screen reader) | GET /ui/title/s/205 | 200 | /ui/title/s/205 | "Tidewater (2024)" | Done: shows the page it names |
| Link "Tidewater (2024)" (Tidewater (2024)) | GET /ui/title/s/205 | 200 | /ui/title/s/205 | "Tidewater (2024)" | Done: shows the page it names |
| Button "Keep forever" (Tidewater (2024)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=s.205#card-s-205 | "Library"; notice: "Tidewater is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Tidewater (2024)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=s.205#card-s-205 | "Library"; notice: "Tidewater is off your list." | Done: says the title is off the list |
| Link "Under the Pier" (Under the Pier (2019), hidden from a screen reader) | GET /ui/title/m/113 | 200 | /ui/title/m/113 | "Under the Pier (2019)" | Done: shows the page it names |
| Link "Under the Pier (2019)" (Under the Pier (2019)) | GET /ui/title/m/113 | 200 | /ui/title/m/113 | "Under the Pier (2019)" | Done: shows the page it names |
| Button "Add to my list" (Under the Pier (2019)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.113#card-m-113 | "Library"; notice: "Under the Pier is on your list." | Done: says the title is on the list |
| Link "Vesper" (Vesper (2006), hidden from a screen reader) | GET /ui/title/m/114 | 200 | /ui/title/m/114 | "Vesper (2006)" | Done: shows the page it names |
| Link "Vesper (2006)" (Vesper (2006)) | GET /ui/title/m/114 | 200 | /ui/title/m/114 | "Vesper (2006)" | Done: shows the page it names |
| Button "Add to my list" (Vesper (2006)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.114#card-m-114 | "Library"; notice: "Vesper is on your list." | Done: says the title is on the list |
| Link "Winter Line" (Winter Line (2023), hidden from a screen reader) | GET /ui/title/s/203 | 200 | /ui/title/s/203 | "Winter Line (2023)" | Done: shows the page it names |
| Link "Winter Line (2023)" (Winter Line (2023)) | GET /ui/title/s/203 | 200 | /ui/title/s/203 | "Winter Line (2023)" | Done: shows the page it names |
| Button "Add to my list" (Winter Line (2023)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.203#card-s-203 | "Library"; notice: "Winter Line is on your list." | Done: says the title is on the list |
| Link "Yarrow" (Yarrow (2022), hidden from a screen reader) | GET /ui/title/m/115 | 200 | /ui/title/m/115 | "Yarrow (2022)" | Done: shows the page it names |
| Link "Yarrow (2022)" (Yarrow (2022)) | GET /ui/title/m/115 | 200 | /ui/title/m/115 | "Yarrow (2022)" | Done: shows the page it names |
| Button "Add to my list" (Yarrow (2022)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.115#card-m-115 | "Library"; notice: "Yarrow is on your list." | Done: says the title is on the list |
| Link "Zero Meridian Fetching" (Zero Meridian (2014), hidden from a screen reader) | GET /ui/title/m/119 | 200 | /ui/title/m/119 | "Zero Meridian (2014)" | Done: shows the page it names |
| Link "Zero Meridian (2014)" (Zero Meridian (2014)) | GET /ui/title/m/119 | 200 | /ui/title/m/119 | "Zero Meridian (2014)" | Done: shows the page it names |
| Button "Add to my list" (Zero Meridian (2014)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.119#card-m-119 | "Library"; notice: "Zero Meridian is on your list." | Done: says the title is on the list |
| Link "Zodiac Coast Not found yet" (Zodiac Coast (2024), hidden from a screen reader) | GET /ui/title/s/207 | 200 | /ui/title/s/207 | "Zodiac Coast (2024)" | Done: shows the page it names |
| Link "Zodiac Coast (2024)" (Zodiac Coast (2024)) | GET /ui/title/s/207 | 200 | /ui/title/s/207 | "Zodiac Coast (2024)" | Done: shows the page it names |
| Button "Add to my list" (Zodiac Coast (2024)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.207#card-s-207 | "Library"; notice: "Zodiac Coast is on your list." | Done: says the title is on the list |
| Link "Zone Seven Cannot be fetched" (Zone Seven (2024), hidden from a screen reader) | GET /ui/title/s/208 | 200 | /ui/title/s/208 | "Zone Seven (2024)" | Done: shows the page it names |
| Link "Zone Seven (2024)" (Zone Seven (2024)) | GET /ui/title/s/208 | 200 | /ui/title/s/208 | "Zone Seven (2024)" | Done: shows the page it names |
| Button "Add to my list" (Zone Seven (2024)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.208#card-s-208 | "Library"; notice: "Zone Seven is on your list." | Done: says the title is on the list |
| Link "Zuma Point Fetching" (Zuma Point (2024), hidden from a screen reader) | GET /ui/title/s/209 | 200 | /ui/title/s/209 | "Zuma Point (2024)" | Done: shows the page it names |
| Link "Zuma Point (2024)" (Zuma Point (2024)) | GET /ui/title/s/209 | 200 | /ui/title/s/209 | "Zuma Point (2024)" | Done: shows the page it names |
| Button "Add to my list" (Zuma Point (2024)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.209#card-s-209 | "Library"; notice: "Zuma Point is on your list." | Done: says the title is on the list |
| Link "Zuni Mesa" (Zuni Mesa (2016), hidden from a screen reader) | GET /ui/title/m/120 | 200 | /ui/title/m/120 | "Zuni Mesa (2016)" | Done: shows the page it names |
| Link "Zuni Mesa (2016)" (Zuni Mesa (2016)) | GET /ui/title/m/120 | 200 | /ui/title/m/120 | "Zuni Mesa (2016)" | Done: shows the page it names |
| Button "Add to my list" (Zuni Mesa (2016)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.120#card-m-120 | "Library"; notice: "Zuni Mesa is on your list." | Done: says the title is on the list |
| Link "Zurich Blue" (Zurich Blue (2021), hidden from a screen reader) | GET /ui/title/s/210 | 200 | /ui/title/s/210 | "Zurich Blue (2021)" | Done: shows the page it names |
| Link "Zurich Blue (2021)" (Zurich Blue (2021)) | GET /ui/title/s/210 | 200 | /ui/title/s/210 | "Zurich Blue (2021)" | Done: shows the page it names |
| Button "Add to my list" (Zurich Blue (2021)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.210#card-s-210 | "Library"; notice: "Zurich Blue is on your list." | Done: says the title is on the list |
| Link "Zwart Hall" (Zwart Hall (2015), hidden from a screen reader) | GET /ui/title/m/121 | 200 | /ui/title/m/121 | "Zwart Hall (2015)" | Done: shows the page it names |
| Link "Zwart Hall (2015)" (Zwart Hall (2015)) | GET /ui/title/m/121 | 200 | /ui/title/m/121 | "Zwart Hall (2015)" | Done: shows the page it names |
| Button "Add to my list" (Zwart Hall (2015)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.121#card-m-121 | "Library"; notice: "Zwart Hall is on your list." | Done: says the title is on the list |
| Link "Zwin Estuary Waiting" (Zwin Estuary (2020), hidden from a screen reader) | GET /ui/title/s/211 | 200 | /ui/title/s/211 | "Zwin Estuary (2020)" | Done: shows the page it names |
| Link "Zwin Estuary (2020)" (Zwin Estuary (2020)) | GET /ui/title/s/211 | 200 | /ui/title/s/211 | "Zwin Estuary (2020)" | Done: shows the page it names |
| Button "Add to my list" (Zwin Estuary (2020)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.211#card-s-211 | "Library"; notice: "Zwin Estuary is on your list." | Done: says the title is on the list |
| Link "Zwolle Point Fetching" (Zwolle Point (2013), hidden from a screen reader) | GET /ui/title/m/122 | 200 | /ui/title/m/122 | "Zwolle Point (2013)" | Done: shows the page it names |
| Link "Zwolle Point (2013)" (Zwolle Point (2013)) | GET /ui/title/m/122 | 200 | /ui/title/m/122 | "Zwolle Point (2013)" | Done: shows the page it names |
| Button "Add to my list" (Zwolle Point (2013)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.122#card-m-122 | "Library"; notice: "Zwolle Point is on your list." | Done: says the title is on the list |
| Link "Zyl Moor" (Zyl Moor (2017), hidden from a screen reader) | GET /ui/title/m/123 | 200 | /ui/title/m/123 | "Zyl Moor (2017)" | Done: shows the page it names |
| Link "Zyl Moor (2017)" (Zyl Moor (2017)) | GET /ui/title/m/123 | 200 | /ui/title/m/123 | "Zyl Moor (2017)" | Done: shows the page it names |
| Button "Add to my list" (Zyl Moor (2017)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.123#card-m-123 | "Library"; notice: "Zyl Moor is on your list." | Done: says the title is on the list |
| Link "Zynd Valley" (Zynd Valley (2019), hidden from a screen reader) | GET /ui/title/s/212 | 200 | /ui/title/s/212 | "Zynd Valley (2019)" | Done: shows the page it names |
| Link "Zynd Valley (2019)" (Zynd Valley (2019)) | GET /ui/title/s/212 | 200 | /ui/title/s/212 | "Zynd Valley (2019)" | Done: shows the page it names |
| Button "Add to my list" (Zynd Valley (2019)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.212#card-s-212 | "Library"; notice: "Zynd Valley is on your list." | Done: says the title is on the list |
| Link "Zyrn Fjord" (Zyrn Fjord (2018), hidden from a screen reader) | GET /ui/title/s/213 | 200 | /ui/title/s/213 | "Zyrn Fjord (2018)" | Done: shows the page it names |
| Link "Zyrn Fjord (2018)" (Zyrn Fjord (2018)) | GET /ui/title/s/213 | 200 | /ui/title/s/213 | "Zyrn Fjord (2018)" | Done: shows the page it names |
| Button "Add to my list" (Zyrn Fjord (2018)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.213#card-s-213 | "Library"; notice: "Zyrn Fjord is on your list." | Done: says the title is on the list |
| Link "About" (footer) | GET /ui/about | 200 | /ui/about | "About" | Done: shows the page it names |

## library-leaving

In the `household` scenario, signed in as the admin: 19 controls, 10 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "All" | GET /ui/library?show=all | 200 | /ui/library?show=all | "Library" | Done: shows the page it names |
| Link "Films" | GET /ui/library?show=movies | 200 | /ui/library?show=movies | "Library" | Done: shows the page it names |
| Link "Shows" | GET /ui/library?show=shows | 200 | /ui/library?show=shows | "Library" | Done: shows the page it names |
| Link "On my list" | GET /ui/library?show=mine | 200 | /ui/library?show=mine | "Library" | Done: shows the page it names |
| Link "Leaving" | GET /ui/library?show=leaving | 200 | /ui/library?show=leaving | "Library" | Done: shows the page it names |
| Button "Grid" | nothing |  | /ui/library?show=leaving | "Library" | Done: shows the titles in its view |
| Button "Rows" | nothing |  | /ui/library?show=leaving | "Library" | Done: shows the titles in its view |
| Link "Northern Lights Leaving {date}" (Northern Lights (2016), hidden from a screen reader) | GET /ui/title/m/102 | 200 | /ui/title/m/102 | "Northern Lights (2016)" | Done: shows the page it names |
| Link "Northern Lights (2016)" (Northern Lights (2016)) | GET /ui/title/m/102 | 200 | /ui/title/m/102 | "Northern Lights (2016)" | Done: shows the page it names |
| Button "Add to my list" (Northern Lights (2016)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?show=leaving&did=back&title=m.102#card-m-102 | "Library"; notice: "Northern Lights is back on your list." | Done: says the title is on the list |

## watchlist

In the `household` scenario, signed in as the admin: 60 controls, 51 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "All 11" | GET /ui/watchlist | 200 | /ui/watchlist | "My watchlist" | Done: shows the page it names |
| Link "Fetching 1" | GET /ui/watchlist?show=fetching | 200 | /ui/watchlist?show=fetching | "My watchlist" | Done: shows the page it names |
| Link "Not found yet 1" | GET /ui/watchlist?show=not-found | 200 | /ui/watchlist?show=not-found | "My watchlist" | Done: shows the page it names |
| Link "Cannot be fetched 1" | GET /ui/watchlist?show=cannot-fetch | 200 | /ui/watchlist?show=cannot-fetch | "My watchlist" | Done: shows the page it names |
| Button "Grid" | nothing |  | /ui/watchlist | "My watchlist" | Done: shows the titles in its view |
| Button "Rows" | nothing |  | /ui/watchlist | "My watchlist" | Done: shows the titles in its view |
| Link "Slow Rivers Kept" (Slow Rivers (2022), hidden from a screen reader) | GET /ui/title/s/202 | 200 | /ui/title/s/202 | "Slow Rivers (2022)" | Done: shows the page it names |
| Link "Slow Rivers (2022)" (Slow Rivers (2022)) | GET /ui/title/s/202 | 200 | /ui/title/s/202 | "Slow Rivers (2022)" | Done: shows the page it names |
| Button "Keep forever" (Slow Rivers (2022)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=s.202#card-s-202 | "My watchlist"; notice: "Slow Rivers is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Slow Rivers (2022)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=s.202#card-s-202 | "My watchlist"; notice: "Slow Rivers is off your list." | Done: says the title is off the list |
| Link "Night Ferry" (Night Ferry (2015), hidden from a screen reader) | GET /ui/title/m/110 | 200 | /ui/title/m/110 | "Night Ferry (2015)" | Done: shows the page it names |
| Link "Night Ferry (2015)" (Night Ferry (2015)) | GET /ui/title/m/110 | 200 | /ui/title/m/110 | "Night Ferry (2015)" | Done: shows the page it names |
| Button "Keep forever" (Night Ferry (2015)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=m.110#card-m-110 | "My watchlist"; notice: "Night Ferry is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Night Ferry (2015)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=m.110#card-m-110 | "My watchlist"; notice: "Night Ferry is off your list." | Done: says the title is off the list |
| Link "Tidewater" (Tidewater (2024), hidden from a screen reader) | GET /ui/title/s/205 | 200 | /ui/title/s/205 | "Tidewater (2024)" | Done: shows the page it names |
| Link "Tidewater (2024)" (Tidewater (2024)) | GET /ui/title/s/205 | 200 | /ui/title/s/205 | "Tidewater (2024)" | Done: shows the page it names |
| Button "Keep forever" (Tidewater (2024)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=s.205#card-s-205 | "My watchlist"; notice: "Tidewater is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Tidewater (2024)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=s.205#card-s-205 | "My watchlist"; notice: "Tidewater is off your list." | Done: says the title is off the list |
| Link "Deep Field Fetching" (Deep Field (2025), hidden from a screen reader) | GET /ui/title/s/204 | 200 | /ui/title/s/204 | "Deep Field (2025)" | Done: shows the page it names |
| Link "Deep Field (2025)" (Deep Field (2025)) | GET /ui/title/s/204 | 200 | /ui/title/s/204 | "Deep Field (2025)" | Done: shows the page it names |
| Button "Keep forever" (Deep Field (2025)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=s.204#card-s-204 | "My watchlist"; notice: "Deep Field is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Deep Field (2025)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=s.204#card-s-204 | "My watchlist"; notice: "Deep Field is off your list." | Done: says the title is off the list |
| Link "Low Tide" (Low Tide, hidden from a screen reader) | GET /ui/title/m/111 | 200 | /ui/title/m/111 | "Low Tide (2017)" | Done: shows the page it names |
| Link "Low Tide" (Low Tide) | GET /ui/title/m/111 | 200 | /ui/title/m/111 | "Low Tide (2017)" | Done: shows the page it names |
| Button "Keep forever" (Low Tide) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=m.111#card-m-111 | "My watchlist"; notice: "Low Tide is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Low Tide) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=m.111#card-m-111 | "My watchlist"; notice: "Low Tide is off your list." | Done: says the title is off the list |
| Link "Far Meadow Cannot be fetched" (Far Meadow (2019), hidden from a screen reader) | GET /ui/title/s/206 | 200 | /ui/title/s/206 | "Far Meadow (2019)" | Done: shows the page it names |
| Link "Far Meadow (2019)" (Far Meadow (2019)) | GET /ui/title/s/206 | 200 | /ui/title/s/206 | "Far Meadow (2019)" | Done: shows the page it names |
| Button "Keep forever" (Far Meadow (2019)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=s.206#card-s-206 | "My watchlist"; notice: "Far Meadow is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Far Meadow (2019)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=s.206#card-s-206 | "My watchlist"; notice: "Far Meadow is off your list." | Done: says the title is off the list |
| Link "Lost Signal Not found yet" (Lost Signal (2003), hidden from a screen reader) | GET /ui/title/m/104 | 200 | /ui/title/m/104 | "Lost Signal (2003)" | Done: shows the page it names |
| Link "Lost Signal (2003)" (Lost Signal (2003)) | GET /ui/title/m/104 | 200 | /ui/title/m/104 | "Lost Signal (2003)" | Done: shows the page it names |
| Button "Keep forever" (Lost Signal (2003)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=m.104#card-m-104 | "My watchlist"; notice: "Lost Signal is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Lost Signal (2003)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=m.104#card-m-104 | "My watchlist"; notice: "Lost Signal is off your list." | Done: says the title is off the list |
| Link "Static" (Static (2018), hidden from a screen reader) | GET /ui/title/m/109 | 200 | /ui/title/m/109 | "Static (2018)" | Done: shows the page it names |
| Link "Static (2018)" (Static (2018)) | GET /ui/title/m/109 | 200 | /ui/title/m/109 | "Static (2018)" | Done: shows the page it names |
| Button "Keep forever" (Static (2018)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=m.109#card-m-109 | "My watchlist"; notice: "Static is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Static (2018)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=m.109#card-m-109 | "My watchlist"; notice: "Static is off your list." | Done: says the title is off the list |
| Link "The Quiet Harbour" (The Quiet Harbour (2019), hidden from a screen reader) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Link "The Quiet Harbour (2019)" (The Quiet Harbour (2019)) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Button "Keep forever" (The Quiet Harbour (2019)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=m.101#card-m-101 | "My watchlist"; notice: "The Quiet Harbour is kept forever." | Done: says the title is kept forever |
| Button "Remove" (The Quiet Harbour (2019)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=m.101#card-m-101 | "My watchlist"; notice: "The Quiet Harbour is off your list." | Done: says the title is off the list |
| Link "Evergreen Kept" (Evergreen (2012), hidden from a screen reader) | GET /ui/title/m/105 | 200 | /ui/title/m/105 | "Evergreen (2012)" | Done: shows the page it names |
| Link "Evergreen (2012)" (Evergreen (2012)) | GET /ui/title/m/105 | 200 | /ui/title/m/105 | "Evergreen (2012)" | Done: shows the page it names |
| Button "Stop keeping" (Evergreen (2012)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=unkept&title=m.105#card-m-105 | "My watchlist"; notice: "Evergreen is no longer kept forever." | Done: says the title is no longer kept forever |
| Button "Remove" (Evergreen (2012)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=m.105#card-m-105 | "My watchlist"; notice: "Evergreen is off your list." | Done: says the title is off the list |
| Link "Harbour Lights" (Harbour Lights (2014), hidden from a screen reader) | GET /ui/title/s/201 | 200 | /ui/title/s/201 | "Harbour Lights (2014)" | Done: shows the page it names |
| Link "Harbour Lights (2014)" (Harbour Lights (2014)) | GET /ui/title/s/201 | 200 | /ui/title/s/201 | "Harbour Lights (2014)" | Done: shows the page it names |
| Button "Keep forever" (Harbour Lights (2014)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=s.201#card-s-201 | "My watchlist"; notice: "Harbour Lights is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Harbour Lights (2014)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=s.201#card-s-201 | "My watchlist"; notice: "Harbour Lights is off your list." | Done: says the title is off the list |
| Button "Put back" (Northern Lights You removed it on {date}. It is on no list…) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=back&title=m.102#card-m-102 | "My watchlist"; notice: "Northern Lights is back on your list." | Done: says the title is on the list |

## watchlist-waiting

In the `household` scenario, signed in as the admin: 15 controls, 6 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "All 11" | GET /ui/watchlist | 200 | /ui/watchlist | "My watchlist" | Done: shows the page it names |
| Link "Fetching 1" | GET /ui/watchlist?show=fetching | 200 | /ui/watchlist?show=fetching | "My watchlist" | Done: shows the page it names |
| Link "Waiting 0" | GET /ui/watchlist?show=waiting | 200 | /ui/watchlist?show=waiting | "My watchlist" | Done: shows the page it names |
| Link "Not found yet 1" | GET /ui/watchlist?show=not-found | 200 | /ui/watchlist?show=not-found | "My watchlist" | Done: shows the page it names |
| Link "Cannot be fetched 1" | GET /ui/watchlist?show=cannot-fetch | 200 | /ui/watchlist?show=cannot-fetch | "My watchlist" | Done: shows the page it names |
| Link "Show the whole list." | GET /ui/watchlist | 200 | /ui/watchlist | "My watchlist" | Done: shows the page it names |

## search

In the `household` scenario, signed in as the admin: 10 controls, 1 control pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Search" (Search for a film or show) | GET /ui/search (q); typed: q | 200 | /ui/search?q=… | "Search" | Done: shows what was found |

## search-several

In the `household` scenario, signed in as the admin: 30 controls, 21 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Search" (Search for a film or show) | GET /ui/search (q) | 200 | /ui/search?q=harbour | "Search" | Done: shows what was found |
| Button "Grid" | nothing |  | /ui/search?q=harbour | "Search" | Done: shows the titles in its view |
| Button "Rows" | nothing |  | /ui/search?q=harbour | "Search" | Done: shows the titles in its view |
| Link "The Quiet Harbour" (The Quiet Harbour (2019), hidden from a screen reader) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Link "The Quiet Harbour (2019)" (The Quiet Harbour (2019)) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Button "Keep forever" (The Quiet Harbour (2019)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/search?q=harbour&did=kept&title=m.101#card-m-101 | "Search"; notice: "The Quiet Harbour is kept forever." | Done: says the title is kept forever |
| Button "Remove" (The Quiet Harbour (2019)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/search?q=harbour&did=removed&title=m.101#card-m-101 | "Search"; notice: "The Quiet Harbour is off your list." | Done: says the title is off the list |
| Link "Harbour Lights" (Harbour Lights (2014), hidden from a screen reader) | GET /ui/title/s/201 | 200 | /ui/title/s/201 | "Harbour Lights (2014)" | Done: shows the page it names |
| Link "Harbour Lights (2014)" (Harbour Lights (2014)) | GET /ui/title/s/201 | 200 | /ui/title/s/201 | "Harbour Lights (2014)" | Done: shows the page it names |
| Button "Keep forever" (Harbour Lights (2014)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/search?q=harbour&did=kept&title=s.201#card-s-201 | "Search"; notice: "Harbour Lights is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Harbour Lights (2014)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/search?q=harbour&did=removed&title=s.201#card-s-201 | "Search"; notice: "Harbour Lights is off your list." | Done: says the title is off the list |
| Link "Harbour Master Not in the library" (Harbour Master (2018), hidden from a screen reader) | GET /ui/title/m/301 | 200 | /ui/title/m/301 | "Harbour Master (2018)" | Done: shows the page it names |
| Link "Harbour Master (2018)" (Harbour Master (2018)) | GET /ui/title/m/301 | 200 | /ui/title/m/301 | "Harbour Master (2018)" | Done: shows the page it names |
| Button "Add to my list" (Harbour Master (2018)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/search?q=harbour&did=added&title=m.301#card-m-301 | "Search"; notice: "Harbour Master is on your list." | Done: says the title is on the list |
| Link "A Harbour in Winter Not in the library" (A Harbour in Winter (2020), hidden from a screen reader) | GET /ui/title/s/302 | 200 | /ui/title/s/302 | "A Harbour in Winter (2020)" | Done: shows the page it names |
| Link "A Harbour in Winter (2020)" (A Harbour in Winter (2020)) | GET /ui/title/s/302 | 200 | /ui/title/s/302 | "A Harbour in Winter (2020)" | Done: shows the page it names |
| Button "Add to my list" (A Harbour in Winter (2020)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/search?q=harbour&did=added&title=s.302#card-s-302 | "Search"; notice: "A Harbour in Winter is on your list." | Done: says the title is on the list |
| Link "Harbour of Glass Not in the library" (Harbour of Glass (1998), hidden from a screen reader) | GET /ui/title/m/303 | 200 | /ui/title/m/303 | "Harbour of Glass (1998)" | Done: shows the page it names |
| Link "Harbour of Glass (1998)" (Harbour of Glass (1998)) | GET /ui/title/m/303 | 200 | /ui/title/m/303 | "Harbour of Glass (1998)" | Done: shows the page it names |
| Button "Add to my list" (Harbour of Glass (1998)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/search?q=harbour&did=added&title=m.303#card-m-303 | "Search"; notice: "Harbour of Glass is on your list." | Done: says the title is on the list |
| Link "More results" | GET /ui/search?q=harbour&pages=2 | 200 | /ui/search?q=harbour&pages=2#card-m-303 | "Search" | Done: shows more of what was found, after the last title already shown |

## search-none

In the `household` scenario, signed in as the admin: 10 controls, 1 control pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Search" (Search for a film or show) | GET /ui/search (q) | 200 | /ui/search?q=zzzz | "Search" | Done: shows what was found |

## search-failing

In the `household` scenario, signed in as the admin: 10 controls, 1 control pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Search" (Search for a film or show) | GET /ui/search (q) | 200 | /ui/search?q=fail | "Search"; refusal: "Search got no answer from TMDB. Try again in a minute." | Refused (shows what was found) |

## search-more-failing

In the `household` scenario, signed in as the admin: 30 controls, 21 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Search" (Search for a film or show) | GET /ui/search (q) | 200 | /ui/search?q=harbours | "Search" | Done: shows what was found |
| Button "Grid" | nothing |  | /ui/search?q=harbours&pages=2 | "Search"; refusal: "Search got no answer from TMDB for more results. Try again in a minute." | Done: shows the titles in its view |
| Button "Rows" | nothing |  | /ui/search?q=harbours&pages=2 | "Search"; refusal: "Search got no answer from TMDB for more results. Try again in a minute." | Done: shows the titles in its view |
| Link "The Quiet Harbour" (The Quiet Harbour (2019), hidden from a screen reader) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Link "The Quiet Harbour (2019)" (The Quiet Harbour (2019)) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Button "Keep forever" (The Quiet Harbour (2019)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/search?q=harbours&pages=2&did=kept&title=m.101#card-m-101 | "Search"; notice: "The Quiet Harbour is kept forever."; refusal: "Search got no answer from TMDB for more results. Try again in a minute." | Done: says the title is kept forever |
| Button "Remove" (The Quiet Harbour (2019)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/search?q=harbours&pages=2&did=removed&title=m.101#card-m-101 | "Search"; notice: "The Quiet Harbour is off your list."; refusal: "Search got no answer from TMDB for more results. Try again in a minute." | Done: says the title is off the list |
| Link "Harbour Lights" (Harbour Lights (2014), hidden from a screen reader) | GET /ui/title/s/201 | 200 | /ui/title/s/201 | "Harbour Lights (2014)" | Done: shows the page it names |
| Link "Harbour Lights (2014)" (Harbour Lights (2014)) | GET /ui/title/s/201 | 200 | /ui/title/s/201 | "Harbour Lights (2014)" | Done: shows the page it names |
| Button "Keep forever" (Harbour Lights (2014)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/search?q=harbours&pages=2&did=kept&title=s.201#card-s-201 | "Search"; notice: "Harbour Lights is kept forever."; refusal: "Search got no answer from TMDB for more results. Try again in a minute." | Done: says the title is kept forever |
| Button "Remove" (Harbour Lights (2014)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/search?q=harbours&pages=2&did=removed&title=s.201#card-s-201 | "Search"; notice: "Harbour Lights is off your list."; refusal: "Search got no answer from TMDB for more results. Try again in a minute." | Done: says the title is off the list |
| Link "Harbour Master Not in the library" (Harbour Master (2018), hidden from a screen reader) | GET /ui/title/m/301 | 200 | /ui/title/m/301 | "Harbour Master (2018)" | Done: shows the page it names |
| Link "Harbour Master (2018)" (Harbour Master (2018)) | GET /ui/title/m/301 | 200 | /ui/title/m/301 | "Harbour Master (2018)" | Done: shows the page it names |
| Button "Add to my list" (Harbour Master (2018)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/search?q=harbours&pages=2&did=added&title=m.301#card-m-301 | "Search"; notice: "Harbour Master is on your list."; refusal: "Search got no answer from TMDB for more results. Try again in a minute." | Done: says the title is on the list |
| Link "A Harbour in Winter Not in the library" (A Harbour in Winter (2020), hidden from a screen reader) | GET /ui/title/s/302 | 200 | /ui/title/s/302 | "A Harbour in Winter (2020)" | Done: shows the page it names |
| Link "A Harbour in Winter (2020)" (A Harbour in Winter (2020)) | GET /ui/title/s/302 | 200 | /ui/title/s/302 | "A Harbour in Winter (2020)" | Done: shows the page it names |
| Button "Add to my list" (A Harbour in Winter (2020)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/search?q=harbours&pages=2&did=added&title=s.302#card-s-302 | "Search"; notice: "A Harbour in Winter is on your list."; refusal: "Search got no answer from TMDB for more results. Try again in a minute." | Done: says the title is on the list |
| Link "Harbour of Glass Not in the library" (Harbour of Glass (1998), hidden from a screen reader) | GET /ui/title/m/303 | 200 | /ui/title/m/303 | "Harbour of Glass (1998)" | Done: shows the page it names |
| Link "Harbour of Glass (1998)" (Harbour of Glass (1998)) | GET /ui/title/m/303 | 200 | /ui/title/m/303 | "Harbour of Glass (1998)" | Done: shows the page it names |
| Button "Add to my list" (Harbour of Glass (1998)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/search?q=harbours&pages=2&did=added&title=m.303#card-m-303 | "Search"; notice: "Harbour of Glass is on your list."; refusal: "Search got no answer from TMDB for more results. Try again in a minute." | Done: says the title is on the list |
| Link "More results" | GET /ui/search?q=harbours&pages=2&again=1 | 200 | /ui/search?q=harbours&pages=2&again=1#card-m-303 | "Search"; refusal: "Search got no answer from TMDB for more results. Try again in a minute." | Refused (asks TMDB again for more of what was found) |

## search-collection

In the `household` scenario, signed in as the admin: 17 controls, 8 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Search" (Search for a film or show) | GET /ui/search (q) | 200 | /ui/search?q=harbour collection | "Search" | Done: shows what was found |
| Link "Harbour Collection" (Harbour Collection Collection · 4 films, 1998 to 2019, hidden from a screen reader) | GET /ui/collection/9001 | 200 | /ui/collection/9001 | "Harbour Collection" | Done: shows the page it names |
| Link "Harbour Collection" (Harbour Collection Collection · 4 films, 1998 to 2019) | GET /ui/collection/9001 | 200 | /ui/collection/9001 | "Harbour Collection" | Done: shows the page it names |
| Button "Grid" | nothing |  | /ui/search?q=harbour collection | "Search" | Done: shows the titles in its view |
| Button "Rows" | nothing |  | /ui/search?q=harbour collection | "Search" | Done: shows the titles in its view |
| Link "Harbour Master Not in the library" (Harbour Master (2018), hidden from a screen reader) | GET /ui/title/m/301 | 200 | /ui/title/m/301 | "Harbour Master (2018)" | Done: shows the page it names |
| Link "Harbour Master (2018)" (Harbour Master (2018)) | GET /ui/title/m/301 | 200 | /ui/title/m/301 | "Harbour Master (2018)" | Done: shows the page it names |
| Button "Add to my list" (Harbour Master (2018)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/search?q=harbour collection&did=added&title=m.301#card-m-301 | "Search"; notice: "Harbour Master is on your list." | Done: says the title is on the list |

## collection

In the `household` scenario, signed in as the admin: 25 controls, 16 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add the 3 films not on your list" | POST /ui/collection/9001/add (films) | 303, 200 | /ui/collection/9001?added=303,304,301 | "Harbour Collection"; notice: "Added 3 films to your list." | Done: says how many films it added |
| Button "Grid" | nothing |  | /ui/collection/9001 | "Harbour Collection" | Done: shows the titles in its view |
| Button "Rows" | nothing |  | /ui/collection/9001 | "Harbour Collection" | Done: shows the titles in its view |
| Link "Harbour of Glass Not in the library" (Harbour of Glass (1998), hidden from a screen reader) | GET /ui/title/m/303 | 200 | /ui/title/m/303 | "Harbour of Glass (1998)" | Done: shows the page it names |
| Link "Harbour of Glass (1998)" (Harbour of Glass (1998)) | GET /ui/title/m/303 | 200 | /ui/title/m/303 | "Harbour of Glass (1998)" | Done: shows the page it names |
| Button "Add to my list" (Harbour of Glass (1998)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/collection/9001?did=added&title=m.303#card-m-303 | "Harbour Collection"; notice: "Harbour of Glass is on your list." | Done: says the title is on the list |
| Link "Harbour Bells Not in the library" (Harbour Bells (2011), hidden from a screen reader) | GET /ui/title/m/304 | 200 | /ui/title/m/304 | "Harbour Bells (2011)" | Done: shows the page it names |
| Link "Harbour Bells (2011)" (Harbour Bells (2011)) | GET /ui/title/m/304 | 200 | /ui/title/m/304 | "Harbour Bells (2011)" | Done: shows the page it names |
| Button "Add to my list" (Harbour Bells (2011)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/collection/9001?did=added&title=m.304#card-m-304 | "Harbour Collection"; notice: "Harbour Bells is on your list." | Done: says the title is on the list |
| Link "Harbour Master Not in the library" (Harbour Master (2018), hidden from a screen reader) | GET /ui/title/m/301 | 200 | /ui/title/m/301 | "Harbour Master (2018)" | Done: shows the page it names |
| Link "Harbour Master (2018)" (Harbour Master (2018)) | GET /ui/title/m/301 | 200 | /ui/title/m/301 | "Harbour Master (2018)" | Done: shows the page it names |
| Button "Add to my list" (Harbour Master (2018)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/collection/9001?did=added&title=m.301#card-m-301 | "Harbour Collection"; notice: "Harbour Master is on your list." | Done: says the title is on the list |
| Link "The Quiet Harbour" (The Quiet Harbour (2019), hidden from a screen reader) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Link "The Quiet Harbour (2019)" (The Quiet Harbour (2019)) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Button "Keep forever" (The Quiet Harbour (2019)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/collection/9001?did=kept&title=m.101#card-m-101 | "Harbour Collection"; notice: "The Quiet Harbour is kept forever." | Done: says the title is kept forever |
| Button "Remove" (The Quiet Harbour (2019)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/collection/9001?did=removed&title=m.101#card-m-101 | "Harbour Collection"; notice: "The Quiet Harbour is off your list." | Done: says the title is off the list |

## title-listed

In the `household` scenario, signed in as the admin: 17 controls, 8 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep forever" (On your list since {date}, added here.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/101?did=kept&title=m.101 | "The Quiet Harbour (2019)"; notice: "The Quiet Harbour is kept forever." | Done: says the title is kept forever |
| Button "Remove" (On your list since {date}, added here.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/101?did=removed&title=m.101 | "The Quiet Harbour (2019)"; notice: "The Quiet Harbour is off your list." | Done: says the title is off the list |
| Button "Keep forever" (On James's list since {date}, added when they started…) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/101?did=kept&title=m.101&user=James | "The Quiet Harbour (2019)"; notice: "The Quiet Harbour is kept forever on James's list." | Done: says the title is kept forever |
| Button "Remove" (On James's list since {date}, added when they started…) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/101?did=removed&title=m.101&user=James | "The Quiet Harbour (2019)"; notice: "The Quiet Harbour is off James's list." | Done: says the title is off the list |
| Button "Keep forever" (On Jo's list since {date}, added when DMM was set up. Not…) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/101?did=kept&title=m.101&user=Jo | "The Quiet Harbour (2019)"; notice: "The Quiet Harbour is kept forever on Jo's list." | Done: says the title is kept forever |
| Button "Remove" (On Jo's list since {date}, added when DMM was set up. Not…) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/101?did=removed&title=m.101&user=Jo | "The Quiet Harbour (2019)"; notice: "The Quiet Harbour is off Jo's list." | Done: says the title is off the list |
| Link "Film · 1080p BluRay · added directly" (Film · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "The.Quiet.Harbour.1080p.BluRay.x264" | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/101 (releases) | 200 | /ui/title/m/101?releases=1#releases | "The Quiet Harbour (2019)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-leaving

In the `household` scenario, signed in as the admin: 13 controls, 4 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/m/102?did=back&title=m.102 | "Northern Lights (2016)"; notice: "Northern Lights is back on your list." | Done: says the title is on the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/102?did=added&title=m.102&user=James | "Northern Lights (2016)"; notice: "Northern Lights is on James's list." | Done: says the title is on the list |
| Link "Film · 1080p BluRay · added directly" (Film · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Northern.Lights.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/102 (releases) | 200 | /ui/title/m/102?releases=1#releases | "Northern Lights (2016)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-waiting

In the `household` scenario, signed in as the admin: 14 controls, 5 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/m/103?did=added&title=m.103 | "Paper Kites (2021)"; notice: "Paper Kites is on your list." | Done: says the title is on the list |
| Button "Keep forever" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/103?did=kept&title=m.103&user=Jo | "Paper Kites (2021)"; notice: "Paper Kites is kept forever on Jo's list." | Done: says the title is kept forever |
| Button "Remove" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/103?did=removed&title=m.103&user=Jo | "Paper Kites (2021)"; notice: "Paper Kites is off Jo's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/103?did=added&title=m.103&user=James | "Paper Kites (2021)"; notice: "Paper Kites is on James's list." | Done: says the title is on the list |
| Button "Show the releases" (Releases) | GET /ui/title/m/103 (releases) | 200 | /ui/title/m/103?releases=1#releases | "Paper Kites (2021)" | Done: shows the releases found |

## title-not-found

In the `household` scenario, signed in as the admin: 13 controls, 4 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep forever" (On your list since {date}, added here.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/104?did=kept&title=m.104 | "Lost Signal (2003)"; notice: "Lost Signal is kept forever." | Done: says the title is kept forever |
| Button "Remove" (On your list since {date}, added here.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/104?did=removed&title=m.104 | "Lost Signal (2003)"; notice: "Lost Signal is off your list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/104?did=added&title=m.104&user=James | "Lost Signal (2003)"; notice: "Lost Signal is on James's list." | Done: says the title is on the list |
| Button "Show the releases" (Releases) | GET /ui/title/m/104 (releases) | 200 | /ui/title/m/104?releases=1#releases | "Lost Signal (2003)" | Done: shows the releases found |

## title-cannot-fetch

In the `household` scenario, signed in as the admin: 15 controls, 6 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep forever" (On your list since {date}, added here.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/206?did=kept&title=s.206 | "Far Meadow (2019)"; notice: "Far Meadow is kept forever." | Done: says the title is kept forever |
| Button "Remove" (On your list since {date}, added here.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/206?did=removed&title=s.206 | "Far Meadow (2019)"; notice: "Far Meadow is off your list." | Done: says the title is off the list |
| Button "Keep forever" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/206?did=kept&title=s.206&user=Jo | "Far Meadow (2019)"; notice: "Far Meadow is kept forever on Jo's list." | Done: says the title is kept forever |
| Button "Remove" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/206?did=removed&title=s.206&user=Jo | "Far Meadow (2019)"; notice: "Far Meadow is off Jo's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/s/206?did=added&title=s.206&user=James | "Far Meadow (2019)"; notice: "Far Meadow is on James's list." | Done: says the title is on the list |
| Button "Show the releases" (Releases) | GET /ui/title/s/206 (releases, season, episode) | 200 | /ui/title/s/206?releases=1&season=1&episode=1#releases | "Far Meadow (2019)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-kept

In the `household` scenario, signed in as the admin: 14 controls, 5 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Stop keeping" (On your list since {date}, added here.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/105?did=unkept&title=m.105 | "Evergreen (2012)"; notice: "Evergreen is no longer kept forever." | Done: says the title is no longer kept forever |
| Button "Remove" (On your list since {date}, added here.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/105?did=removed&title=m.105 | "Evergreen (2012)"; notice: "Evergreen is off your list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/105?did=added&title=m.105&user=James | "Evergreen (2012)"; notice: "Evergreen is on James's list." | Done: says the title is on the list |
| Link "Film · 1080p BluRay · added directly" (Film · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Evergreen.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/105 (releases) | 200 | /ui/title/m/105?releases=1#releases | "Evergreen (2012)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-in-a-set

In the `household` scenario, signed in as the admin: 13 controls, 4 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/m/116?did=added&title=m.116 | "Return to the Lighthouse (2003)"; notice: "Return to the Lighthouse is on your list." | Done: says the title is on the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/116?did=added&title=m.116&user=James | "Return to the Lighthouse (2003)"; notice: "Return to the Lighthouse is on James's list." | Done: says the title is on the list |
| Link "Film · 1080p BluRay · part of a set of 3 films · came with The Lighthouse Keeper" (Film · 1080p BluRay · part of a set of 3 films · came with…) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Lighthouse.Trilogy.1080p.BluRay.x264" | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/116 (releases) | 200 | /ui/title/m/116?releases=1#releases | "Return to the Lighthouse (2003)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-unsplit-set

In the `household` scenario, signed in as the admin: 13 controls, 4 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/m/118?did=added&title=m.118 | "Tidal Shift (2010)"; notice: "Tidal Shift is on your list." | Done: says the title is on the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/118?did=added&title=m.118&user=James | "Tidal Shift (2010)"; notice: "Tidal Shift is on James's list." | Done: says the title is on the list |
| Link "Film · 1080p BluRay · added directly" (Film · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Tidal.Shift.1080p.BluRay.x264" | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/118 (releases) | 200 | /ui/title/m/118?releases=1#releases | "Tidal Shift (2010)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-long-name

In the `household` scenario, signed in as the admin: 15 controls, 6 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/m/107?did=added&title=m.107 | "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives (2017)"; notice: "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives is on your list." | Done: says the title is on the list |
| Button "Keep forever" (On James's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/107?did=kept&title=m.107&user=James | "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives (2017)"; notice: "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives is kept forever on James's list." | Done: says the title is kept forever |
| Button "Remove" (On James's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/107?did=removed&title=m.107&user=James | "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives (2017)"; notice: "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives is off James's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/107?did=added&title=m.107&user=Jo | "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives (2017)"; notice: "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives is on Jo's list." | Done: says the title is on the list |
| Link "Film · 1080p BluRay · added directly" (Film · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "The.Extraordinarily.Long.and.Winding.Chronicle.of.the.Family.Who.Recorded.Every.Single.Evening.of.Their.Lives.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/107 (releases) | 200 | /ui/title/m/107?releases=1#releases | "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives (2017)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-no-poster

In the `household` scenario, signed in as the admin: 15 controls, 6 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/m/108?did=added&title=m.108 | "Small Hours (2020)"; notice: "Small Hours is on your list." | Done: says the title is on the list |
| Button "Keep forever" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/108?did=kept&title=m.108&user=Jo | "Small Hours (2020)"; notice: "Small Hours is kept forever on Jo's list." | Done: says the title is kept forever |
| Button "Remove" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/108?did=removed&title=m.108&user=Jo | "Small Hours (2020)"; notice: "Small Hours is off Jo's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/108?did=added&title=m.108&user=James | "Small Hours (2020)"; notice: "Small Hours is on James's list." | Done: says the title is on the list |
| Link "Film · 1080p BluRay · added directly" (Film · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Small.Hours.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/108 (releases) | 200 | /ui/title/m/108?releases=1#releases | "Small Hours (2020)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-broken-poster

In the `household` scenario, signed in as the admin: 14 controls, 5 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep forever" (On your list since {date}, added here.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/109?did=kept&title=m.109 | "Static (2018)"; notice: "Static is kept forever." | Done: says the title is kept forever |
| Button "Remove" (On your list since {date}, added here.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/109?did=removed&title=m.109 | "Static (2018)"; notice: "Static is off your list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/109?did=added&title=m.109&user=James | "Static (2018)"; notice: "Static is on James's list." | Done: says the title is on the list |
| Link "Film · 1080p BluRay · added directly" (Film · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Static.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/109 (releases) | 200 | /ui/title/m/109?releases=1#releases | "Static (2018)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-ended

In the `household` scenario, signed in as the admin: 14 controls, 5 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep forever" (On your list since {date}, added when DMM was set up.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/201?did=kept&title=s.201 | "Harbour Lights (2014)"; notice: "Harbour Lights is kept forever." | Done: says the title is kept forever |
| Button "Remove" (On your list since {date}, added when DMM was set up.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/201?did=removed&title=s.201 | "Harbour Lights (2014)"; notice: "Harbour Lights is off your list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/s/201?did=added&title=s.201&user=James | "Harbour Lights (2014)"; notice: "Harbour Lights is on James's list." | Done: says the title is on the list |
| Link "10 episodes, seasons 1 to 2 · 1080p BluRay · added directly" (10 episodes, seasons 1 to 2 · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Harbour.Lights.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/s/201 (releases, season, episode) | 200 | /ui/title/s/201?releases=1&season=2&episode=1#releases | "Harbour Lights (2014)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-under-way

In the `household` scenario, signed in as the admin: 16 controls, 7 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep forever" (On your list since {date}, added here.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/202?did=kept&title=s.202 | "Slow Rivers (2022)"; notice: "Slow Rivers is kept forever." | Done: says the title is kept forever |
| Button "Remove" (On your list since {date}, added here.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/202?did=removed&title=s.202 | "Slow Rivers (2022)"; notice: "Slow Rivers is off your list." | Done: says the title is off the list |
| Button "Stop keeping" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/202?did=unkept&title=s.202&user=Jo | "Slow Rivers (2022)"; notice: "Slow Rivers is no longer kept forever on Jo's list." | Done: says the title is no longer kept forever |
| Button "Remove" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/202?did=removed&title=s.202&user=Jo | "Slow Rivers (2022)"; notice: "Slow Rivers is off Jo's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/s/202?did=added&title=s.202&user=James | "Slow Rivers (2022)"; notice: "Slow Rivers is on James's list." | Done: says the title is on the list |
| Link "12 episodes, seasons 1 to 2 · 1080p BluRay · added directly" (12 episodes, seasons 1 to 2 · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Slow.Rivers.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/s/202 (releases, season, episode) | 200 | /ui/title/s/202?releases=1&season=2&episode=1#releases | "Slow Rivers (2022)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-season-coming

In the `household` scenario, signed in as the admin: 16 controls, 7 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/s/203?did=added&title=s.203 | "Winter Line (2023)"; notice: "Winter Line is on your list." | Done: says the title is on the list |
| Button "Keep forever" (On James's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/203?did=kept&title=s.203&user=James | "Winter Line (2023)"; notice: "Winter Line is kept forever on James's list." | Done: says the title is kept forever |
| Button "Remove" (On James's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/203?did=removed&title=s.203&user=James | "Winter Line (2023)"; notice: "Winter Line is off James's list." | Done: says the title is off the list |
| Button "Keep forever" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/203?did=kept&title=s.203&user=Jo | "Winter Line (2023)"; notice: "Winter Line is kept forever on Jo's list." | Done: says the title is kept forever |
| Button "Remove" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/203?did=removed&title=s.203&user=Jo | "Winter Line (2023)"; notice: "Winter Line is off Jo's list." | Done: says the title is off the list |
| Link "8 episodes, season 1 · 1080p BluRay · added directly" (8 episodes, season 1 · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Winter.Line.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/s/203 (releases, season, episode) | 200 | /ui/title/s/203?releases=1&season=1&episode=1#releases | "Winter Line (2023)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-fetching

In the `household` scenario, signed in as the admin: 14 controls, 5 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep forever" (On your list since {date}, added here.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/204?did=kept&title=s.204 | "Deep Field (2025)"; notice: "Deep Field is kept forever." | Done: says the title is kept forever |
| Button "Remove" (On your list since {date}, added here.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/204?did=removed&title=s.204 | "Deep Field (2025)"; notice: "Deep Field is off your list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/s/204?did=added&title=s.204&user=James | "Deep Field (2025)"; notice: "Deep Field is on James's list." | Done: says the title is on the list |
| Link "1 episode, season 1 · 1080p BluRay · being fetched (42%)" (1 episode, season 1 · 1080p BluRay · being fetched (42%)) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "A copy"; refusal: "DMM is still checking this copy. It can be changed once the check is done." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/s/204 (releases, season, episode) | 200 | /ui/title/s/204?releases=1&season=1&episode=1#releases | "Deep Field (2025)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-up-to-date

In the `household` scenario, signed in as the admin: 14 controls, 5 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep forever" (On your list since {date}, added here.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/205?did=kept&title=s.205 | "Tidewater (2024)"; notice: "Tidewater is kept forever." | Done: says the title is kept forever |
| Button "Remove" (On your list since {date}, added here.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/205?did=removed&title=s.205 | "Tidewater (2024)"; notice: "Tidewater is off your list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/s/205?did=added&title=s.205&user=James | "Tidewater (2024)"; notice: "Tidewater is on James's list." | Done: says the title is on the list |
| Link "9 episodes, seasons 1 to 2 · 1080p BluRay · added directly" (9 episodes, seasons 1 to 2 · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Tidewater.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/s/205 (releases, season, episode) | 200 | /ui/title/s/205?releases=1&season=2&episode=1#releases | "Tidewater (2024)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-partway

In the `household` scenario, signed in as the admin: 14 controls, 5 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep forever" (On your list since {date}, added here.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/110?did=kept&title=m.110 | "Night Ferry (2015)"; notice: "Night Ferry is kept forever." | Done: says the title is kept forever |
| Button "Remove" (On your list since {date}, added here.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/110?did=removed&title=m.110 | "Night Ferry (2015)"; notice: "Night Ferry is off your list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/110?did=added&title=m.110&user=James | "Night Ferry (2015)"; notice: "Night Ferry is on James's list." | Done: says the title is on the list |
| Link "Film · 1080p BluRay · added directly" (Film · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Night.Ferry.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/110 (releases) | 200 | /ui/title/m/110?releases=1#releases | "Night Ferry (2015)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-search-only

In the `household` scenario, signed in as the admin: 13 controls, 4 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "Harbour Collection" | GET /ui/collection/9001 | 200 | /ui/collection/9001 | "Harbour Collection" | Done: shows the page it names |
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/m/301?did=added&title=m.301 | "Harbour Master (2018)"; notice: "Harbour Master is on your list." | Done: says the title is on the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/301?did=added&title=m.301&user=James | "Harbour Master (2018)"; notice: "Harbour Master is on James's list." | Done: says the title is on the list |
| Button "Show the releases" (Releases) | GET /ui/title/m/301 (releases) | 200 | /ui/title/m/301?releases=1#releases | "Harbour Master (2018)" | Done: shows the releases found |

## title-unfinished

In the `household` scenario, signed in as the admin: 15 controls, 6 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/m/119?did=added&title=m.119 | "Zero Meridian (2014)"; notice: "Zero Meridian is on your list." | Done: says the title is on the list |
| Button "Keep forever" (On James's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/119?did=kept&title=m.119&user=James | "Zero Meridian (2014)"; notice: "Zero Meridian is kept forever on James's list." | Done: says the title is kept forever |
| Button "Remove" (On James's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/119?did=removed&title=m.119&user=James | "Zero Meridian (2014)"; notice: "Zero Meridian is off James's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/119?did=added&title=m.119&user=Jo | "Zero Meridian (2014)"; notice: "Zero Meridian is on Jo's list." | Done: says the title is on the list |
| Link "Film · 1080p BluRay · being fetched (63%)" (Film · 1080p BluRay · being fetched (63%)) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Zero.Meridian.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/119 (releases) | 200 | /ui/title/m/119?releases=1#releases | "Zero Meridian (2014)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-missing-episodes

In the `household` scenario, signed in as the admin: 17 controls, 8 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/s/207?did=added&title=s.207 | "Zodiac Coast (2024)"; notice: "Zodiac Coast is on your list." | Done: says the title is on the list |
| Button "Keep forever" (On James's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/207?did=kept&title=s.207&user=James | "Zodiac Coast (2024)"; notice: "Zodiac Coast is kept forever on James's list." | Done: says the title is kept forever |
| Button "Remove" (On James's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/207?did=removed&title=s.207&user=James | "Zodiac Coast (2024)"; notice: "Zodiac Coast is off James's list." | Done: says the title is off the list |
| Button "Keep forever" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/207?did=kept&title=s.207&user=Jo | "Zodiac Coast (2024)"; notice: "Zodiac Coast is kept forever on Jo's list." | Done: says the title is kept forever |
| Button "Remove" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/207?did=removed&title=s.207&user=Jo | "Zodiac Coast (2024)"; notice: "Zodiac Coast is off Jo's list." | Done: says the title is off the list |
| Link "6 episodes, season 1 · 1080p BluRay · added directly" (6 episodes, season 1 · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Zodiac.Coast.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Link "1 episode, season 2 · 1080p BluRay · being fetched" (1 episode, season 2 · 1080p BluRay · being fetched) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "A copy"; refusal: "DMM is still checking this copy. It can be changed once the check is done." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/s/207 (releases, season, episode) | 200 | /ui/title/s/207?releases=1&season=2&episode=2#releases | "Zodiac Coast (2024)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-missing-cannot-fetch

In the `household` scenario, signed in as the admin: 15 controls, 6 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/s/208?did=added&title=s.208 | "Zone Seven (2024)"; notice: "Zone Seven is on your list." | Done: says the title is on the list |
| Button "Keep forever" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/208?did=kept&title=s.208&user=Jo | "Zone Seven (2024)"; notice: "Zone Seven is kept forever on Jo's list." | Done: says the title is kept forever |
| Button "Remove" (On Jo's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/208?did=removed&title=s.208&user=Jo | "Zone Seven (2024)"; notice: "Zone Seven is off Jo's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/s/208?did=added&title=s.208&user=James | "Zone Seven (2024)"; notice: "Zone Seven is on James's list." | Done: says the title is on the list |
| Link "6 episodes, season 1 · 1080p BluRay · added directly" (6 episodes, season 1 · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Zone.Seven.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/s/208 (releases, season, episode) | 200 | /ui/title/s/208?releases=1&season=1&episode=1#releases | "Zone Seven (2024)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## title-missing-fetching

In the `household` scenario, signed in as the admin: 16 controls, 7 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/s/209?did=added&title=s.209 | "Zuma Point (2024)"; notice: "Zuma Point is on your list." | Done: says the title is on the list |
| Button "Stop keeping" (On James's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/209?did=unkept&title=s.209&user=James | "Zuma Point (2024)"; notice: "Zuma Point is no longer kept forever on James's list." | Done: says the title is no longer kept forever |
| Button "Remove" (On James's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/209?did=removed&title=s.209&user=James | "Zuma Point (2024)"; notice: "Zuma Point is off James's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/s/209?did=added&title=s.209&user=Jo | "Zuma Point (2024)"; notice: "Zuma Point is on Jo's list." | Done: says the title is on the list |
| Link "6 episodes, season 1 · 1080p BluRay · added directly" (6 episodes, season 1 · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Zuma.Point.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Link "1 episode, season 2 · 1080p BluRay · being fetched" (1 episode, season 2 · 1080p BluRay · being fetched) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "A copy"; refusal: "DMM is still checking this copy. It can be changed once the check is done." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/s/209 (releases, season, episode) | 200 | /ui/title/s/209?releases=1&season=2&episode=1#releases | "Zuma Point (2024)"; refusal: "TMDB gave no answer, so DMM could not search. Try again." | Refused (shows the releases found) |

## copy-unmatched

In the `household` scenario, signed in as the admin: 11 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "Mark as bad" | GET /ui/copy/{id}/bad | 200 | /ui/copy/{id}/bad | "Mark as bad" | Done: shows the page it names |
| Link "Change" (/Holiday.Video.2019.mkv 900 MB Shown as: not a film or an…) | GET /ui/copy/{id}/change?file=0 | 200 | /ui/copy/{id}/change?file=0 | "Change what this file is" | Done: shows the page it names |

## copy-corrected

In the `household` scenario, signed in as the admin: 16 controls, 7 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "Mark as bad" | GET /ui/copy/{id}/bad | 200 | /ui/copy/{id}/bad | "Mark as bad" | Done: shows the page it names |
| Link "Change" (The Quiet Harbour (2019), a film) | GET /ui/copy/{id}/change?title=m.101 | 200 | /ui/copy/{id}/change?title=m.101 | "Change The Quiet Harbour (2019)" | Done: shows the page it names |
| Link "Not a film or an episode" (The Quiet Harbour (2019), a film) | GET /ui/copy/{id}/change?title=m.101&to=none | 200 | /ui/copy/{id}/change?title=m.101&to=none | "Change The Quiet Harbour (2019)" | Done: shows the page it names |
| Link "Change" (/The.Quiet.Harbour.1080p.BluRay.x264.mkv 8 GB Shown as: the…) | GET /ui/copy/{id}/change?file=0 | 200 | /ui/copy/{id}/change?file=0 | "Change what this file is" | Done: shows the page it names |
| Link "Not a film or an episode" (/The.Quiet.Harbour.1080p.BluRay.x264.mkv 8 GB Shown as: the…) | GET /ui/copy/{id}/change?file=0&to=none | 200 | /ui/copy/{id}/change?file=0&to=none | "Change what this file is" | Done: shows the page it names |
| Link "Change" (/The.Quiet.Harbour.Director.Commentary.mkv 400 MB Shown as…) | GET /ui/copy/{id}/change?file=1 | 200 | /ui/copy/{id}/change?file=1 | "Change what this file is" | Done: shows the page it names |
| Link "Remove this correction" (/The.Quiet.Harbour.Director.Commentary.mkv 400 MB Shown as…) | GET /ui/copy/{id}/undo?file=1 | 200 | /ui/copy/{id}/undo?file=1 | "Remove a correction" | Done: shows the page it names |

## copy-change-search

In the `household` scenario, signed in as the admin: 15 controls, 6 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Search" (Search for the film or show it really is) | GET /ui/copy/{id}/change (file, q) | 200 | /ui/copy/{id}/change?file=0&q=harbour | "Change what this file is" | Done: shows the titles found to choose from |
| Link "Harbour Lights (2014) · Show" (Harbour Lights (2014) · Show) | GET /ui/copy/{id}/change?file=0&to=s.201 | 200 | /ui/copy/{id}/change?file=0&to=s.201 | "Change what this file is" | Done: shows the page it names |
| Link "Harbour Master (2018) · Film" (Harbour Master (2018) · Film) | GET /ui/copy/{id}/change?file=0&to=m.301 | 200 | /ui/copy/{id}/change?file=0&to=m.301 | "Change what this file is" | Done: shows the page it names |
| Link "A Harbour in Winter (2020) · Show" (A Harbour in Winter (2020) · Show) | GET /ui/copy/{id}/change?file=0&to=s.302 | 200 | /ui/copy/{id}/change?file=0&to=s.302 | "Change what this file is" | Done: shows the page it names |
| Link "Harbour of Glass (1998) · Film" (Harbour of Glass (1998) · Film) | GET /ui/copy/{id}/change?file=0&to=m.303 | 200 | /ui/copy/{id}/change?file=0&to=m.303 | "Change what this file is" | Done: shows the page it names |
| Link "Back to the copy" | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "The.Quiet.Harbour.1080p.BluRay.x264" | Done: shows the page it names |

## copy-change-episode

In the `household` scenario, signed in as the admin: 11 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Next" | GET /ui/copy/{id}/change (file, to, season, episode, last); typed: season, episode | 200 | /ui/copy/{id}/change?file=0&to=s.302&season=…&episode=…&last= | "Change what this file is" | Done: says what the change does |
| Link "Back to the copy" | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "The.Quiet.Harbour.1080p.BluRay.x264" | Done: shows the page it names |

## copy-change-confirm

In the `household` scenario, signed in as the admin: 11 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Change it" | POST /ui/copy/{id}/change (file, to, drawn) | 303, 200 | /ui/copy/{id}?did=changed&file=0 | "The.Quiet.Harbour.1080p.BluRay.x264"; notice: "Changed: The.Quiet.Harbour.1080p.BluRay.x264.mkv is now the film Harbour Master (2018)." | Done: says what the file or the title now is |
| Link "Back to the copy" | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "The.Quiet.Harbour.1080p.BluRay.x264" | Done: shows the page it names |

## copy-undo-confirm

In the `household` scenario, signed in as the admin: 11 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Remove the correction" | POST /ui/copy/{id}/undo (file, drawn) | 303, 200 | /ui/copy/{id}?did=undone&file=1 | "The.Quiet.Harbour.1080p.BluRay.x264"; notice: "Correction removed: The.Quiet.Harbour.Director.Commentary.mkv is a file beside The Quiet Harbour (2019) again." | Done: says what the file is again |
| Link "Back to the copy" | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "The.Quiet.Harbour.1080p.BluRay.x264" | Done: shows the page it names |

## copy-pack

In the `household` scenario, signed in as the admin: 28 controls, 19 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "Mark as bad" | GET /ui/copy/{id}/bad | 200 | /ui/copy/{id}/bad | "Mark as bad" | Done: shows the page it names |
| Link "Change" (Zynd Valley (2019), a show) | GET /ui/copy/{id}/change?title=s.212 | 200 | /ui/copy/{id}/change?title=s.212 | "Change Zynd Valley (2019)" | Done: shows the page it names |
| Link "Not a film or an episode" (Zynd Valley (2019), a show) | GET /ui/copy/{id}/change?title=s.212&to=none | 200 | /ui/copy/{id}/change?title=s.212&to=none | "Change Zynd Valley (2019)" | Done: shows the page it names |
| Link "Change" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E01.1080p.…) | GET /ui/copy/{id}/change?file=0 | 200 | /ui/copy/{id}/change?file=0 | "Change what this file is" | Done: shows the page it names |
| Link "Not a film or an episode" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E01.1080p.…) | GET /ui/copy/{id}/change?file=0&to=none | 200 | /ui/copy/{id}/change?file=0&to=none | "Change what this file is" | Done: shows the page it names |
| Link "Mark this episode as bad: S01E01" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E01.1080p.…) | GET /ui/copy/{id}/bad?file=0 | 200 | /ui/copy/{id}/bad?file=0 | "Mark this episode as bad" | Done: shows the page it names |
| Link "Change" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E02.1080p.…) | GET /ui/copy/{id}/change?file=1 | 200 | /ui/copy/{id}/change?file=1 | "Change what this file is" | Done: shows the page it names |
| Link "Not a film or an episode" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E02.1080p.…) | GET /ui/copy/{id}/change?file=1&to=none | 200 | /ui/copy/{id}/change?file=1&to=none | "Change what this file is" | Done: shows the page it names |
| Link "Keep this file anyway: S01E03" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E03.1080p.…) | GET /ui/copy/{id}/keep?file=2 | 200 | /ui/copy/{id}/keep?file=2 | "Keep this file anyway" | Done: shows the page it names |
| Link "Change" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E03.1080p.…) | GET /ui/copy/{id}/change?file=2 | 200 | /ui/copy/{id}/change?file=2 | "Change what this file is" | Done: shows the page it names |
| Link "Not a film or an episode" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E03.1080p.…) | GET /ui/copy/{id}/change?file=2&to=none | 200 | /ui/copy/{id}/change?file=2&to=none | "Change what this file is" | Done: shows the page it names |
| Link "Mark this episode as bad: S01E03" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E03.1080p.…) | GET /ui/copy/{id}/bad?file=2 | 200 | /ui/copy/{id}/bad?file=2 | "Mark this episode as bad" | Done: shows the page it names |
| Link "Change" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E04.1080p.…) | GET /ui/copy/{id}/change?file=3 | 200 | /ui/copy/{id}/change?file=3 | "Change what this file is" | Done: shows the page it names |
| Link "Not a film or an episode" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E04.1080p.…) | GET /ui/copy/{id}/change?file=3&to=none | 200 | /ui/copy/{id}/change?file=3&to=none | "Change what this file is" | Done: shows the page it names |
| Link "Mark this episode as bad: S01E04" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E04.1080p.…) | GET /ui/copy/{id}/bad?file=3 | 200 | /ui/copy/{id}/bad?file=3 | "Mark this episode as bad" | Done: shows the page it names |
| Link "Stop keeping it: S01E05" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E05.1080p.…) | GET /ui/copy/{id}/unkeep?file=4 | 200 | /ui/copy/{id}/unkeep?file=4 | "Stop keeping it" | Done: shows the page it names |
| Link "Change" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E05.1080p.…) | GET /ui/copy/{id}/change?file=4 | 200 | /ui/copy/{id}/change?file=4 | "Change what this file is" | Done: shows the page it names |
| Link "Not a film or an episode" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E05.1080p.…) | GET /ui/copy/{id}/change?file=4&to=none | 200 | /ui/copy/{id}/change?file=4&to=none | "Change what this file is" | Done: shows the page it names |
| Link "Mark this episode as bad: S01E05" (/Zynd.Valley.S01.1080p.BluRay.x264/Zynd.Valley.S01E05.1080p.…) | GET /ui/copy/{id}/bad?file=4 | 200 | /ui/copy/{id}/bad?file=4 | "Mark this episode as bad" | Done: shows the page it names |

## copy-bad-form

In the `household` scenario, signed in as the admin: 11 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Mark as bad" | POST /ui/copy/{id}/bad (file, reason); chose: reason | 303, 200 | /ui/copy/{id}?did=bad&file=2 | "Zynd.Valley.S01.1080p.BluRay.x264"; notice: "S01E03 marked as bad. DMM fetches a replacement and keeps this copy until one passes its checks." | Done: says the copy is marked as bad and what DMM does next |
| Link "Back to the copy" | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Zynd.Valley.S01.1080p.BluRay.x264" | Done: shows the page it names |

## copy-keep

In the `household` scenario, signed in as the admin: 11 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep it" | POST /ui/copy/{id}/keep (file, path) | 303, 200 | /ui/copy/{id}?did=kept&file=2 | "Zynd.Valley.S01.1080p.BluRay.x264"; notice: "Kept." | Done: says the file is kept |
| Link "Back to the copy" | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Zynd.Valley.S01.1080p.BluRay.x264" | Done: shows the page it names |

## copy-unkeep

In the `household` scenario, signed in as the admin: 11 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Stop keeping it" | POST /ui/copy/{id}/unkeep (file, path) | 303, 200 | /ui/copy/{id}?did=unkept&file=4 | "Zynd.Valley.S01.1080p.BluRay.x264"; notice: "No longer kept." | Done: says the file is no longer kept |
| Link "Back to the copy" | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Zynd.Valley.S01.1080p.BluRay.x264" | Done: shows the page it names |

## copy-marked-bad

In the `household` scenario, signed in as the admin: 13 controls, 4 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "Change" (Zyl Moor (2017), a film) | GET /ui/copy/{id}/change?title=m.123 | 200 | /ui/copy/{id}/change?title=m.123 | "Change Zyl Moor (2017)" | Done: shows the page it names |
| Link "Not a film or an episode" (Zyl Moor (2017), a film) | GET /ui/copy/{id}/change?title=m.123&to=none | 200 | /ui/copy/{id}/change?title=m.123&to=none | "Change Zyl Moor (2017)" | Done: shows the page it names |
| Link "Change" (/Zyl.Moor.2017.1080p.WEB-DL.x264.mkv 6 GB Shown as: the film…) | GET /ui/copy/{id}/change?file=0 | 200 | /ui/copy/{id}/change?file=0 | "Change what this file is" | Done: shows the page it names |
| Link "Not a film or an episode" (/Zyl.Moor.2017.1080p.WEB-DL.x264.mkv 6 GB Shown as: the film…) | GET /ui/copy/{id}/change?file=0&to=none | 200 | /ui/copy/{id}/change?file=0&to=none | "Change what this file is" | Done: shows the page it names |

## title-releases

In the `household` scenario, signed in as the admin: 33 controls, 24 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/m/121?did=added&title=m.121 | "Zwart Hall (2015)"; notice: "Zwart Hall is on your list." | Done: says the title is on the list |
| Button "Keep forever" (On James's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/121?did=kept&title=m.121&user=James | "Zwart Hall (2015)"; notice: "Zwart Hall is kept forever on James's list." | Done: says the title is kept forever |
| Button "Remove" (On James's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/121?did=removed&title=m.121&user=James | "Zwart Hall (2015)"; notice: "Zwart Hall is off James's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/121?did=added&title=m.121&user=Jo | "Zwart Hall (2015)"; notice: "Zwart Hall is on Jo's list." | Done: says the title is on the list |
| Link "Film · 1080p BluRay · added directly" (Film · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Zwart.Hall.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/121 (releases) | 200 | /ui/title/m/121?releases=2#releases | "Zwart Hall (2015)" | Done: shows the releases found |
| Button "How it scored" (Zwart.Hall.2015.1080p.BluRay.x265.HDR 1080p · BluRay · HEVC…) | nothing |  | /ui/title/m/121?releases=1 | "Zwart Hall (2015)" | Done (no check: what it should lead to is not known) |
| Button "Pick this release" (Zwart.Hall.2015.1080p.BluRay.x265.HDR 1080p · BluRay · HEVC…) | POST /ui/title/m/121/pick (hash, holds, passed) | 303, 200 | /ui/title/m/121?did=picked | "Zwart Hall (2015)"; notice: "DMM fetches the release you picked. This page says how far it has got." | Done: says DMM fetches the release picked |
| Button "Never fetch this" (Zwart.Hall.2015.1080p.BluRay.x265.HDR 1080p · BluRay · HEVC…) | POST /ui/title/m/121/never (hash, name) | 303, 200 | /ui/title/m/121?did=never&hash={id}{id}00000002 | "Zwart Hall (2015)"; notice: "DMM never fetches that release again." | Done: says DMM never fetches the release again |
| Button "How it scored" (Zwart.Hall.2015.1080p.BluRay.x264 1080p · BluRay · H.264 · 8…) | nothing |  | /ui/title/m/121?releases=1 | "Zwart Hall (2015)" | Done (no check: what it should lead to is not known) |
| Button "Pick this release" (Zwart.Hall.2015.1080p.BluRay.x264 1080p · BluRay · H.264 · 8…) | POST /ui/title/m/121/pick (hash, holds, passed) | 303, 200 | /ui/title/m/121?did=picked | "Zwart Hall (2015)"; notice: "DMM fetches the release you picked. This page says how far it has got." | Done: says DMM fetches the release picked |
| Button "Never fetch this" (Zwart.Hall.2015.1080p.BluRay.x264 1080p · BluRay · H.264 · 8…) | POST /ui/title/m/121/never (hash, name) | 303, 200 | /ui/title/m/121?did=never&hash={id}{id}00000000 | "Zwart Hall (2015)"; notice: "DMM never fetches that release again. DMM fetches a replacement and keeps this copy until one passes its checks." | Done: says DMM never fetches the release again |
| Button "How it scored" (Zwart.Hall.2015.1080p.WEB.x264 1080p · WEB · H.264 · 3 GB…) | nothing |  | /ui/title/m/121?releases=1 | "Zwart Hall (2015)" | Done (no check: what it should lead to is not known) |
| Button "Allow again" (Zwart.Hall.2015.1080p.WEB.x264 1080p · WEB · H.264 · 3 GB…) | POST /ui/title/m/121/allow (hash, scope) | 303, 200 | /ui/title/m/121?did=allowed&hash={id}{id}00000003&scope=all | "Zwart Hall (2015)"; notice: "DMM may fetch that release again." | Done: says DMM may fetch the release again |
| Button "How it scored" (Zwart.Hall.2015.1080p.WEB-DL.x265 1080p · WEB · HEVC · 4.2…) | nothing |  | /ui/title/m/121?releases=1 | "Zwart Hall (2015)" | Done (no check: what it should lead to is not known) |
| Button "Pick this release" (Zwart.Hall.2015.1080p.WEB-DL.x265 1080p · WEB · HEVC · 4.2…) | POST /ui/title/m/121/pick (hash, holds, passed) | 303, 200 | /ui/title/m/121?did=picked | "Zwart Hall (2015)"; notice: "DMM fetches the release you picked. This page says how far it has got." | Done: says DMM fetches the release picked |
| Button "Never fetch this" (Zwart.Hall.2015.1080p.WEB-DL.x265 1080p · WEB · HEVC · 4.2…) | POST /ui/title/m/121/never (hash, name) | 303, 200 | /ui/title/m/121?did=never&hash={id}{id}00000001 | "Zwart Hall (2015)"; notice: "DMM never fetches that release again." | Done: says DMM never fetches the release again |
| Button "How it scored" (Zwart.Hall.2015.2160p.REMUX.HEVC 2160p · Remux · HEVC · 58…) | nothing |  | /ui/title/m/121?releases=1 | "Zwart Hall (2015)" | Done (no check: what it should lead to is not known) |
| Button "Pick anyway" (Zwart.Hall.2015.2160p.REMUX.HEVC 2160p · Remux · HEVC · 58…) | POST /ui/title/m/121/pick (hash, holds, passed) | 303, 200 | /ui/title/m/121?did=picked | "Zwart Hall (2015)"; notice: "DMM fetches the release you picked. This page says how far it has got." | Done: says DMM fetches the release picked |
| Button "Never fetch this" (Zwart.Hall.2015.2160p.REMUX.HEVC 2160p · Remux · HEVC · 58…) | POST /ui/title/m/121/never (hash, name) | 303, 200 | /ui/title/m/121?did=never&hash={id}{id}00000005 | "Zwart Hall (2015)"; notice: "DMM never fetches that release again." | Done: says DMM never fetches the release again |
| Button "How it scored" (Zwart.Hall.2015.1080p.WEB-DL.DV.x265 1080p · WEB · HEVC ·…) | nothing |  | /ui/title/m/121?releases=1 | "Zwart Hall (2015)" | Done (no check: what it should lead to is not known) |
| Button "Pick anyway" (Zwart.Hall.2015.1080p.WEB-DL.DV.x265 1080p · WEB · HEVC ·…) | POST /ui/title/m/121/pick (hash, holds, passed) | 303, 200 | /ui/title/m/121?did=picked | "Zwart Hall (2015)"; notice: "DMM fetches the release you picked. This page says how far it has got." | Done: says DMM fetches the release picked |
| Button "Never fetch this" (Zwart.Hall.2015.1080p.WEB-DL.DV.x265 1080p · WEB · HEVC ·…) | POST /ui/title/m/121/never (hash, name) | 303, 200 | /ui/title/m/121?did=never&hash={id}{id}0000000a | "Zwart Hall (2015)"; notice: "DMM never fetches that release again." | Done: says DMM never fetches the release again |
| Button "Allow again" (Zwart.Hall.2015.1080p.WEB.x264 Poor picture, by Alex on…) | POST /ui/title/m/121/allow (hash, scope) | 303, 200 | /ui/title/m/121?did=allowed&hash={id}{id}00000003&scope=all | "Zwart Hall (2015)"; notice: "DMM may fetch that release again." | Done: says DMM may fetch the release again |

## title-releases-show

In the `household` scenario, signed in as the admin: 22 controls, 13 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/s/211?did=added&title=s.211 | "Zwin Estuary (2020)"; notice: "Zwin Estuary is on your list." | Done: says the title is on the list |
| Button "Keep forever" (On James's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/211?did=kept&title=s.211&user=James | "Zwin Estuary (2020)"; notice: "Zwin Estuary is kept forever on James's list." | Done: says the title is kept forever |
| Button "Remove" (On James's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/211?did=removed&title=s.211&user=James | "Zwin Estuary (2020)"; notice: "Zwin Estuary is off James's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/s/211?did=added&title=s.211&user=Jo | "Zwin Estuary (2020)"; notice: "Zwin Estuary is on Jo's list." | Done: says the title is on the list |
| Button "Show the releases" (Releases) | GET /ui/title/s/211 (releases, season, episode) | 200 | /ui/title/s/211?releases=2&season=1&episode=2#releases | "Zwin Estuary (2020)" | Done: shows the releases found |
| Button "How it scored" (Zwin.Estuary.S01-S03.1080p.BluRay.x265 Seasons 1 to 3 ·…) | nothing |  | /ui/title/s/211?releases=1&season=1&episode=2 | "Zwin Estuary (2020)" | Done (no check: what it should lead to is not known) |
| Button "Never fetch this" (Zwin.Estuary.S01-S03.1080p.BluRay.x265 Seasons 1 to 3 ·…) | POST /ui/title/s/211/never (hash, name, season, episode) | 303, 200 | /ui/title/s/211?did=never&hash={id}{id}00000008&season=1&episode=2 | "Zwin Estuary (2020)"; notice: "DMM never fetches that release again." | Done: says DMM never fetches the release again |
| Button "How it scored" (Zwin.Estuary.S01.1080p.BluRay.x265 Season 1, all 6 episodes…) | nothing |  | /ui/title/s/211?releases=1&season=1&episode=2 | "Zwin Estuary (2020)" | Done (no check: what it should lead to is not known) |
| Button "Pick this release" (Zwin.Estuary.S01.1080p.BluRay.x265 Season 1, all 6 episodes…) | POST /ui/title/s/211/pick (hash, holds, season, episode, passed) | 303, 200 | /ui/title/s/211?did=picked&season=1&episode=2 | "Zwin Estuary (2020)"; notice: "DMM fetches the release you picked. This page says how far it has got." | Done: says DMM fetches the release picked |
| Button "Never fetch this" (Zwin.Estuary.S01.1080p.BluRay.x265 Season 1, all 6 episodes…) | POST /ui/title/s/211/never (hash, name, season, episode) | 303, 200 | /ui/title/s/211?did=never&hash={id}{id}00000007&season=1&episode=2 | "Zwin Estuary (2020)"; notice: "DMM never fetches that release again." | Done: says DMM never fetches the release again |
| Button "How it scored" (Zwin.Estuary.S01E02.1080p.WEB.x265 This episode · 1080p ·…) | nothing |  | /ui/title/s/211?releases=1&season=1&episode=2 | "Zwin Estuary (2020)" | Done (no check: what it should lead to is not known) |
| Button "Pick this release" (Zwin.Estuary.S01E02.1080p.WEB.x265 This episode · 1080p ·…) | POST /ui/title/s/211/pick (hash, holds, season, episode, passed) | 303, 200 | /ui/title/s/211?did=picked&season=1&episode=2 | "Zwin Estuary (2020)"; notice: "DMM fetches the release you picked. This page says how far it has got." | Done: says DMM fetches the release picked |
| Button "Never fetch this" (Zwin.Estuary.S01E02.1080p.WEB.x265 This episode · 1080p ·…) | POST /ui/title/s/211/never (hash, name, season, episode) | 303, 200 | /ui/title/s/211?did=never&hash={id}{id}00000006&season=1&episode=2 | "Zwin Estuary (2020)"; notice: "DMM never fetches that release again." | Done: says DMM never fetches the release again |

## title-picked

In the `household` scenario, signed in as the admin: 16 controls, 7 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/m/122?did=added&title=m.122 | "Zwolle Point (2013)"; notice: "Zwolle Point is on your list." | Done: says the title is on the list |
| Button "Keep forever" (On James's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/122?did=kept&title=m.122&user=James | "Zwolle Point (2013)"; notice: "Zwolle Point is kept forever on James's list." | Done: says the title is kept forever |
| Button "Remove" (On James's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/122?did=removed&title=m.122&user=James | "Zwolle Point (2013)"; notice: "Zwolle Point is off James's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/m/122?did=added&title=m.122&user=Jo | "Zwolle Point (2013)"; notice: "Zwolle Point is on Jo's list." | Done: says the title is on the list |
| Link "Film · 1080p BluRay · added directly" (Film · 1080p BluRay · added directly) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Zwolle.Point.1080p.BluRay.x264"; refusal: "DMM has not read this copy's files yet." | Done: shows the page it names |
| Link "Film · 1080p BluRay · Picked: being fetched (42%)" (Film · 1080p BluRay · Picked: being fetched (42%)) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "A copy"; refusal: "DMM is still checking this copy. It can be changed once the check is done." | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/m/122 (releases) | 200 | /ui/title/m/122?releases=1#releases | "Zwolle Point (2013)" | Done: shows the releases found |

## title-numbered

In the `household` scenario, signed in as the admin: 18 controls, 9 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Add to my list" | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/title/s/213?did=added&title=s.213 | "Zyrn Fjord (2018)"; notice: "Zyrn Fjord is on your list." | Done: says the title is on the list |
| Button "Keep forever" (On James's list since {date}, added here. Not started.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/213?did=kept&title=s.213&user=James | "Zyrn Fjord (2018)"; notice: "Zyrn Fjord is kept forever on James's list." | Done: says the title is kept forever |
| Button "Remove" (On James's list since {date}, added here. Not started.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/213?did=removed&title=s.213&user=James | "Zyrn Fjord (2018)"; notice: "Zyrn Fjord is off James's list." | Done: says the title is off the list |
| Button "Add" (Who lists it) | POST /ui/list/add (media_type, tmdb_id, back, user_id) | 303, 200 | /ui/title/s/213?did=added&title=s.213&user=Jo | "Zyrn Fjord (2018)"; notice: "Zyrn Fjord is on Jo's list." | Done: says the title is on the list |
| Link "Episodes not known · 1080p BluRay · added directly" (Episodes not known · 1080p BluRay · added directly None of…) | GET /ui/copy/{id} | 200 | /ui/copy/{id} | "Zyrn.Fjord.S03.Extended.1080p.WEB.x264" | Done: shows the page it names |
| Button "Show the releases" (Releases) | GET /ui/title/s/213 (releases, season, episode) | 200 | /ui/title/s/213?releases=2&season=1&episode=5#releases | "Zyrn Fjord (2018)" | Done: shows the releases found |
| Button "How it scored" (Some.Title.2021.1080p.WEB-DL.x264 Episodes not known · 1080p…) | nothing |  | /ui/title/s/213?releases=1&season=1&episode=5 | "Zyrn Fjord (2018)" | Done (no check: what it should lead to is not known) |
| Button "Pick this release" (Some.Title.2021.1080p.WEB-DL.x264 Episodes not known · 1080p…) | POST /ui/title/s/213/pick (hash, holds, season, episode, passed) | 303, 200 | /ui/title/s/213?did=picked&season=1&episode=5 | "Zyrn Fjord (2018)"; notice: "DMM fetches the release you picked. This page says how far it has got." | Done: says DMM fetches the release picked |
| Button "Never fetch this" (Some.Title.2021.1080p.WEB-DL.x264 Episodes not known · 1080p…) | POST /ui/title/s/213/never (hash, name, season, episode) | 303, 200 | /ui/title/s/213?did=never&hash={id}{id}cccccccc&season=1&episode=5 | "Zyrn Fjord (2018)"; notice: "DMM never fetches that release again." | Done: says DMM never fetches the release again |

## copy-lost

In the `household` scenario, signed in as the admin: 16 controls, 7 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "Mark as bad" | GET /ui/copy/{id}/bad | 200 | /ui/copy/{id}/bad | "Mark as bad" | Done: shows the page it names |
| Link "Change" (Zyrn Fjord (2018), a show) | GET /ui/copy/{id}/change?title=s.213 | 200 | /ui/copy/{id}/change?title=s.213 | "Change Zyrn Fjord (2018)" | Done: shows the page it names |
| Link "Not a film or an episode" (Zyrn Fjord (2018), a show) | GET /ui/copy/{id}/change?title=s.213&to=none | 200 | /ui/copy/{id}/change?title=s.213&to=none | "Change Zyrn Fjord (2018)" | Done: shows the page it names |
| Link "Change" (/Zyrn.Fjord.S03.Extended.1080p.WEB.x264/Zyrn.Fjord.S03E01.Ex…) | GET /ui/copy/{id}/change?file=0 | 200 | /ui/copy/{id}/change?file=0 | "Change what this file is" | Done: shows the page it names |
| Link "Not a film or an episode" (/Zyrn.Fjord.S03.Extended.1080p.WEB.x264/Zyrn.Fjord.S03E01.Ex…) | GET /ui/copy/{id}/change?file=0&to=none | 200 | /ui/copy/{id}/change?file=0&to=none | "Change what this file is" | Done: shows the page it names |
| Link "Change" (/Zyrn.Fjord.S03.Extended.1080p.WEB.x264/Zyrn.Fjord.S03E02.Ex…) | GET /ui/copy/{id}/change?file=1 | 200 | /ui/copy/{id}/change?file=1 | "Change what this file is" | Done: shows the page it names |
| Link "Not a film or an episode" (/Zyrn.Fjord.S03.Extended.1080p.WEB.x264/Zyrn.Fjord.S03E02.Ex…) | GET /ui/copy/{id}/change?file=1&to=none | 200 | /ui/copy/{id}/change?file=1&to=none | "Change what this file is" | Done: shows the page it names |

## users

In the `household` scenario, signed in as the admin: 20 controls, 11 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Change" (Alex (you)) | POST /ui/users/Alex/role (role) | 303, 200 | /ui/users?did=role-same&user=Alex | "Users"; notice: "Alex's role was not changed." | Done: says what became of the role |
| Button "Set password" (Alex (you)) | POST /ui/users/Alex/password (password); typed: password | 303, 200 | /ui/users?did=password&user=Alex | "Users"; notice: "Alex's password is set." | Done: says the password is set |
| Link "Remove" (Alex (you)) | GET /ui/users/Alex/remove | 200 | /ui/users/Alex/remove | "Remove Alex" | Done: shows the page it names |
| Button "Change" (James) | POST /ui/users/James/role (role) | 303, 200 | /ui/users?did=role-same&user=James | "Users"; notice: "James's role was not changed." | Done: says what became of the role |
| Button "Set password" (James) | POST /ui/users/James/password (password); typed: password | 303, 200 | /ui/users?did=password&user=James | "Users"; notice: "James's password is set." | Done: says the password is set |
| Link "Remove" (James) | GET /ui/users/James/remove | 200 | /ui/users/James/remove | "Remove James" | Done: shows the page it names |
| Button "Change" (Jo) | POST /ui/users/Jo/role (role) | 303, 200 | /ui/users?did=role-same&user=Jo | "Users"; notice: "Jo's role was not changed." | Done: says what became of the role |
| Button "Set password" (Jo) | POST /ui/users/Jo/password (password); typed: password | 303, 200 | /ui/users?did=password&user=Jo | "Users"; notice: "Jo's password is set." | Done: says the password is set |
| Link "Remove" (Jo) | GET /ui/users/Jo/remove | 200 | /ui/users/Jo/remove | "Remove Jo" | Done: shows the page it names |
| Button "Add user" | POST /ui/users/add (name, role, password); typed: name, password | 303, 200 | /ui/users?did=user-added&user={id} | "Users"; notice: "Robin is added." | Done: shows the new user |
| Button "Save" (Give them to) | POST /ui/users/direct-add (user) | 303, 200 | /ui/users?did=direct-same&user=Alex | "Users"; notice: "Nothing was changed: titles added at the debrid service still go on Alex's list." | Done: says who receives titles added directly |

## finished

In the `household` scenario, signed in as the admin: 11 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "Harbour Lights" | GET /ui/title/s/201 | 200 | /ui/title/s/201 | "Harbour Lights (2014)" | Done: shows the page it names |
| Button "Take these off the lists" | POST /ui/finished (title) | 303, 200 | /ui/finished?taken=1&skipped=0 | "Finished titles"; notice: "You took 1 title off the lists. If the library holds it, it leaves on {date}." | Done: says what came off the lists |

## settings

In the `household` scenario, signed in as the admin: 17 controls, 8 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Save debrid service and release search" (Debrid service and release search) | POST /ui/settings/debrid (provider, token, scraper_addon_url, scraper_proxy_url, scraper_min_interval_ms) | 303, 200 | /ui/settings?unchanged=debrid | "Settings"; notice: "Nothing in the debrid service and release search settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save TMDB key" (TMDB) | POST /ui/settings/tmdb (tmdb_api_key) | 303, 200 | /ui/settings?unchanged=tmdb | "Settings"; notice: "Nothing in the TMDB settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save Jellyfin" (Jellyfin) | POST /ui/settings/jellyfin (jellyfin_url, jellyfin_api_key, jellyfin_rclone_mount_path) | 303, 200 | /ui/settings?unchanged=jellyfin | "Settings"; notice: "Nothing in the Jellyfin settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save languages" (Languages) | POST /ui/settings/quality (audio_language, subtitle_language, quality_drawn) | 303, 200 | /ui/settings?unchanged=quality | "Settings"; notice: "Nothing in the language settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save points" (Points) | POST /ui/settings/points (points_p2160, never_p2160, points_p1440, never_p1440, points_p1080, points_p720, points_p576, points_p480, points_remux, points_bluray, points_web, points_hdtv, points_hevc, points_av1, points_h264, points_another, points_sdr, points_hdr10, points_hdr10_plus, points_hlg, points_dolby_vision_with_hdr10, points_dolby_vision_only, never_dolby_vision_only, points_truehd_atmos, points_dd_plus_atmos, points_dts_x, points_truehd, points_dts_hd_ma, points_lossless, points_dd_plus, points_dts, points_dd, points_aac, points_another_sound, points_seven_one, points_five_one, points_stereo, points_mono, points_step, points_drawn) | 303, 200 | /ui/settings?unchanged=points | "Settings"; notice: "Nothing in the points settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save library" (Library) | POST /ui/settings/library (removal_delay_secs, fetch_budget_per_run, episode_file_names, library_drawn) | 303, 200 | /ui/settings?unchanged=library | "Settings"; notice: "Nothing in the library settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save upgrades and clean-up" (Upgrades and clean-up) | POST /ui/settings/upgrades (upgrade_interval_secs, upgrade_budget_per_tick, upgrade_idle_secs, dedup_remove_duplicates, upgrades_drawn) | 303, 200 | /ui/settings?unchanged=upgrades | "Settings"; notice: "Nothing in the upgrade and clean-up settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save advanced" (Advanced) | POST /ui/settings/advanced (scan_interval_secs, watchlist_sync_interval_secs, episode_check_interval_secs, jellyfin_sync_interval_secs, stall_timeout_secs, acquire_dead_timeout_secs, max_acquire_attempts, cdn_first_read_mb, advanced_drawn) | 303, 200 | /ui/settings?unchanged=advanced | "Settings"; notice: "Nothing in the advanced settings was changed, so nothing was saved." | Done: says whether the settings were saved |

## about

In the `household` scenario, signed in as the admin: 10 controls, 1 control pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "TMDB" (TMDB) | nothing: it leads to https://www.themoviedb.org/ |  | https://www.themoviedb.org/ |  | Not followed |

## not-found

In the `household` scenario, signed in as the admin: 10 controls, 1 control pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "Go to your watchlist." | GET /ui/watchlist | 200 | /ui/watchlist | "My watchlist" | Done: shows the page it names |

## user-remove

In the `household` scenario, signed in as the admin: 11 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Remove Jo" | POST /ui/users/Jo/remove | 303, 200 | /ui/users?did=user-removed&user=Jo | "Users"; notice: "The user is removed, with their watchlist." | Done: shows the user gone |
| Link "Keep Jo" | GET /ui/users | 200 | /ui/users | "Users" | Done: shows the page it names |

## settings-move

In the `household` scenario, signed in as the admin: 11 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Move the library" | POST /ui/settings/confirm (move) | 303, 200 | /ui/settings?saved=debrid | "Settings"; notice: "The debrid service and release search settings are saved and in use from now." | Done: says what the move did |
| Link "Keep the present account" | GET /ui/settings | 200 | /ui/settings | "Settings" | Done: shows the page it names |

## settings-points

In the `household` scenario, signed in as the admin: 11 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 9 controls as on `library`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Save" | POST /ui/settings/points (points_step, points_p2160, never_p2160, points_p1440, never_p1440, points_p1080, points_p720, points_p576, points_p480, points_remux, points_bluray, points_web, points_hdtv, points_hevc, points_av1, points_h264, never_h264, points_another, points_sdr, points_hdr10, points_hdr10_plus, points_hlg, points_dolby_vision_with_hdr10, points_dolby_vision_only, never_dolby_vision_only, points_truehd_atmos, points_dd_plus_atmos, points_dts_x, points_truehd, points_dts_hd_ma, points_lossless, points_dd_plus, points_dts, points_dd, points_aac, points_another_sound, points_seven_one, points_five_one, points_stereo, points_mono, points_drawn, counted_under, confirmed) | 303, 200 | /ui/settings?saved=points | "Settings"; notice: "The points are saved. They apply to what DMM fetches from now, and to the copies in the library in a day." | Done: says whether the settings were saved |
| Link "Back to the settings" | GET /ui/settings | 200 | /ui/settings | "Settings" | Done: shows the page it names |

## users-jellyfin

In the `household-jellyfin` scenario, signed in as the admin: 24 controls, 24 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is pressed here for every page of this scenario and person, which draw the same 9 controls.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "My watchlist" (navigation) | GET /ui/watchlist | 200 | /ui/watchlist | "My watchlist" | Done: shows the page it names |
| Link "Library" (navigation) | GET /ui/library | 200 | /ui/library | "Library" | Done: shows the page it names |
| Link "Search" (navigation) | GET /ui/search | 200 | /ui/search | "Search" | Done: shows the page it names |
| Button "Menu" (navigation) | nothing |  | /ui/users | "Users" | Done: opens what else the bar holds |
| Link "Users" (navigation) | GET /ui/users | 200 | /ui/users | "Users" | Done: shows the page it names |
| Link "Finished titles" (navigation) | GET /ui/finished | 200 | /ui/finished | "Finished titles" | Done: shows the page it names |
| Link "Settings" (navigation) | GET /ui/settings | 200 | /ui/settings | "Settings" | Done: shows the page it names |
| Button "Sign out" (navigation) | POST /ui/signout | 303, 200 | /ui/signin | "Sign in" | Done: signs out |
| Button "Change" (Alex (you)) | POST /ui/users/Alex/role (role) | 303, 200 | /ui/users?did=role-same&user=Alex | "Users"; notice: "Alex's role was not changed." | Done: says what became of the role |
| Button "Set password" (Alex (you)) | POST /ui/users/Alex/password (password); typed: password | 303, 200 | /ui/users?did=password&user=Alex | "Users"; notice: "Alex's password is set." | Done: says the password is set |
| Button "Link" (Alex (you)) | POST /ui/users/Alex/link (jellyfin) | 303, 200 | /ui/users?did=link-same&user=Alex | "Users"; notice: "Alex's Jellyfin account was not changed." | Done: says what became of the Jellyfin link |
| Link "Remove" (Alex (you)) | GET /ui/users/Alex/remove | 200 | /ui/users/Alex/remove | "Remove Alex" | Done: shows the page it names |
| Button "Change" (James) | POST /ui/users/James/role (role) | 303, 200 | /ui/users?did=role-same&user=James | "Users"; notice: "James's role was not changed." | Done: says what became of the role |
| Button "Set password" (James) | POST /ui/users/James/password (password); typed: password | 303, 200 | /ui/users?did=password&user=James | "Users"; notice: "James's password is set." | Done: says the password is set |
| Button "Clear password" (James) | POST /ui/users/James/password (clear) | 303, 200 | /ui/users?did=password-cleared&user=James | "Users"; notice: "James's password is cleared, so they sign in with their Jellyfin password." | Done: shows the password cleared |
| Button "Link" (James) | POST /ui/users/James/link (jellyfin) | 303, 200 | /ui/users?did=link-same&user=James | "Users"; notice: "James's Jellyfin account was not changed." | Done: says what became of the Jellyfin link |
| Link "Remove" (James) | GET /ui/users/James/remove | 200 | /ui/users/James/remove | "Remove James" | Done: shows the page it names |
| Button "Change" (Jo) | POST /ui/users/Jo/role (role) | 303, 200 | /ui/users?did=role-same&user=Jo | "Users"; notice: "Jo's role was not changed." | Done: says what became of the role |
| Button "Set password" (Jo) | POST /ui/users/Jo/password (password); typed: password | 303, 200 | /ui/users?did=password&user=Jo | "Users"; notice: "Jo's password is set." | Done: says the password is set |
| Button "Link" (Jo) | POST /ui/users/Jo/link (jellyfin) | 303, 200 | /ui/users?did=link-same&user=Jo | "Users"; notice: "Jo's Jellyfin account was not changed." | Done: says what became of the Jellyfin link |
| Link "Remove" (Jo) | GET /ui/users/Jo/remove | 200 | /ui/users/Jo/remove | "Remove Jo" | Done: shows the page it names |
| Button "Add user" | POST /ui/users/add (name, role, password, jellyfin); typed: name, password | 303, 200 | /ui/users?did=user-added&user={id} | "Users"; notice: "Robin is added." | Done: shows the new user |
| Button "Save" (Give them to) | POST /ui/users/direct-add (user) | 303, 200 | /ui/users?did=direct-same&user=Alex | "Users"; notice: "Nothing was changed: titles added at the debrid service still go on Alex's list." | Done: says who receives titles added directly |
| Link "About" (footer) | GET /ui/about | 200 | /ui/about | "About" | Done: shows the page it names |

## settings-moved

In the `household-moved` scenario, signed in as the admin: 18 controls, 18 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is pressed here for every page of this scenario and person, which draw the same 9 controls.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "My watchlist" (navigation) | GET /ui/watchlist | 200 | /ui/watchlist | "My watchlist" | Done: shows the page it names |
| Link "Library" (navigation) | GET /ui/library | 200 | /ui/library | "Library" | Done: shows the page it names |
| Link "Search" (navigation) | GET /ui/search | 200 | /ui/search | "Search" | Done: shows the page it names |
| Button "Menu" (navigation) | nothing |  | /ui/settings | "Settings"; notice: "The library has moved to the new account: 3 brought over and 1 given up. A listed title whose release was given up is searched for as any title the library lacks." | Done: opens what else the bar holds |
| Link "Users" (navigation) | GET /ui/users | 200 | /ui/users | "Users" | Done: shows the page it names |
| Link "Finished titles" (navigation) | GET /ui/finished | 200 | /ui/finished | "Finished titles" | Done: shows the page it names |
| Link "Settings" (navigation) | GET /ui/settings | 200 | /ui/settings | "Settings"; notice: "The library has moved to the new account: 3 brought over and 1 given up. A listed title whose release was given up is searched for as any title the library lacks." | Done: shows the page it names |
| Button "Sign out" (navigation) | POST /ui/signout | 303, 200 | /ui/signin | "Sign in" | Done: signs out |
| Button "Dismiss" | POST /ui/settings/move-seen | 303, 200 | /ui/settings | "Settings" | Done: takes the line of the finished move away |
| Button "Save debrid service and release search" (Debrid service and release search) | POST /ui/settings/debrid (provider, token, scraper_addon_url, scraper_proxy_url, scraper_min_interval_ms) | 303, 200 | /ui/settings?unchanged=debrid | "Settings"; notice: "Nothing in the debrid service and release search settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save TMDB key" (TMDB) | POST /ui/settings/tmdb (tmdb_api_key) | 303, 200 | /ui/settings?unchanged=tmdb | "Settings"; notice: "Nothing in the TMDB settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save Jellyfin" (Jellyfin) | POST /ui/settings/jellyfin (jellyfin_url, jellyfin_api_key, jellyfin_rclone_mount_path) | 303, 200 | /ui/settings?unchanged=jellyfin | "Settings"; notice: "Nothing in the Jellyfin settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save languages" (Languages) | POST /ui/settings/quality (audio_language, subtitle_language, quality_drawn) | 303, 200 | /ui/settings?unchanged=quality | "Settings"; notice: "Nothing in the language settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save points" (Points) | POST /ui/settings/points (points_p2160, never_p2160, points_p1440, never_p1440, points_p1080, points_p720, points_p576, points_p480, points_remux, points_bluray, points_web, points_hdtv, points_hevc, points_av1, points_h264, points_another, points_sdr, points_hdr10, points_hdr10_plus, points_hlg, points_dolby_vision_with_hdr10, points_dolby_vision_only, never_dolby_vision_only, points_truehd_atmos, points_dd_plus_atmos, points_dts_x, points_truehd, points_dts_hd_ma, points_lossless, points_dd_plus, points_dts, points_dd, points_aac, points_another_sound, points_seven_one, points_five_one, points_stereo, points_mono, points_step, points_drawn) | 303, 200 | /ui/settings?unchanged=points | "Settings"; notice: "Nothing in the points settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save library" (Library) | POST /ui/settings/library (removal_delay_secs, fetch_budget_per_run, episode_file_names, library_drawn) | 303, 200 | /ui/settings?unchanged=library | "Settings"; notice: "Nothing in the library settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save upgrades and clean-up" (Upgrades and clean-up) | POST /ui/settings/upgrades (upgrade_interval_secs, upgrade_budget_per_tick, upgrade_idle_secs, dedup_remove_duplicates, upgrades_drawn) | 303, 200 | /ui/settings?unchanged=upgrades | "Settings"; notice: "Nothing in the upgrade and clean-up settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Button "Save advanced" (Advanced) | POST /ui/settings/advanced (scan_interval_secs, watchlist_sync_interval_secs, episode_check_interval_secs, jellyfin_sync_interval_secs, stall_timeout_secs, acquire_dead_timeout_secs, max_acquire_attempts, cdn_first_read_mb, advanced_drawn) | 303, 200 | /ui/settings?unchanged=advanced | "Settings"; notice: "Nothing in the advanced settings was changed, so nothing was saved." | Done: says whether the settings were saved |
| Link "About" (footer) | GET /ui/about | 200 | /ui/about | "About" | Done: shows the page it names |

## watchlist-member

In the `household` scenario, signed in as the member: 53 controls, 53 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is pressed here for every page of this scenario and person, which draw the same 6 controls.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "My watchlist" (navigation) | GET /ui/watchlist | 200 | /ui/watchlist | "My watchlist" | Done: shows the page it names |
| Link "Library" (navigation) | GET /ui/library | 200 | /ui/library | "Library" | Done: shows the page it names |
| Link "Search" (navigation) | GET /ui/search | 200 | /ui/search | "Search" | Done: shows the page it names |
| Button "Menu" (navigation) | nothing |  | /ui/watchlist | "My watchlist" | Done: opens what else the bar holds |
| Button "Sign out" (navigation) | POST /ui/signout | 303, 200 | /ui/signin | "Sign in" | Done: signs out |
| Link "All 10" | GET /ui/watchlist | 200 | /ui/watchlist | "My watchlist" | Done: shows the page it names |
| Link "Fetching 1" | GET /ui/watchlist?show=fetching | 200 | /ui/watchlist?show=fetching | "My watchlist" | Done: shows the page it names |
| Link "Waiting 2" | GET /ui/watchlist?show=waiting | 200 | /ui/watchlist?show=waiting | "My watchlist" | Done: shows the page it names |
| Link "Not found yet 1" | GET /ui/watchlist?show=not-found | 200 | /ui/watchlist?show=not-found | "My watchlist" | Done: shows the page it names |
| Link "Cannot be fetched 2" | GET /ui/watchlist?show=cannot-fetch | 200 | /ui/watchlist?show=cannot-fetch | "My watchlist" | Done: shows the page it names |
| Button "Grid" | nothing |  | /ui/watchlist | "My watchlist" | Done: shows the titles in its view |
| Button "Rows" | nothing |  | /ui/watchlist | "My watchlist" | Done: shows the titles in its view |
| Link "Zuni Mesa" (Zuni Mesa (2016), hidden from a screen reader) | GET /ui/title/m/120 | 200 | /ui/title/m/120 | "Zuni Mesa (2016)" | Done: shows the page it names |
| Link "Zuni Mesa (2016)" (Zuni Mesa (2016)) | GET /ui/title/m/120 | 200 | /ui/title/m/120 | "Zuni Mesa (2016)" | Done: shows the page it names |
| Button "Keep forever" (Zuni Mesa (2016)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=m.120#card-m-120 | "My watchlist"; notice: "Zuni Mesa is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Zuni Mesa (2016)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=m.120#card-m-120 | "My watchlist"; notice: "Zuni Mesa is off your list." | Done: says the title is off the list |
| Link "Zurich Blue" (Zurich Blue (2021), hidden from a screen reader) | GET /ui/title/s/210 | 200 | /ui/title/s/210 | "Zurich Blue (2021)" | Done: shows the page it names |
| Link "Zurich Blue (2021)" (Zurich Blue (2021)) | GET /ui/title/s/210 | 200 | /ui/title/s/210 | "Zurich Blue (2021)" | Done: shows the page it names |
| Button "Keep forever" (Zurich Blue (2021)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=s.210#card-s-210 | "My watchlist"; notice: "Zurich Blue is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Zurich Blue (2021)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=s.210#card-s-210 | "My watchlist"; notice: "Zurich Blue is off your list." | Done: says the title is off the list |
| Link "Paper Kites Waiting" (Paper Kites (2021), hidden from a screen reader) | GET /ui/title/m/103 | 200 | /ui/title/m/103 | "Paper Kites (2021)" | Done: shows the page it names |
| Link "Paper Kites (2021)" (Paper Kites (2021)) | GET /ui/title/m/103 | 200 | /ui/title/m/103 | "Paper Kites (2021)" | Done: shows the page it names |
| Button "Keep forever" (Paper Kites (2021)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=m.103#card-m-103 | "My watchlist"; notice: "Paper Kites is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Paper Kites (2021)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=m.103#card-m-103 | "My watchlist"; notice: "Paper Kites is off your list." | Done: says the title is off the list |
| Link "Far Meadow Cannot be fetched" (Far Meadow (2019), hidden from a screen reader) | GET /ui/title/s/206 | 200 | /ui/title/s/206 | "Far Meadow (2019)" | Done: shows the page it names |
| Link "Far Meadow (2019)" (Far Meadow (2019)) | GET /ui/title/s/206 | 200 | /ui/title/s/206 | "Far Meadow (2019)" | Done: shows the page it names |
| Button "Keep forever" (Far Meadow (2019)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=s.206#card-s-206 | "My watchlist"; notice: "Far Meadow is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Far Meadow (2019)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=s.206#card-s-206 | "My watchlist"; notice: "Far Meadow is off your list." | Done: says the title is off the list |
| Link "Zodiac Coast Not found yet" (Zodiac Coast (2024), hidden from a screen reader) | GET /ui/title/s/207 | 200 | /ui/title/s/207 | "Zodiac Coast (2024)" | Done: shows the page it names |
| Link "Zodiac Coast (2024)" (Zodiac Coast (2024)) | GET /ui/title/s/207 | 200 | /ui/title/s/207 | "Zodiac Coast (2024)" | Done: shows the page it names |
| Button "Keep forever" (Zodiac Coast (2024)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=s.207#card-s-207 | "My watchlist"; notice: "Zodiac Coast is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Zodiac Coast (2024)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=s.207#card-s-207 | "My watchlist"; notice: "Zodiac Coast is off your list." | Done: says the title is off the list |
| Link "Zone Seven Cannot be fetched" (Zone Seven (2024), hidden from a screen reader) | GET /ui/title/s/208 | 200 | /ui/title/s/208 | "Zone Seven (2024)" | Done: shows the page it names |
| Link "Zone Seven (2024)" (Zone Seven (2024)) | GET /ui/title/s/208 | 200 | /ui/title/s/208 | "Zone Seven (2024)" | Done: shows the page it names |
| Button "Keep forever" (Zone Seven (2024)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=s.208#card-s-208 | "My watchlist"; notice: "Zone Seven is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Zone Seven (2024)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=s.208#card-s-208 | "My watchlist"; notice: "Zone Seven is off your list." | Done: says the title is off the list |
| Link "Small Hours" (Small Hours (2020), hidden from a screen reader) | GET /ui/title/m/108 | 200 | /ui/title/m/108 | "Small Hours (2020)" | Done: shows the page it names |
| Link "Small Hours (2020)" (Small Hours (2020)) | GET /ui/title/m/108 | 200 | /ui/title/m/108 | "Small Hours (2020)" | Done: shows the page it names |
| Button "Keep forever" (Small Hours (2020)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=m.108#card-m-108 | "My watchlist"; notice: "Small Hours is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Small Hours (2020)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=m.108#card-m-108 | "My watchlist"; notice: "Small Hours is off your list." | Done: says the title is off the list |
| Link "The Quiet Harbour" (The Quiet Harbour (2019), hidden from a screen reader) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Link "The Quiet Harbour (2019)" (The Quiet Harbour (2019)) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Button "Keep forever" (The Quiet Harbour (2019)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=m.101#card-m-101 | "My watchlist"; notice: "The Quiet Harbour is kept forever." | Done: says the title is kept forever |
| Button "Remove" (The Quiet Harbour (2019)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=m.101#card-m-101 | "My watchlist"; notice: "The Quiet Harbour is off your list." | Done: says the title is off the list |
| Link "Winter Line" (Winter Line (2023), hidden from a screen reader) | GET /ui/title/s/203 | 200 | /ui/title/s/203 | "Winter Line (2023)" | Done: shows the page it names |
| Link "Winter Line (2023)" (Winter Line (2023)) | GET /ui/title/s/203 | 200 | /ui/title/s/203 | "Winter Line (2023)" | Done: shows the page it names |
| Button "Keep forever" (Winter Line (2023)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=kept&title=s.203#card-s-203 | "My watchlist"; notice: "Winter Line is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Winter Line (2023)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=s.203#card-s-203 | "My watchlist"; notice: "Winter Line is off your list." | Done: says the title is off the list |
| Link "Slow Rivers Kept" (Slow Rivers (2022), hidden from a screen reader) | GET /ui/title/s/202 | 200 | /ui/title/s/202 | "Slow Rivers (2022)" | Done: shows the page it names |
| Link "Slow Rivers (2022)" (Slow Rivers (2022)) | GET /ui/title/s/202 | 200 | /ui/title/s/202 | "Slow Rivers (2022)" | Done: shows the page it names |
| Button "Stop keeping" (Slow Rivers (2022)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/watchlist?did=unkept&title=s.202#card-s-202 | "My watchlist"; notice: "Slow Rivers is no longer kept forever." | Done: says the title is no longer kept forever |
| Button "Remove" (Slow Rivers (2022)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/watchlist?did=removed&title=s.202#card-s-202 | "My watchlist"; notice: "Slow Rivers is off your list." | Done: says the title is off the list |
| Link "About" (footer) | GET /ui/about | 200 | /ui/about | "About" | Done: shows the page it names |

## library-member

In the `household` scenario, signed in as the member: 131 controls, 125 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 6 controls as on `watchlist-member`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "All" | GET /ui/library?show=all | 200 | /ui/library?show=all | "Library" | Done: shows the page it names |
| Link "Films" | GET /ui/library?show=movies | 200 | /ui/library?show=movies | "Library" | Done: shows the page it names |
| Link "Shows" | GET /ui/library?show=shows | 200 | /ui/library?show=shows | "Library" | Done: shows the page it names |
| Link "On my list" | GET /ui/library?show=mine | 200 | /ui/library?show=mine | "Library" | Done: shows the page it names |
| Link "Leaving" | GET /ui/library?show=leaving | 200 | /ui/library?show=leaving | "Library" | Done: shows the page it names |
| Button "Grid" | nothing |  | /ui/library | "Library" | Done: shows the titles in its view |
| Button "Rows" | nothing |  | /ui/library | "Library" | Done: shows the titles in its view |
| Link "Deep Field Fetching" (Deep Field (2025), hidden from a screen reader) | GET /ui/title/s/204 | 200 | /ui/title/s/204 | "Deep Field (2025)" | Done: shows the page it names |
| Link "Deep Field (2025)" (Deep Field (2025)) | GET /ui/title/s/204 | 200 | /ui/title/s/204 | "Deep Field (2025)" | Done: shows the page it names |
| Button "Add to my list" (Deep Field (2025)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.204#card-s-204 | "Library"; notice: "Deep Field is on your list." | Done: says the title is on the list |
| Link "Evergreen Kept" (Evergreen (2012), hidden from a screen reader) | GET /ui/title/m/105 | 200 | /ui/title/m/105 | "Evergreen (2012)" | Done: shows the page it names |
| Link "Evergreen (2012)" (Evergreen (2012)) | GET /ui/title/m/105 | 200 | /ui/title/m/105 | "Evergreen (2012)" | Done: shows the page it names |
| Button "Add to my list" (Evergreen (2012)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.105#card-m-105 | "Library"; notice: "Evergreen is on your list." | Done: says the title is on the list |
| Link "Far Meadow Cannot be fetched" (Far Meadow (2019), hidden from a screen reader) | GET /ui/title/s/206 | 200 | /ui/title/s/206 | "Far Meadow (2019)" | Done: shows the page it names |
| Link "Far Meadow (2019)" (Far Meadow (2019)) | GET /ui/title/s/206 | 200 | /ui/title/s/206 | "Far Meadow (2019)" | Done: shows the page it names |
| Button "Keep forever" (Far Meadow (2019)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=s.206#card-s-206 | "Library"; notice: "Far Meadow is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Far Meadow (2019)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=s.206#card-s-206 | "Library"; notice: "Far Meadow is off your list." | Done: says the title is off the list |
| Link "Harbour Lights" (Harbour Lights (2014), hidden from a screen reader) | GET /ui/title/s/201 | 200 | /ui/title/s/201 | "Harbour Lights (2014)" | Done: shows the page it names |
| Link "Harbour Lights (2014)" (Harbour Lights (2014)) | GET /ui/title/s/201 | 200 | /ui/title/s/201 | "Harbour Lights (2014)" | Done: shows the page it names |
| Button "Add to my list" (Harbour Lights (2014)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.201#card-s-201 | "Library"; notice: "Harbour Lights is on your list." | Done: says the title is on the list |
| Link "Lost Signal Not found yet" (Lost Signal (2003), hidden from a screen reader) | GET /ui/title/m/104 | 200 | /ui/title/m/104 | "Lost Signal (2003)" | Done: shows the page it names |
| Link "Lost Signal (2003)" (Lost Signal (2003)) | GET /ui/title/m/104 | 200 | /ui/title/m/104 | "Lost Signal (2003)" | Done: shows the page it names |
| Button "Add to my list" (Lost Signal (2003)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.104#card-m-104 | "Library"; notice: "Lost Signal is on your list." | Done: says the title is on the list |
| Link "Low Tide" (Low Tide, hidden from a screen reader) | GET /ui/title/m/111 | 200 | /ui/title/m/111 | "Low Tide (2017)" | Done: shows the page it names |
| Link "Low Tide" (Low Tide) | GET /ui/title/m/111 | 200 | /ui/title/m/111 | "Low Tide (2017)" | Done: shows the page it names |
| Button "Add to my list" (Low Tide) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.111#card-m-111 | "Library"; notice: "Low Tide is on your list." | Done: says the title is on the list |
| Link "Night Ferry" (Night Ferry (2015), hidden from a screen reader) | GET /ui/title/m/110 | 200 | /ui/title/m/110 | "Night Ferry (2015)" | Done: shows the page it names |
| Link "Night Ferry (2015)" (Night Ferry (2015)) | GET /ui/title/m/110 | 200 | /ui/title/m/110 | "Night Ferry (2015)" | Done: shows the page it names |
| Button "Add to my list" (Night Ferry (2015)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.110#card-m-110 | "Library"; notice: "Night Ferry is on your list." | Done: says the title is on the list |
| Link "Northern Lights Leaving {date}" (Northern Lights (2016), hidden from a screen reader) | GET /ui/title/m/102 | 200 | /ui/title/m/102 | "Northern Lights (2016)" | Done: shows the page it names |
| Link "Northern Lights (2016)" (Northern Lights (2016)) | GET /ui/title/m/102 | 200 | /ui/title/m/102 | "Northern Lights (2016)" | Done: shows the page it names |
| Button "Add to my list" (Northern Lights (2016)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.102#card-m-102 | "Library"; notice: "Northern Lights is on your list." | Done: says the title is on the list |
| Link "Paper Kites Waiting" (Paper Kites (2021), hidden from a screen reader) | GET /ui/title/m/103 | 200 | /ui/title/m/103 | "Paper Kites (2021)" | Done: shows the page it names |
| Link "Paper Kites (2021)" (Paper Kites (2021)) | GET /ui/title/m/103 | 200 | /ui/title/m/103 | "Paper Kites (2021)" | Done: shows the page it names |
| Button "Keep forever" (Paper Kites (2021)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=m.103#card-m-103 | "Library"; notice: "Paper Kites is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Paper Kites (2021)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=m.103#card-m-103 | "Library"; notice: "Paper Kites is off your list." | Done: says the title is off the list |
| Link "Return to the Lighthouse In a set" (Return to the Lighthouse (2003), hidden from a screen reader) | GET /ui/title/m/116 | 200 | /ui/title/m/116 | "Return to the Lighthouse (2003)" | Done: shows the page it names |
| Link "Return to the Lighthouse (2003)" (Return to the Lighthouse (2003)) | GET /ui/title/m/116 | 200 | /ui/title/m/116 | "Return to the Lighthouse (2003)" | Done: shows the page it names |
| Button "Add to my list" (Return to the Lighthouse (2003)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.116#card-m-116 | "Library"; notice: "Return to the Lighthouse is on your list." | Done: says the title is on the list |
| Link "Slow Rivers Kept" (Slow Rivers (2022), hidden from a screen reader) | GET /ui/title/s/202 | 200 | /ui/title/s/202 | "Slow Rivers (2022)" | Done: shows the page it names |
| Link "Slow Rivers (2022)" (Slow Rivers (2022)) | GET /ui/title/s/202 | 200 | /ui/title/s/202 | "Slow Rivers (2022)" | Done: shows the page it names |
| Button "Stop keeping" (Slow Rivers (2022)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=unkept&title=s.202#card-s-202 | "Library"; notice: "Slow Rivers is no longer kept forever." | Done: says the title is no longer kept forever |
| Button "Remove" (Slow Rivers (2022)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=s.202#card-s-202 | "Library"; notice: "Slow Rivers is off your list." | Done: says the title is off the list |
| Link "Small Hours" (Small Hours (2020), hidden from a screen reader) | GET /ui/title/m/108 | 200 | /ui/title/m/108 | "Small Hours (2020)" | Done: shows the page it names |
| Link "Small Hours (2020)" (Small Hours (2020)) | GET /ui/title/m/108 | 200 | /ui/title/m/108 | "Small Hours (2020)" | Done: shows the page it names |
| Button "Keep forever" (Small Hours (2020)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=m.108#card-m-108 | "Library"; notice: "Small Hours is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Small Hours (2020)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=m.108#card-m-108 | "Library"; notice: "Small Hours is off your list." | Done: says the title is off the list |
| Link "Sparrow Hill" (Sparrow Hill (2011), hidden from a screen reader) | GET /ui/title/m/112 | 200 | /ui/title/m/112 | "Sparrow Hill (2011)" | Done: shows the page it names |
| Link "Sparrow Hill (2011)" (Sparrow Hill (2011)) | GET /ui/title/m/112 | 200 | /ui/title/m/112 | "Sparrow Hill (2011)" | Done: shows the page it names |
| Button "Add to my list" (Sparrow Hill (2011)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.112#card-m-112 | "Library"; notice: "Sparrow Hill is on your list." | Done: says the title is on the list |
| Link "Static" (Static (2018), hidden from a screen reader) | GET /ui/title/m/109 | 200 | /ui/title/m/109 | "Static (2018)" | Done: shows the page it names |
| Link "Static (2018)" (Static (2018)) | GET /ui/title/m/109 | 200 | /ui/title/m/109 | "Static (2018)" | Done: shows the page it names |
| Button "Add to my list" (Static (2018)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.109#card-m-109 | "Library"; notice: "Static is on your list." | Done: says the title is on the list |
| Link "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every…" (The Extraordinarily Long and Winding Chronicle of the Family…, hidden from a screen reader) | GET /ui/title/m/107 | 200 | /ui/title/m/107 | "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives (2017)" | Done: shows the page it names |
| Link "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every…" (The Extraordinarily Long and Winding Chronicle of the Family…) | GET /ui/title/m/107 | 200 | /ui/title/m/107 | "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives (2017)" | Done: shows the page it names |
| Button "Add to my list" (The Extraordinarily Long and Winding Chronicle of the Family…) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.107#card-m-107 | "Library"; notice: "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every Single Evening of Their Lives is on your list." | Done: says the title is on the list |
| Link "The Last Lighthouse In a set" (The Last Lighthouse (2005), hidden from a screen reader) | GET /ui/title/m/117 | 200 | /ui/title/m/117 | "The Last Lighthouse (2005)" | Done: shows the page it names |
| Link "The Last Lighthouse (2005)" (The Last Lighthouse (2005)) | GET /ui/title/m/117 | 200 | /ui/title/m/117 | "The Last Lighthouse (2005)" | Done: shows the page it names |
| Button "Add to my list" (The Last Lighthouse (2005)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.117#card-m-117 | "Library"; notice: "The Last Lighthouse is on your list." | Done: says the title is on the list |
| Link "The Lighthouse Keeper" (The Lighthouse Keeper (2001), hidden from a screen reader) | GET /ui/title/m/106 | 200 | /ui/title/m/106 | "The Lighthouse Keeper (2001)" | Done: shows the page it names |
| Link "The Lighthouse Keeper (2001)" (The Lighthouse Keeper (2001)) | GET /ui/title/m/106 | 200 | /ui/title/m/106 | "The Lighthouse Keeper (2001)" | Done: shows the page it names |
| Button "Add to my list" (The Lighthouse Keeper (2001)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.106#card-m-106 | "Library"; notice: "The Lighthouse Keeper is on your list." | Done: says the title is on the list |
| Link "The Quiet Harbour" (The Quiet Harbour (2019), hidden from a screen reader) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Link "The Quiet Harbour (2019)" (The Quiet Harbour (2019)) | GET /ui/title/m/101 | 200 | /ui/title/m/101 | "The Quiet Harbour (2019)" | Done: shows the page it names |
| Button "Keep forever" (The Quiet Harbour (2019)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=m.101#card-m-101 | "Library"; notice: "The Quiet Harbour is kept forever." | Done: says the title is kept forever |
| Button "Remove" (The Quiet Harbour (2019)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=m.101#card-m-101 | "Library"; notice: "The Quiet Harbour is off your list." | Done: says the title is off the list |
| Link "Tidal Shift In a set" (Tidal Shift (2010), hidden from a screen reader) | GET /ui/title/m/118 | 200 | /ui/title/m/118 | "Tidal Shift (2010)" | Done: shows the page it names |
| Link "Tidal Shift (2010)" (Tidal Shift (2010)) | GET /ui/title/m/118 | 200 | /ui/title/m/118 | "Tidal Shift (2010)" | Done: shows the page it names |
| Button "Add to my list" (Tidal Shift (2010)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.118#card-m-118 | "Library"; notice: "Tidal Shift is on your list." | Done: says the title is on the list |
| Link "Tidewater" (Tidewater (2024), hidden from a screen reader) | GET /ui/title/s/205 | 200 | /ui/title/s/205 | "Tidewater (2024)" | Done: shows the page it names |
| Link "Tidewater (2024)" (Tidewater (2024)) | GET /ui/title/s/205 | 200 | /ui/title/s/205 | "Tidewater (2024)" | Done: shows the page it names |
| Button "Add to my list" (Tidewater (2024)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.205#card-s-205 | "Library"; notice: "Tidewater is on your list." | Done: says the title is on the list |
| Link "Under the Pier" (Under the Pier (2019), hidden from a screen reader) | GET /ui/title/m/113 | 200 | /ui/title/m/113 | "Under the Pier (2019)" | Done: shows the page it names |
| Link "Under the Pier (2019)" (Under the Pier (2019)) | GET /ui/title/m/113 | 200 | /ui/title/m/113 | "Under the Pier (2019)" | Done: shows the page it names |
| Button "Add to my list" (Under the Pier (2019)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.113#card-m-113 | "Library"; notice: "Under the Pier is on your list." | Done: says the title is on the list |
| Link "Vesper" (Vesper (2006), hidden from a screen reader) | GET /ui/title/m/114 | 200 | /ui/title/m/114 | "Vesper (2006)" | Done: shows the page it names |
| Link "Vesper (2006)" (Vesper (2006)) | GET /ui/title/m/114 | 200 | /ui/title/m/114 | "Vesper (2006)" | Done: shows the page it names |
| Button "Add to my list" (Vesper (2006)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.114#card-m-114 | "Library"; notice: "Vesper is on your list." | Done: says the title is on the list |
| Link "Winter Line" (Winter Line (2023), hidden from a screen reader) | GET /ui/title/s/203 | 200 | /ui/title/s/203 | "Winter Line (2023)" | Done: shows the page it names |
| Link "Winter Line (2023)" (Winter Line (2023)) | GET /ui/title/s/203 | 200 | /ui/title/s/203 | "Winter Line (2023)" | Done: shows the page it names |
| Button "Keep forever" (Winter Line (2023)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=s.203#card-s-203 | "Library"; notice: "Winter Line is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Winter Line (2023)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=s.203#card-s-203 | "Library"; notice: "Winter Line is off your list." | Done: says the title is off the list |
| Link "Yarrow" (Yarrow (2022), hidden from a screen reader) | GET /ui/title/m/115 | 200 | /ui/title/m/115 | "Yarrow (2022)" | Done: shows the page it names |
| Link "Yarrow (2022)" (Yarrow (2022)) | GET /ui/title/m/115 | 200 | /ui/title/m/115 | "Yarrow (2022)" | Done: shows the page it names |
| Button "Add to my list" (Yarrow (2022)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.115#card-m-115 | "Library"; notice: "Yarrow is on your list." | Done: says the title is on the list |
| Link "Zero Meridian Fetching" (Zero Meridian (2014), hidden from a screen reader) | GET /ui/title/m/119 | 200 | /ui/title/m/119 | "Zero Meridian (2014)" | Done: shows the page it names |
| Link "Zero Meridian (2014)" (Zero Meridian (2014)) | GET /ui/title/m/119 | 200 | /ui/title/m/119 | "Zero Meridian (2014)" | Done: shows the page it names |
| Button "Add to my list" (Zero Meridian (2014)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.119#card-m-119 | "Library"; notice: "Zero Meridian is on your list." | Done: says the title is on the list |
| Link "Zodiac Coast Not found yet" (Zodiac Coast (2024), hidden from a screen reader) | GET /ui/title/s/207 | 200 | /ui/title/s/207 | "Zodiac Coast (2024)" | Done: shows the page it names |
| Link "Zodiac Coast (2024)" (Zodiac Coast (2024)) | GET /ui/title/s/207 | 200 | /ui/title/s/207 | "Zodiac Coast (2024)" | Done: shows the page it names |
| Button "Keep forever" (Zodiac Coast (2024)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=s.207#card-s-207 | "Library"; notice: "Zodiac Coast is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Zodiac Coast (2024)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=s.207#card-s-207 | "Library"; notice: "Zodiac Coast is off your list." | Done: says the title is off the list |
| Link "Zone Seven Cannot be fetched" (Zone Seven (2024), hidden from a screen reader) | GET /ui/title/s/208 | 200 | /ui/title/s/208 | "Zone Seven (2024)" | Done: shows the page it names |
| Link "Zone Seven (2024)" (Zone Seven (2024)) | GET /ui/title/s/208 | 200 | /ui/title/s/208 | "Zone Seven (2024)" | Done: shows the page it names |
| Button "Keep forever" (Zone Seven (2024)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=s.208#card-s-208 | "Library"; notice: "Zone Seven is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Zone Seven (2024)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=s.208#card-s-208 | "Library"; notice: "Zone Seven is off your list." | Done: says the title is off the list |
| Link "Zuma Point Fetching" (Zuma Point (2024), hidden from a screen reader) | GET /ui/title/s/209 | 200 | /ui/title/s/209 | "Zuma Point (2024)" | Done: shows the page it names |
| Link "Zuma Point (2024)" (Zuma Point (2024)) | GET /ui/title/s/209 | 200 | /ui/title/s/209 | "Zuma Point (2024)" | Done: shows the page it names |
| Button "Add to my list" (Zuma Point (2024)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.209#card-s-209 | "Library"; notice: "Zuma Point is on your list." | Done: says the title is on the list |
| Link "Zuni Mesa" (Zuni Mesa (2016), hidden from a screen reader) | GET /ui/title/m/120 | 200 | /ui/title/m/120 | "Zuni Mesa (2016)" | Done: shows the page it names |
| Link "Zuni Mesa (2016)" (Zuni Mesa (2016)) | GET /ui/title/m/120 | 200 | /ui/title/m/120 | "Zuni Mesa (2016)" | Done: shows the page it names |
| Button "Keep forever" (Zuni Mesa (2016)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=m.120#card-m-120 | "Library"; notice: "Zuni Mesa is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Zuni Mesa (2016)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=m.120#card-m-120 | "Library"; notice: "Zuni Mesa is off your list." | Done: says the title is off the list |
| Link "Zurich Blue" (Zurich Blue (2021), hidden from a screen reader) | GET /ui/title/s/210 | 200 | /ui/title/s/210 | "Zurich Blue (2021)" | Done: shows the page it names |
| Link "Zurich Blue (2021)" (Zurich Blue (2021)) | GET /ui/title/s/210 | 200 | /ui/title/s/210 | "Zurich Blue (2021)" | Done: shows the page it names |
| Button "Keep forever" (Zurich Blue (2021)) | POST /ui/list/keep (media_type, tmdb_id, keep, back) | 303, 200 | /ui/library?did=kept&title=s.210#card-s-210 | "Library"; notice: "Zurich Blue is kept forever." | Done: says the title is kept forever |
| Button "Remove" (Zurich Blue (2021)) | POST /ui/list/remove (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=removed&title=s.210#card-s-210 | "Library"; notice: "Zurich Blue is off your list." | Done: says the title is off the list |
| Link "Zwart Hall" (Zwart Hall (2015), hidden from a screen reader) | GET /ui/title/m/121 | 200 | /ui/title/m/121 | "Zwart Hall (2015)" | Done: shows the page it names |
| Link "Zwart Hall (2015)" (Zwart Hall (2015)) | GET /ui/title/m/121 | 200 | /ui/title/m/121 | "Zwart Hall (2015)" | Done: shows the page it names |
| Button "Add to my list" (Zwart Hall (2015)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.121#card-m-121 | "Library"; notice: "Zwart Hall is on your list." | Done: says the title is on the list |
| Link "Zwin Estuary Waiting" (Zwin Estuary (2020), hidden from a screen reader) | GET /ui/title/s/211 | 200 | /ui/title/s/211 | "Zwin Estuary (2020)" | Done: shows the page it names |
| Link "Zwin Estuary (2020)" (Zwin Estuary (2020)) | GET /ui/title/s/211 | 200 | /ui/title/s/211 | "Zwin Estuary (2020)" | Done: shows the page it names |
| Button "Add to my list" (Zwin Estuary (2020)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.211#card-s-211 | "Library"; notice: "Zwin Estuary is on your list." | Done: says the title is on the list |
| Link "Zwolle Point Fetching" (Zwolle Point (2013), hidden from a screen reader) | GET /ui/title/m/122 | 200 | /ui/title/m/122 | "Zwolle Point (2013)" | Done: shows the page it names |
| Link "Zwolle Point (2013)" (Zwolle Point (2013)) | GET /ui/title/m/122 | 200 | /ui/title/m/122 | "Zwolle Point (2013)" | Done: shows the page it names |
| Button "Add to my list" (Zwolle Point (2013)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.122#card-m-122 | "Library"; notice: "Zwolle Point is on your list." | Done: says the title is on the list |
| Link "Zyl Moor" (Zyl Moor (2017), hidden from a screen reader) | GET /ui/title/m/123 | 200 | /ui/title/m/123 | "Zyl Moor (2017)" | Done: shows the page it names |
| Link "Zyl Moor (2017)" (Zyl Moor (2017)) | GET /ui/title/m/123 | 200 | /ui/title/m/123 | "Zyl Moor (2017)" | Done: shows the page it names |
| Button "Add to my list" (Zyl Moor (2017)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=m.123#card-m-123 | "Library"; notice: "Zyl Moor is on your list." | Done: says the title is on the list |
| Link "Zynd Valley" (Zynd Valley (2019), hidden from a screen reader) | GET /ui/title/s/212 | 200 | /ui/title/s/212 | "Zynd Valley (2019)" | Done: shows the page it names |
| Link "Zynd Valley (2019)" (Zynd Valley (2019)) | GET /ui/title/s/212 | 200 | /ui/title/s/212 | "Zynd Valley (2019)" | Done: shows the page it names |
| Button "Add to my list" (Zynd Valley (2019)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.212#card-s-212 | "Library"; notice: "Zynd Valley is on your list." | Done: says the title is on the list |
| Link "Zyrn Fjord" (Zyrn Fjord (2018), hidden from a screen reader) | GET /ui/title/s/213 | 200 | /ui/title/s/213 | "Zyrn Fjord (2018)" | Done: shows the page it names |
| Link "Zyrn Fjord (2018)" (Zyrn Fjord (2018)) | GET /ui/title/s/213 | 200 | /ui/title/s/213 | "Zyrn Fjord (2018)" | Done: shows the page it names |
| Button "Add to my list" (Zyrn Fjord (2018)) | POST /ui/list/add (media_type, tmdb_id, back) | 303, 200 | /ui/library?did=added&title=s.213#card-s-213 | "Library"; notice: "Zyrn Fjord is on your list." | Done: says the title is on the list |

## title-listed-member

In the `household` scenario, signed in as the member: 8 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 6 controls as on `watchlist-member`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep forever" (On your list since {date}, added when DMM was set up.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/m/101?did=kept&title=m.101 | "The Quiet Harbour (2019)"; notice: "The Quiet Harbour is kept forever." | Done: says the title is kept forever |
| Button "Remove" (On your list since {date}, added when DMM was set up.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/m/101?did=removed&title=m.101 | "The Quiet Harbour (2019)"; notice: "The Quiet Harbour is off your list." | Done: says the title is off the list |

## title-correctable-member

In the `household` scenario, signed in as the member: 10 controls, 4 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 6 controls as on `watchlist-member`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Keep forever" (On your list since {date}, added here.) | POST /ui/list/keep (media_type, tmdb_id, keep, user_id, back) | 303, 200 | /ui/title/s/210?did=kept&title=s.210 | "Zurich Blue (2021)"; notice: "Zurich Blue is kept forever." | Done: says the title is kept forever |
| Button "Remove" (On your list since {date}, added here.) | POST /ui/list/remove (media_type, tmdb_id, user_id, back) | 303, 200 | /ui/title/s/210?did=removed&title=s.210 | "Zurich Blue (2021)"; notice: "Zurich Blue is off your list." | Done: says the title is off the list |
| Link "This is not Zurich Blue?" (What the library holds) | GET /ui/title/s/210/change | 200 | /ui/title/s/210/change | "Change Zurich Blue (2021)" | Done: shows the page it names |
| Link "One episode is something else?" (What the library holds) | GET /ui/title/s/210/started | 200 | /ui/title/s/210/started | "Which episode of Zurich Blue (2021) is something else?" | Done: shows the page it names |

## title-started-member

In the `household` scenario, signed in as the member: 9 controls, 3 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 6 controls as on `watchlist-member`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "S01E01" (S01E01) | GET /ui/title/s/210/change?item=S01E01 | 200 | /ui/title/s/210/change?item=S01E01 | "Change S01E01 of Zurich Blue (2021)" | Done: shows the page it names |
| Link "S01E02" (S01E02) | GET /ui/title/s/210/change?item=S01E02 | 200 | /ui/title/s/210/change?item=S01E02 | "Change S01E02 of Zurich Blue (2021)" | Done: shows the page it names |
| Link "Back to the title" | GET /ui/title/s/210 | 200 | /ui/title/s/210 | "Zurich Blue (2021)" | Done: shows the page it names |

## title-change-confirm-member

In the `household` scenario, signed in as the member: 8 controls, 2 controls pressed here.
Its frame, the navigation with "Sign out" and the footer, is the same 6 controls as on `watchlist-member`, where they were pressed.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Change it" | POST /ui/title/m/120/change (to, drawn) | 303, 200 | /ui/title/m/120?did=changed&to=m.301 | "Zuni Mesa (2016)"; notice: "Changed: what DMM showed as Zuni Mesa (2016) is now the film Harbour Master (2018)." | Done: says what the title now is |
| Link "Back to the title" | GET /ui/title/m/120 | 200 | /ui/title/m/120 | "Zuni Mesa (2016)" | Done: shows the page it names |

## setup-admin

In the `setup` scenario, with nobody signed in: 1 control, 1 control pressed here.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Next: connections" | POST /ui/setup/admin (name, password, jellyfin); typed: name, password | 303, 200 | /ui/setup | "First-start setup"; step "2 Connections" | Done: goes on to the step it names |

## setup-connections

In the `setup` scenario, with nobody signed in: 2 controls, 2 controls pressed here.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Next: users" | POST /ui/setup/connections (provider, token, scraper_addon_url, scraper_proxy_url, scraper_min_interval_ms, tmdb_api_key, jellyfin_url, jellyfin_api_key, jellyfin_rclone_mount_path) | 303, 200 | /ui/setup | "First-start setup"; step "3 Users" | Done: goes on to the step it names |
| Button "Back" | POST /ui/setup/back | 303, 200 | /ui/setup | "First-start setup"; step "1 Admin" | Done: goes back to the step before |

## setup-users

In the `setup` scenario, with nobody signed in: 4 controls, 4 controls pressed here.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Remove" (Robin) | POST /ui/setup/users/remove (id) | 303, 200 | /ui/setup | "First-start setup"; step "3 Users" | Done: shows the user gone |
| Button "Add user" | POST /ui/setup/users/add (name, role, password, jellyfin); typed: name, password | 303, 200 | /ui/setup | "First-start setup"; step "3 Users" | Done: shows the new user |
| Button "Next: existing library" | POST /ui/setup/users/done | 303, 200 | /ui/setup | "First-start setup"; step "4 Existing library" | Done: goes on to the step it names |
| Button "Back" | POST /ui/setup/back | 303, 200 | /ui/setup | "First-start setup"; step "1 Admin" | Done: goes back to the step before |

## setup-library

In the `setup` scenario, with nobody signed in: 3 controls, 3 controls pressed here.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Put everything with no list on mine" | POST /ui/setup/library (action, row, on) | 303, 200 | /ui/setup | "First-start setup"; step "4 Existing library" | Done: puts every title with no list on the admin's |
| Button "Next: finished titles" | POST /ui/setup/library (row, on, action) | 303, 200 | /ui/setup | "First-start setup"; step "5 Finished titles" | Done: goes on to the step it names |
| Button "Back" | POST /ui/setup/back | 303, 200 | /ui/setup | "First-start setup"; step "3 Users" | Done: goes back to the step before |

## setup-finished

In the `setup` scenario, with nobody signed in: 2 controls, 2 controls pressed here.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Next: settings" | POST /ui/setup/finished (title) | 303, 200 | /ui/setup | "First-start setup"; step "6 Settings" | Done: goes on to the step it names |
| Button "Back" | POST /ui/setup/back | 303, 200 | /ui/setup | "First-start setup"; step "4 Existing library" | Done: goes back to the step before |

## setup-settings

In the `setup` scenario, with nobody signed in: 2 controls, 2 controls pressed here.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Next: confirm" | POST /ui/setup/settings (audio_language, subtitle_language, quality_drawn, removal_delay_secs, fetch_budget_per_run, episode_file_names, library_drawn, upgrade_interval_secs, upgrade_budget_per_tick, upgrade_idle_secs, dedup_remove_duplicates, upgrades_drawn, scan_interval_secs, watchlist_sync_interval_secs, episode_check_interval_secs, jellyfin_sync_interval_secs, stall_timeout_secs, acquire_dead_timeout_secs, max_acquire_attempts, cdn_first_read_mb, advanced_drawn) | 303, 200 | /ui/setup | "First-start setup"; step "7 Confirm" | Done: goes on to the step it names |
| Button "Back" | POST /ui/setup/back | 303, 200 | /ui/setup | "First-start setup"; step "4 Existing library" | Done: goes back to the step before |

## setup-confirm

In the `setup` scenario, with nobody signed in: 4 controls, 4 controls pressed here.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Link "connections" | GET /ui/setup/connections | 200 | /ui/setup/connections | "First-start setup"; step "2 Connections" | Done: shows the page it names |
| Link "settings" | GET /ui/setup/settings | 200 | /ui/setup/settings | "First-start setup"; step "6 Settings" | Done: shows the page it names |
| Button "Finish setup" | POST /ui/setup/confirm (revision) | 303, 303, 200 | /ui/signin?next=/ui/watchlist | "Sign in" | Done: finishes setup |
| Button "Back" | POST /ui/setup/back | 303, 200 | /ui/setup | "First-start setup"; step "4 Existing library" | Done: goes back to the step before |

## setup-reading

In the `setup-reading` scenario, with nobody signed in: 1 control, 1 control pressed here.

| Control | Sent | Answer | Ended on | The page there | Result |
|---|---|---|---|---|---|
| Button "Back" | POST /ui/setup/back | 303, 200 | /ui/setup | "First-start setup"; step "3 Users" | Done: goes back to the step before |
