//! The record type for the details of a title the UI shows.

/// TMDB details of one title, cached by `Store`. A movie and a show share this shape.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TitleRecord {
    pub title: String,
    pub year: Option<String>,
    pub status: Option<crate::tmdb_client::ShowStatus>,
    pub overview: String,
    pub poster_path: Option<String>,
    pub imdb_id: Option<String>,
    /// Regular episodes TMDB lists for a show; `None` for a movie.
    pub episode_count: Option<u32>,
    pub fetched_at: u64,
}
