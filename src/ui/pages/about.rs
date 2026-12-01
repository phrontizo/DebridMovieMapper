//! The About page: what DMM is, and the credits its sources ask for.
//!
//! TMDB's API terms of use ask for its logo and a notice "prominently in or on Your Application",
//! and its developer FAQ for the attribution to be in an "About" or "Credits" type section. Every
//! page's footer leads here.

use crate::ui::html::{layout, Nav};
use crate::ui::http::page;
use crate::users::UserRecord;
use dav_server::body::Body;
use hyper::{Response, StatusCode};
use maud::html;

/// The notice of TMDB's API terms of use (section 3), with "application" chosen from the words
/// the terms offer.
const TMDB_NOTICE: &str = "This application uses TMDB and the TMDB APIs but is not endorsed, \
                           certified, or otherwise approved by TMDB.";

/// `GET /ui/about`, for a signed-in user.
pub(crate) fn show(user: &UserRecord) -> Response<Body> {
    page(
        StatusCode::OK,
        layout(
            "About",
            Some(user),
            Nav::None,
            html! {
                article.about-page {
                    h1 { "About" }
                    // The full name once; DMM after it.
                    p {
                        "DebridMovieMapper (DMM) serves the films and shows kept at the debrid \
                         service as a library for a media server, and keeps that library by its \
                         users' watchlists."
                    }
                    p.version { "Version " (env!("CARGO_PKG_VERSION")) }
                    section {
                        h2 { "TMDB" }
                        // The logo stays smaller than the page's own heading, as the terms ask.
                        a href="https://www.themoviedb.org" target="_blank" rel="noopener noreferrer" {
                            img.tmdb-logo src="/ui/static/tmdb.svg" alt="TMDB" width="154" height="20";
                        }
                        p {
                            "The names, years, descriptions, posters, air dates and trailers shown \
                             here come from TMDB."
                        }
                        p { (TMDB_NOTICE) }
                    }
                    section {
                        h2 { "Other services" }
                        p {
                            "DMM works with Real-Debrid or TorBox as the debrid service, finds \
                             releases through a Torrentio addon, and can read watch state from \
                             Jellyfin. Trailers open on YouTube."
                        }
                        p {
                            "It is not affiliated with any of them, and none of them endorses it. \
                             Their names are their owners' trademarks."
                        }
                    }
                    section {
                        h2 { "Software" }
                        p { "DMM is open source, under the MIT licence." }
                        p {
                            "The open-source libraries built into it keep their own licences. \
                             Their texts are in the file THIRD-PARTY-NOTICES, in the root of the \
                             Docker image and in the source code."
                        }
                    }
                }
            },
        ),
    )
}
