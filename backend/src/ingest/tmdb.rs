use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::Datelike;
use futures::stream::{self, StreamExt};
use serde::Deserialize;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::IngestContext;
use crate::db;
use crate::db::models::TitleRow;
use crate::error::{AppError, Result};

const TMDB: &str = "https://api.themoviedb.org/3";
/// Hard cap: 30 TMDB HTTP calls per second (list + detail + search).
const TMDB_PER_SEC: f64 = 30.0;
/// How many detail upserts may run at once (still paced by the token bucket).
/// Keep below the ingest pool size so GraphQL/API retain DB capacity during sync.
const TMDB_CONCURRENCY: usize = 6;
/// Max TMDB list pages fetched during a full/cron sync (trending / popular / fresh).
const TMDB_LIST_INITIAL_PAGES: i32 = 5;
/// Hard ceiling for on-demand scroll fetches of a shelf (trending / popular).
const TMDB_LIST_MAX_PAGES: i32 = 30;
/// Discover goes as deep as TMDB allows (it stops at page 500), so scrolling
/// a filtered catalog keeps bringing in new titles instead of ending at 600.
const TMDB_DISCOVER_MAX_PAGES: i32 = 500;
/// TMDB list endpoints return 20 results per page.
const TMDB_LIST_PAGE_SIZE: i32 = 20;
/// TMDB search returns up to 20 hits per page.
const TMDB_SEARCH_PAGE_SIZE: usize = 20;

pub fn sync_concurrency() -> usize {
    TMDB_CONCURRENCY
}

fn preferred_codes(ctx: &IngestContext) -> Vec<String> {
    ctx.config.live.preferred_language_codes()
}

/// Titles, overviews, episode names and genres are always English. The
/// Languages setting picks which titles get added (original language), not
/// the language the apps show them in: with Hindi first, every carousel and
/// description used to come back in Hindi.
const TEXT_LOCALE: &str = "en-US";

fn tmdb_locale(_ctx: &IngestContext) -> String {
    TEXT_LOCALE.to_string()
}

/// Logos and banners with words on them: English first, then textless.
const ART_LANGUAGES: &[&str] = &["en"];

fn image_language_param(ctx: &IngestContext) -> String {
    // English first; the preferred languages stay as a fallback for titles
    // that only have local-language art.
    let mut parts = vec!["en".to_string()];
    parts.extend(preferred_codes(ctx).into_iter().filter(|c| c != "en"));
    parts.push("null".into());
    parts.join(",")
}

fn original_language_query(ctx: &IngestContext) -> String {
    let codes = preferred_codes(ctx);
    if codes.is_empty() {
        return String::new();
    }
    format!("&with_original_language={}", codes.join("|"))
}

fn accepts_original_language(ctx: &IngestContext, code: Option<&str>) -> bool {
    let wanted = preferred_codes(ctx);
    if wanted.is_empty() {
        return true;
    }
    let Some(code) = code.map(str::trim).filter(|s| !s.is_empty()) else {
        // Unknown language — skip when the server has a language lock.
        return false;
    };
    wanted.iter().any(|w| w.eq_ignore_ascii_case(code))
}

fn language_match_score(wanted: &[String], code: Option<&str>) -> i32 {
    let lang = code.unwrap_or("").trim();
    if wanted.is_empty() {
        return if lang.eq_ignore_ascii_case("en") {
            3
        } else if lang.is_empty() {
            2
        } else {
            1
        };
    }
    if wanted.iter().any(|w| w.eq_ignore_ascii_case(lang)) {
        4
    } else if lang.is_empty() {
        1
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ShelfTags {
    trending: bool,
    popular: bool,
    fresh: bool,
}

impl ShelfTags {
    fn merge(&mut self, other: Self) {
        self.trending |= other.trending;
        self.popular |= other.popular;
        self.fresh |= other.fresh;
    }

    fn from_path(path: &str) -> Self {
        let p = path.to_ascii_lowercase();
        let trending = p.contains("/trending/");
        let popular = p.contains("/popular")
            || p.contains("sort_by=popularity")
            || p.contains("sort_by=vote_average")
            || p.contains("sort_by=revenue");
        let fresh = p.contains("now_playing")
            || p.contains("upcoming")
            || p.contains("on_the_air")
            || p.contains("airing_today")
            || p.contains("primary_release_date")
            || p.contains("first_air_date");
        Self {
            trending,
            popular,
            fresh,
        }
    }

    fn shelf_name(self) -> Option<&'static str> {
        if self.trending {
            Some("trending")
        } else if self.popular {
            Some("popular")
        } else if self.fresh {
            Some("fresh")
        } else {
            None
        }
    }
}

/// Canonical TMDB list used for on-demand pagination (one path per shelf × media).
fn canonical_shelf_path(shelf: &str, media: &str) -> Option<&'static str> {
    match (shelf, media) {
        ("trending", "movie") => Some("/trending/movie/day"),
        ("trending", "tv") => Some("/trending/tv/day"),
        ("popular", "movie") => Some("/movie/popular"),
        ("popular", "tv") => Some("/tv/popular"),
        ("fresh", "movie") => Some("/movie/now_playing"),
        ("fresh", "tv") => Some("/tv/on_the_air"),
        _ => None,
    }
}

fn is_canonical_shelf_path(path: &str) -> bool {
    matches!(
        path,
        "/trending/movie/day"
            | "/trending/tv/day"
            | "/movie/popular"
            | "/tv/popular"
            | "/movie/now_playing"
            | "/tv/on_the_air"
    )
}

fn current_month_start() -> String {
    let now = chrono::Utc::now().date_naive();
    format!("{:04}-{:02}-01", now.year(), now.month())
}

struct TmdbBucket {
    tokens: f64,
    last: Instant,
}

fn tmdb_bucket() -> &'static Mutex<TmdbBucket> {
    static GATE: OnceLock<Mutex<TmdbBucket>> = OnceLock::new();
    GATE.get_or_init(|| {
        Mutex::new(TmdbBucket {
            tokens: TMDB_PER_SEC,
            last: Instant::now(),
        })
    })
}

/// Token-bucket limiter: up to ~30 starts/sec, many requests may be in flight together.
async fn wait_tmdb_slot() {
    loop {
        let wait = {
            let mut b = tmdb_bucket().lock().await;
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
            b.tokens = (b.tokens + elapsed * TMDB_PER_SEC).min(TMDB_PER_SEC);
            b.last = now;
            if b.tokens >= 1.0 {
                b.tokens -= 1.0;
                return;
            }
            Duration::from_secs_f64(((1.0 - b.tokens) / TMDB_PER_SEC).max(0.001))
        };
        tokio::time::sleep(wait).await;
    }
}

#[derive(Debug, Deserialize)]
struct Page<T> {
    results: Vec<T>,
    #[serde(default)]
    total_pages: Option<i32>,
    #[serde(default)]
    #[allow(dead_code)]
    page: Option<i32>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct MovieListItem {
    id: i32,
    title: Option<String>,
    #[serde(default)]
    adult: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct TvListItem {
    id: i32,
    name: Option<String>,
    #[serde(default)]
    adult: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct Genre {
    name: String,
}

/// `/movie/{id}/keywords` returns `keywords`, `/tv/{id}/keywords` `results`.
#[derive(Debug, Default, Deserialize)]
struct TmdbKeywords {
    #[serde(default)]
    keywords: Vec<TmdbKeyword>,
    #[serde(default)]
    results: Vec<TmdbKeyword>,
}

#[derive(Debug, Deserialize)]
struct TmdbKeyword {
    name: String,
}

impl TmdbKeywords {
    fn names(&self) -> impl Iterator<Item = &str> {
        self.keywords.iter().chain(&self.results).map(|k| k.name.as_str())
    }
}

/// Why a TMDB title must never be stored, if it must not. One check for
/// every way a title gets in (sync shelves, discover, search, ingest by id,
/// refresh, lazy shelf pages).
fn explicit_reason(
    adult: Option<bool>,
    genres: &[Genre],
    keywords: Option<&TmdbKeywords>,
    rating: Option<&str>,
) -> Option<&'static str> {
    if adult == Some(true) {
        return Some("adult");
    }
    if genres.iter().any(|g| crate::content_filter::is_blocked_genre(&g.name)) {
        return Some("blocked genre");
    }
    if keywords.is_some_and(|k| k.names().any(crate::content_filter::is_blocked_keyword)) {
        return Some("erotic keyword");
    }
    if rating.is_some_and(crate::content_filter::is_blocked_content_rating) {
        return Some("explicit rating");
    }
    None
}

#[derive(Debug, Deserialize)]
struct VideoResults {
    results: Vec<Video>,
}

#[derive(Debug, Deserialize)]
struct Video {
    name: String,
    key: String,
    site: String,
    size: Option<i32>,
    #[serde(default)]
    iso_639_1: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MovieDetails {
    id: i32,
    title: String,
    original_title: Option<String>,
    #[serde(default)]
    original_language: Option<String>,
    #[serde(default)]
    adult: Option<bool>,
    overview: Option<String>,
    release_date: Option<String>,
    runtime: Option<i32>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    imdb_id: Option<String>,
    vote_average: Option<f64>,
    vote_count: Option<i32>,
    #[serde(default)]
    popularity: Option<f64>,
    genres: Option<Vec<Genre>>,
    videos: Option<VideoResults>,
    images: Option<TmdbImages>,
    credits: Option<TmdbCredits>,
    release_dates: Option<ReleaseDateResults>,
    #[serde(default)]
    keywords: Option<TmdbKeywords>,
    #[serde(default)]
    translations: Option<TmdbTranslations>,
    #[serde(default)]
    alternative_titles: Option<TmdbAltTitles>,
}

#[derive(Debug, Deserialize)]
struct TvDetails {
    id: i32,
    name: String,
    original_name: Option<String>,
    #[serde(default)]
    original_language: Option<String>,
    #[serde(default)]
    adult: Option<bool>,
    overview: Option<String>,
    first_air_date: Option<String>,
    episode_run_time: Option<Vec<i32>>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    vote_average: Option<f64>,
    vote_count: Option<i32>,
    #[serde(default)]
    popularity: Option<f64>,
    genres: Option<Vec<Genre>>,
    videos: Option<VideoResults>,
    seasons: Option<Vec<TmdbSeason>>,
    #[serde(default)]
    #[allow(dead_code)]
    number_of_seasons: Option<i32>,
    images: Option<TmdbImages>,
    credits: Option<TmdbCredits>,
    #[serde(default)]
    aggregate_credits: Option<TmdbCredits>,
    content_ratings: Option<TvRatingResults>,
    #[serde(default)]
    external_ids: Option<ExternalIds>,
    #[serde(default)]
    keywords: Option<TmdbKeywords>,
    #[serde(default)]
    translations: Option<TmdbTranslations>,
    #[serde(default)]
    alternative_titles: Option<TmdbAltTitles>,
}

#[derive(Debug, Default, Deserialize)]
struct TmdbTranslations {
    #[serde(default)]
    translations: Vec<TmdbTranslation>,
}

#[derive(Debug, Deserialize)]
struct TmdbTranslation {
    #[serde(default)]
    iso_639_1: String,
    #[serde(default)]
    iso_3166_1: String,
    #[serde(default)]
    data: TmdbTranslationData,
}

#[derive(Debug, Default, Deserialize)]
struct TmdbTranslationData {
    /// Movies.
    #[serde(default)]
    title: Option<String>,
    /// Series.
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    overview: Option<String>,
}

/// Movies list them under `titles`, series under `results`.
#[derive(Debug, Default, Deserialize)]
struct TmdbAltTitles {
    #[serde(default)]
    titles: Vec<TmdbAltTitle>,
    #[serde(default)]
    results: Vec<TmdbAltTitle>,
}

#[derive(Debug, Deserialize)]
struct TmdbAltTitle {
    #[serde(default)]
    iso_3166_1: String,
    #[serde(default)]
    title: String,
}

/// Letters are all Latin script (English, or a romanised name like "Pathaan").
fn is_latin(text: &str) -> bool {
    text.chars()
        .filter(|c| c.is_alphabetic())
        .all(|c| (c as u32) < 0x0250 || (0x1E00..=0x1EFF).contains(&(c as u32)))
}

fn non_blank(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

/// English title and description for a title whose English text TMDB lacks.
/// Asked for in English, TMDB answers with the original-script title (Hindi
/// for a Hindi film) and no description when nobody has translated it into
/// US English. Then: another English translation (GB, IN, ...), and for the
/// title a romanised alternative title.
fn english_text(
    title: &str,
    overview: Option<&str>,
    translations: Option<&TmdbTranslations>,
    alt_titles: Option<&TmdbAltTitles>,
) -> (String, Option<String>) {
    const COUNTRIES: [&str; 3] = ["US", "GB", "IN"];
    let rank = |country: &str| COUNTRIES.iter().position(|c| *c == country).unwrap_or(COUNTRIES.len());
    let mut english: Vec<&TmdbTranslation> = translations
        .map(|t| t.translations.iter().filter(|t| t.iso_639_1 == "en").collect())
        .unwrap_or_default();
    english.sort_by_key(|t| rank(&t.iso_3166_1));

    let mut out_title = title.to_string();
    if !is_latin(title) || title.trim().is_empty() {
        let from_translation = english.iter().find_map(|t| {
            non_blank(t.data.title.as_deref().or(t.data.name.as_deref())).filter(|s| is_latin(s))
        });
        let from_alt = || {
            let mut alts: Vec<&TmdbAltTitle> = alt_titles
                .map(|a| a.titles.iter().chain(a.results.iter()).collect())
                .unwrap_or_default();
            alts.sort_by_key(|a| rank(&a.iso_3166_1));
            alts.into_iter()
                .map(|a| a.title.trim())
                .find(|t| !t.is_empty() && is_latin(t))
        };
        if let Some(t) = from_translation.or_else(from_alt) {
            out_title = t.to_string();
        }
    }

    let mut out_overview = overview.map(str::to_string);
    if non_blank(overview).map_or(true, |o| !is_latin(o)) {
        if let Some(o) = english.iter().find_map(|t| non_blank(t.data.overview.as_deref())) {
            out_overview = Some(o.to_string());
        }
    }
    (out_title, out_overview)
}

#[derive(Debug, Deserialize)]
struct TmdbSeason {
    season_number: i32,
    name: Option<String>,
    overview: Option<String>,
    poster_path: Option<String>,
    air_date: Option<String>,
    episode_count: Option<i32>,
    id: Option<i32>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct SeasonDetails {
    season_number: i32,
    episodes: Option<Vec<TmdbEpisode>>,
}

#[derive(Debug, Deserialize)]
struct TmdbEpisode {
    episode_number: i32,
    name: Option<String>,
    overview: Option<String>,
    still_path: Option<String>,
    air_date: Option<String>,
    runtime: Option<i32>,
    id: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct ExternalIds {
    imdb_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TmdbImages {
    logos: Option<Vec<TmdbImage>>,
    backdrops: Option<Vec<TmdbImage>>,
}

#[derive(Debug, Deserialize)]
struct TmdbImage {
    file_path: String,
    iso_639_1: Option<String>,
    vote_average: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct TmdbCredits {
    cast: Option<Vec<TmdbCast>>,
    crew: Option<Vec<TmdbCrew>>,
}

#[derive(Debug, Deserialize)]
struct ReleaseDateResults {
    results: Option<Vec<ReleaseDateCountry>>,
}

#[derive(Debug, Deserialize)]
struct ReleaseDateCountry {
    iso_3166_1: Option<String>,
    release_dates: Option<Vec<ReleaseDate>>,
}

#[derive(Debug, Deserialize)]
struct ReleaseDate {
    certification: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TvRatingResults {
    results: Option<Vec<TvRating>>,
}

#[derive(Debug, Deserialize)]
struct TvRating {
    iso_3166_1: Option<String>,
    rating: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TmdbCast {
    id: Option<i32>,
    name: Option<String>,
    character: Option<String>,
    #[serde(default)]
    roles: Option<Vec<TmdbRole>>,
    profile_path: Option<String>,
    order: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct TmdbRole {
    character: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TmdbCrew {
    id: Option<i32>,
    name: Option<String>,
    job: Option<String>,
    #[serde(default)]
    jobs: Option<Vec<TmdbJob>>,
    profile_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TmdbJob {
    job: Option<String>,
}

pub async fn sync_catalog(ctx: &IngestContext) -> Result<()> {
    if ctx.config.tmdb_key().is_empty() {
        return Err(AppError::Config(
            "TMDB API key required — add it in console Settings".into(),
        ));
    }
    let _ = db::set_sync_progress(&ctx.pool, "TMDB · Movies", 5, 100).await;
    fetch_movies(ctx).await?;
    let _ = db::set_sync_progress(&ctx.pool, "TMDB · Series", 55, 100).await;
    fetch_tv(ctx).await?;
    let _ = db::set_sync_progress(&ctx.pool, "TMDB · Refresh", 88, 100).await;
    refresh_stale_titles(ctx).await?;
    Ok(())
}

/// Search TMDB and upsert matching titles into the local catalog (on-demand).
/// Pulls a full results page and ingests hits in parallel (≤30 req/s).
pub async fn search_and_ingest(
    ctx: &IngestContext,
    query: &str,
    kind: Option<&str>,
    page: usize,
    limit: usize,
) -> Result<Vec<Uuid>> {
    if ctx.config.tmdb_key().is_empty() || query.trim().is_empty() {
        return Ok(vec![]);
    }
    let page = page.max(1);
    let limit = limit.clamp(1, TMDB_SEARCH_PAGE_SIZE);
    let q = urlencoding_encode(query.trim());

    let mut jobs: Vec<(i32, String)> = Vec::new();
    match kind {
        Some("series") | Some("anime") => {
            jobs.extend(
                search_list_ids(ctx, "tv", &q, page)
                    .await?
                    .into_iter()
                    .map(|id| (id, "series".to_string())),
            );
        }
        Some("movie") => {
            jobs.extend(
                search_list_ids(ctx, "movie", &q, page)
                    .await?
                    .into_iter()
                    .map(|id| (id, "movie".to_string())),
            );
        }
        _ => {
            let (movies, series) = tokio::join!(
                search_list_ids(ctx, "movie", &q, page),
                search_list_ids(ctx, "tv", &q, page),
            );
            jobs.extend(movies?.into_iter().map(|id| (id, "movie".to_string())));
            jobs.extend(series?.into_iter().map(|id| (id, "series".to_string())));
        }
    }

    let jobs: Vec<_> = jobs.into_iter().take(limit).collect();
    // Titles already in the catalog are used as they are (their own refresh
    // keeps them current): asking TMDB for up to 20 full records again on
    // every search is what made searching slow.
    let known = catalog_ids(ctx, &jobs).await?;
    let mut out: Vec<Uuid> = known.values().copied().collect();
    let missing: Vec<(i32, String)> = jobs.into_iter().filter(|j| !known.contains_key(j)).collect();
    if missing.is_empty() {
        return Ok(out);
    }

    // New ones are stored on their own task: the answer waits for them only a
    // moment (longer when there's nothing else to show), the rest land in the
    // catalog for the next search.
    let wait = if out.is_empty() { SEARCH_WAIT_EMPTY } else { SEARCH_WAIT };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let ctx = ctx.clone();
    tokio::spawn(async move {
        stream::iter(missing)
            .for_each_concurrent(TMDB_CONCURRENCY.min(8), |(tmdb_id, media)| {
                let (ctx, tx) = (ctx.clone(), tx.clone());
                async move {
                    match fetch_details_explicit(&ctx, tmdb_id, &media).await {
                        Ok(id) => {
                            let _ = tx.send(id);
                        }
                        Err(e) => warn!(tmdb_id, media = %media, error = %e, "TMDB search ingest failed"),
                    }
                }
            })
            .await;
    });
    let _ = tokio::time::timeout(wait, async {
        while let Some(id) = rx.recv().await {
            out.push(id);
        }
    })
    .await;
    Ok(out)
}

/// How long a search waits for titles the catalog doesn't have yet.
const SEARCH_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);
const SEARCH_WAIT_EMPTY: std::time::Duration = std::time::Duration::from_secs(12);

/// Catalog ids of these TMDB titles, for the ones already stored.
async fn catalog_ids(
    ctx: &IngestContext,
    jobs: &[(i32, String)],
) -> Result<std::collections::HashMap<(i32, String), Uuid>> {
    let ids: Vec<i32> = jobs.iter().map(|(id, _)| *id).collect();
    let rows: Vec<(Uuid, i32, String)> =
        sqlx::query_as("SELECT id, tmdb_id, kind FROM titles WHERE tmdb_id = ANY($1)")
            .bind(&ids)
            .fetch_all(&ctx.pool)
            .await?;
    // Movie and TV ids are separate series of numbers: match the kind too.
    let known: std::collections::HashMap<(i32, String), Uuid> = rows
        .into_iter()
        .map(|(id, tmdb_id, kind)| ((tmdb_id, refresh_media(&kind).to_string()), id))
        .collect();
    Ok(known.into_iter().filter(|(k, _)| jobs.contains(k)).collect())
}

/// Fill missing seasons / trailers / art for a catalog title from TMDB.
/// Resolves legacy rows that have no `tmdb_id` via title search.
pub async fn ensure_title_enriched(ctx: &IngestContext, title_id: Uuid) -> Result<bool> {
    if ctx.config.tmdb_key().is_empty() {
        return Ok(false);
    }

    let row: Option<(Option<i32>, String, String, Option<i32>)> = sqlx::query_as(
        "SELECT tmdb_id, kind, title, year FROM titles WHERE id = $1",
    )
    .bind(title_id)
    .fetch_optional(&ctx.pool)
    .await?;
    let Some((tmdb_id, kind, title, year)) = row else {
        return Ok(false);
    };

    let (season_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*)::bigint FROM seasons WHERE title_id = $1")
            .bind(title_id)
            .fetch_one(&ctx.pool)
            .await?;
    let (has_backdrop,): (bool,) = sqlx::query_as(
        "SELECT backdrop_path IS NOT NULL AND length(backdrop_path) > 0 FROM titles WHERE id = $1",
    )
    .bind(title_id)
    .fetch_one(&ctx.pool)
    .await?;

    let is_series = kind == "series" || kind == "anime";
    let needs_seasons = is_series && season_count == 0;
    let needs_link = tmdb_id.is_none();
    let needs_backdrop = !has_backdrop;
    if !needs_seasons && !needs_link && !needs_backdrop {
        return Ok(false);
    }

    if let Some(tmdb_id) = tmdb_id {
        let media = if kind == "movie" { "movie" } else { "series" };
        fetch_details(ctx, tmdb_id, media).await?;
        return Ok(true);
    }

    let media = if kind == "movie" { "movie" } else { "tv" };
    let q = urlencoding_encode(&title);
    let mut candidates = search_list_ids_year(ctx, media, &q, 1, year).await?;
    if candidates.is_empty() && year.is_some() {
        candidates = search_list_ids(ctx, media, &q, 1).await?;
    }
    let Some(chosen) = candidates.into_iter().next() else {
        return Ok(false);
    };

    let upsert_kind = if kind == "movie" { "movie" } else { "series" };
    fetch_details(ctx, chosen, upsert_kind).await?;
    Ok(true)
}

fn urlencoding_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn search_list_ids(
    ctx: &IngestContext,
    media: &str,
    q: &str,
    page: usize,
) -> Result<Vec<i32>> {
    search_list_ids_year(ctx, media, q, page, None).await
}

async fn search_list_ids_year(
    ctx: &IngestContext,
    media: &str,
    q: &str,
    page: usize,
    year: Option<i32>,
) -> Result<Vec<i32>> {
    let mut url = format!(
        "{TMDB}/search/{media}?api_key={}&language={}&query={q}&page={page}&include_adult=false",
        ctx.config.tmdb_key(),
        tmdb_locale(ctx)
    );
    if let Some(year) = year {
        if media == "tv" {
            url.push_str(&format!("&first_air_date_year={year}"));
        } else {
            url.push_str(&format!("&primary_release_year={year}"));
        }
    }
    #[derive(Deserialize)]
    struct Hit {
        id: i32,
    }
    let page_data: Page<Hit> = get_json(ctx, &url).await?;
    Ok(page_data.results.into_iter().map(|h| h.id).collect())
}

/// Resolve TMDB ids for catalog rows that only have an IMDb id (legacy YTS/TVMaze rows).
pub async fn enrich_missing_from_imdb(ctx: &IngestContext) -> Result<()> {
    if ctx.config.tmdb_key().is_empty() {
        return Ok(());
    }
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        r#"
        SELECT t.id, t.imdb_id, t.kind
        FROM titles t
        WHERE t.imdb_id IS NOT NULL
          AND t.imdb_id <> ''
          AND (
            t.tmdb_id IS NULL
            OR NOT EXISTS (SELECT 1 FROM title_people p WHERE p.title_id = t.id)
          )
        ORDER BY t.updated_at DESC NULLS LAST
        LIMIT 200
        "#,
    )
    .fetch_all(&ctx.pool)
    .await?;

    info!(count = rows.len(), "enriching legacy rows via TMDB find-by-IMDb");
    let mut linked = 0u32;
    for (_id, imdb_id, kind) in rows {
        match find_tmdb_id(ctx, &imdb_id, &kind).await {
            Ok(Some(tmdb_id)) => {
                let media = if kind == "series" { "series" } else { "movie" };
                match fetch_details(ctx, tmdb_id, media).await {
                    Ok(_) => linked += 1,
                    Err(e) => warn!(%imdb_id, tmdb_id, error = %e, "TMDB enrich details failed"),
                }
            }
            Ok(None) => debug!(%imdb_id, "TMDB find returned no match"),
            Err(e) => warn!(%imdb_id, error = %e, "TMDB find-by-IMDb failed"),
        }
    }
    info!(linked, "TMDB IMDb enrichment finished");
    Ok(())
}

#[derive(Debug, Deserialize)]
struct TmdbExternalIds {
    #[serde(default)]
    imdb_id: Option<String>,
}

/// Titles that have a TMDB id but no IMDb id: ask TMDB's `external_ids`
/// again (it often gains the IMDb link after a title is first synced). The
/// IMDb id drives exact Jackett movie searches.
pub async fn backfill_missing_imdb(ctx: &IngestContext) -> Result<()> {
    if ctx.config.tmdb_key().is_empty() {
        return Ok(());
    }
    let rows: Vec<(Uuid, i32, String)> = sqlx::query_as(
        r#"
        SELECT id, tmdb_id, kind
        FROM titles
        WHERE tmdb_id IS NOT NULL
          AND COALESCE(imdb_id, '') = ''
          AND kind IN ('movie', 'series')
        ORDER BY updated_at DESC NULLS LAST
        LIMIT 500
        "#,
    )
    .fetch_all(&ctx.pool)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut filled = 0u32;
    for (id, tmdb_id, kind) in &rows {
        let media = if kind == "series" { "tv" } else { "movie" };
        let url = format!(
            "{TMDB}/{media}/{tmdb_id}/external_ids?api_key={}",
            ctx.config.tmdb_key()
        );
        let ids: TmdbExternalIds = match get_json(ctx, &url).await {
            Ok(v) => v,
            Err(e) => {
                debug!(tmdb_id, error = %e, "TMDB external_ids failed");
                continue;
            }
        };
        let Some(imdb) = ids.imdb_id.map(|s| s.trim().to_string()).filter(|s| s.starts_with("tt")) else {
            continue;
        };
        // imdb_id is unique: never steal it from another row.
        let done = sqlx::query(
            r#"
            UPDATE titles SET imdb_id = $1, updated_at = now()
            WHERE id = $2
              AND NOT EXISTS (SELECT 1 FROM titles WHERE imdb_id = $1)
            "#,
        )
        .bind(&imdb)
        .bind(id)
        .execute(&ctx.pool)
        .await?;
        if done.rows_affected() > 0 {
            filled += 1;
        }
    }
    info!(checked = rows.len(), filled, "IMDb id backfill from TMDB external_ids");
    Ok(())
}

/// A title the user identified directly instead of by name.
#[derive(Debug, Clone, PartialEq)]
pub enum TitleRef {
    Imdb(String),
    /// `media`: Some("movie" | "series") when the link / prefix says which.
    Tmdb { id: i32, media: Option<&'static str> },
}

/// Recognise `tt0111161`, IMDb / TMDB links and `tmdb:278` / `tmdb tv 1396`.
/// Bare numbers are not ids — "1917" and "2012" are film titles.
pub fn parse_title_ref(query: &str) -> Option<TitleRef> {
    let q = query.trim().to_ascii_lowercase();
    static IMDB: OnceLock<regex::Regex> = OnceLock::new();
    static TMDB_URL: OnceLock<regex::Regex> = OnceLock::new();
    static TMDB_PREFIX: OnceLock<regex::Regex> = OnceLock::new();
    let imdb = IMDB.get_or_init(|| {
        regex::Regex::new(r"^(?:https?://)?(?:www\.|m\.)?(?:imdb\.com/title/)?(tt\d{5,10})\b").unwrap()
    });
    let tmdb_url = TMDB_URL.get_or_init(|| {
        regex::Regex::new(r"themoviedb\.org/(movie|tv)/(\d+)").unwrap()
    });
    let tmdb_prefix = TMDB_PREFIX.get_or_init(|| {
        regex::Regex::new(r"^tmdb\s*[:#/\- ]?\s*(?:(movie|tv|series)\s*[:/\- ]?\s*)?(\d{1,9})$").unwrap()
    });
    let media = |m: Option<regex::Match>| match m.map(|m| m.as_str()) {
        Some("movie") => Some("movie"),
        Some("tv") | Some("series") => Some("series"),
        _ => None,
    };
    if let Some(c) = imdb.captures(&q) {
        return Some(TitleRef::Imdb(c[1].to_string()));
    }
    if let Some(c) = tmdb_url.captures(&q) {
        return Some(TitleRef::Tmdb { id: c[2].parse().ok()?, media: media(c.get(1)) });
    }
    if let Some(c) = tmdb_prefix.captures(&q) {
        return Some(TitleRef::Tmdb { id: c[2].parse().ok()?, media: media(c.get(1)) });
    }
    None
}

/// Resolve an id search: reuse catalog rows, otherwise fetch from TMDB and
/// save (explicit — ignores the language lock). `kind` narrows movie/series.
pub async fn ingest_by_ref(
    ctx: &IngestContext,
    r: &TitleRef,
    kind: Option<&str>,
) -> Result<Vec<Uuid>> {
    let want = |media: &str| match kind {
        Some("movie") => media == "movie",
        Some("series") | Some("anime") => media == "series",
        _ => true,
    };
    let mut out = Vec::new();
    match r {
        TitleRef::Imdb(imdb) => {
            let existing: Vec<(Uuid, String)> =
                sqlx::query_as("SELECT id, kind FROM titles WHERE imdb_id = $1")
                    .bind(imdb)
                    .fetch_all(&ctx.pool)
                    .await?;
            for (id, k) in existing {
                if want(if k == "movie" { "movie" } else { "series" }) {
                    out.push(id);
                }
            }
            if !out.is_empty() || ctx.config.tmdb_key().is_empty() {
                return Ok(out);
            }
            let url = format!(
                "{TMDB}/find/{imdb}?api_key={}&external_source=imdb_id&language={}",
                ctx.config.tmdb_key(),
                tmdb_locale(ctx)
            );
            let found: TmdbFindResponse = get_json(ctx, &url).await?;
            let hits = found
                .movie_results
                .iter()
                .map(|h| (h.id, "movie"))
                .chain(found.tv_results.iter().map(|h| (h.id, "series")));
            for (tmdb_id, media) in hits {
                if want(media) {
                    match fetch_details_explicit(ctx, tmdb_id, media).await {
                        Ok(id) => out.push(id),
                        Err(e) => warn!(%imdb, tmdb_id, error = %e, "IMDb id search ingest failed"),
                    }
                }
            }
        }
        TitleRef::Tmdb { id, media } => {
            let medias: Vec<&str> = match media {
                Some(m) => vec![*m],
                None => vec!["movie", "series"],
            };
            for m in medias.into_iter().filter(|m| want(m)) {
                let kinds: &[&str] = if m == "movie" { &["movie"] } else { &["series", "anime"] };
                let existing: Option<(Uuid,)> = sqlx::query_as(
                    "SELECT id FROM titles WHERE tmdb_id = $1 AND kind = ANY($2) LIMIT 1",
                )
                .bind(id)
                .bind(kinds)
                .fetch_optional(&ctx.pool)
                .await?;
                if let Some((uuid,)) = existing {
                    out.push(uuid);
                } else if !ctx.config.tmdb_key().is_empty() {
                    match fetch_details_explicit(ctx, *id, m).await {
                        Ok(uuid) => out.push(uuid),
                        // A bare tmdb:N is tried as both; one usually 404s.
                        Err(e) => debug!(tmdb_id = id, media = m, error = %e, "TMDB id search miss"),
                    }
                }
            }
        }
    }
    out.dedup();
    Ok(out)
}

#[derive(Debug, Deserialize)]
struct TmdbFindResponse {
    #[serde(default)]
    movie_results: Vec<TmdbFindHit>,
    #[serde(default)]
    tv_results: Vec<TmdbFindHit>,
}

#[derive(Debug, Deserialize)]
struct TmdbFindHit {
    id: i32,
}

async fn find_tmdb_id(ctx: &IngestContext, imdb_id: &str, kind: &str) -> Result<Option<i32>> {
    let url = format!(
        "{TMDB}/find/{imdb_id}?api_key={}&external_source=imdb_id&language={}",
        ctx.config.tmdb_key(),
        tmdb_locale(ctx)
    );
    let found: TmdbFindResponse = get_json(ctx, &url).await?;
    if kind == "series" {
        Ok(found.tv_results.first().map(|h| h.id).or_else(|| found.movie_results.first().map(|h| h.id)))
    } else {
        Ok(found.movie_results.first().map(|h| h.id).or_else(|| found.tv_results.first().map(|h| h.id)))
    }
}

pub async fn fetch_movies(ctx: &IngestContext) -> Result<()> {
    // Always pull the same shelves the home UI shows (trending / popular / fresh),
    // then optionally deepen with language-scoped discover. Language filtering
    // happens at upsert so curated TMDB lists stay meaningful.
    // Initial sync only takes TMDB_LIST_INITIAL_PAGES; scrolling fetches more.
    let month_start = current_month_start();
    let mut endpoints: Vec<(String, bool)> = [
        ("/movie/popular", false),
        ("/movie/top_rated", false),
        ("/movie/now_playing", false),
        ("/movie/upcoming", false),
        ("/trending/movie/day", false),
        ("/trending/movie/week", false),
    ]
    .into_iter()
    .map(|(p, f)| (p.to_owned(), f))
    .collect();
    if !preferred_codes(ctx).is_empty() {
        endpoints.push((
            "/discover/movie?sort_by=popularity.desc&include_adult=false".into(),
            true,
        ));
        endpoints.push((
            "/discover/movie?sort_by=vote_average.desc&vote_count.gte=100&include_adult=false"
                .into(),
            true,
        ));
        endpoints.push((
            format!(
                "/discover/movie?sort_by=primary_release_date.desc&include_adult=false&primary_release_date.gte={month_start}"
            ),
            true,
        ));
    }

    let mut tagged: std::collections::HashMap<i32, ShelfTags> = std::collections::HashMap::new();
    let listed: Vec<(Vec<i32>, ShelfTags)> = stream::iter(endpoints)
        .map(|(path, lang_filter)| {
            let ctx = ctx.clone();
            async move {
                let tags = ShelfTags::from_path(&path);
                let record = if is_canonical_shelf_path(&path) {
                    tags.shelf_name().map(|s| (s, "movie"))
                } else {
                    None
                };
                info!(path = %path, max_pages = TMDB_LIST_INITIAL_PAGES, "listing TMDB movies");
                let ids = match list_movie_ids(
                    &ctx,
                    &path,
                    lang_filter,
                    TMDB_LIST_INITIAL_PAGES,
                    record,
                )
                .await
                {
                    Ok(ids) => ids,
                    Err(e) => {
                        warn!(path = %path, error = %e, "TMDB movie list failed");
                        Vec::new()
                    }
                };
                (ids, tags)
            }
        })
        .buffer_unordered(3)
        .collect()
        .await;
    for (ids, tags) in listed {
        for id in ids {
            tagged.entry(id).or_default().merge(tags);
        }
    }
    let all_ids = skip_recently_refreshed(ctx, tagged.into_iter().collect(), "movie").await;
    let total = all_ids.len();
    info!(
        total,
        concurrency = TMDB_CONCURRENCY,
        rate_per_sec = TMDB_PER_SEC,
        "ingesting TMDB movies"
    );
    let _ = db::set_sync_workers(&ctx.pool, TMDB_CONCURRENCY as i32).await;
    let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    stream::iter(all_ids)
        .map(|(id, tags)| {
            let ctx = ctx.clone();
            let done = done.clone();
            async move {
                match fetch_details_movie(&ctx, id).await {
                    Ok(details) => match upsert_movie(&ctx, details).await {
                        Ok(Some(title_id)) => {
                            if let Err(e) = mark_shelf_tags(&ctx, title_id, tags).await {
                                warn!(tmdb_id = id, error = %e, "shelf tag update failed");
                            }
                        }
                        Ok(None) => {}
                        Err(e) => warn!(tmdb_id = id, error = %e, "movie upsert failed"),
                    },
                    Err(e) => warn!(tmdb_id = id, error = %e, "movie details failed"),
                }
                let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n % 25 == 0 || n == total {
                    let pct = 5 + ((n as f64 / total.max(1) as f64) * 45.0) as i32;
                    let _ = db::set_sync_progress(
                        &ctx.pool,
                        &format!("TMDB · Movies ({n}/{total})"),
                        pct.min(54),
                        100,
                    )
                    .await;
                }
            }
        })
        .buffer_unordered(TMDB_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    Ok(())
}

pub async fn fetch_tv(ctx: &IngestContext) -> Result<()> {
    let month_start = current_month_start();
    let mut endpoints: Vec<(String, bool)> = [
        ("/tv/popular", false),
        ("/tv/top_rated", false),
        ("/tv/on_the_air", false),
        ("/tv/airing_today", false),
        ("/trending/tv/day", false),
        ("/trending/tv/week", false),
    ]
    .into_iter()
    .map(|(p, f)| (p.to_owned(), f))
    .collect();
    if !preferred_codes(ctx).is_empty() {
        endpoints.push((
            "/discover/tv?sort_by=popularity.desc&include_adult=false".into(),
            true,
        ));
        endpoints.push((
            "/discover/tv?sort_by=vote_average.desc&vote_count.gte=100&include_adult=false".into(),
            true,
        ));
        endpoints.push((
            format!(
                "/discover/tv?sort_by=first_air_date.desc&include_adult=false&first_air_date.gte={month_start}"
            ),
            true,
        ));
    }

    let mut tagged: std::collections::HashMap<i32, ShelfTags> = std::collections::HashMap::new();
    let listed: Vec<(Vec<i32>, ShelfTags)> = stream::iter(endpoints)
        .map(|(path, lang_filter)| {
            let ctx = ctx.clone();
            async move {
                let tags = ShelfTags::from_path(&path);
                let record = if is_canonical_shelf_path(&path) {
                    tags.shelf_name().map(|s| (s, "tv"))
                } else {
                    None
                };
                info!(path = %path, max_pages = TMDB_LIST_INITIAL_PAGES, "listing TMDB TV");
                let ids =
                    match list_tv_ids(&ctx, &path, lang_filter, TMDB_LIST_INITIAL_PAGES, record)
                        .await
                    {
                        Ok(ids) => ids,
                        Err(e) => {
                            warn!(path = %path, error = %e, "TMDB TV list failed");
                            Vec::new()
                        }
                    };
                (ids, tags)
            }
        })
        .buffer_unordered(3)
        .collect()
        .await;
    for (ids, tags) in listed {
        for id in ids {
            tagged.entry(id).or_default().merge(tags);
        }
    }
    let all_ids = skip_recently_refreshed(ctx, tagged.into_iter().collect(), "tv").await;
    let total = all_ids.len();
    info!(
        total,
        concurrency = TMDB_CONCURRENCY,
        rate_per_sec = TMDB_PER_SEC,
        "ingesting TMDB series"
    );
    let _ = db::set_sync_workers(&ctx.pool, TMDB_CONCURRENCY as i32).await;
    let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    stream::iter(all_ids)
        .map(|(id, tags)| {
            let ctx = ctx.clone();
            let done = done.clone();
            async move {
                match fetch_details_tv(&ctx, id).await {
                    Ok(details) => match upsert_tv(&ctx, details).await {
                        Ok(Some(title_id)) => {
                            if let Err(e) = mark_shelf_tags(&ctx, title_id, tags).await {
                                warn!(tmdb_id = id, error = %e, "shelf tag update failed");
                            }
                        }
                        Ok(None) => {}
                        Err(e) => warn!(tmdb_id = id, error = %e, "tv upsert failed"),
                    },
                    Err(e) => warn!(tmdb_id = id, error = %e, "tv details failed"),
                }
                let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n % 25 == 0 || n == total {
                    let pct = 55 + ((n as f64 / total.max(1) as f64) * 30.0) as i32;
                    let _ = db::set_sync_progress(
                        &ctx.pool,
                        &format!("TMDB · Series ({n}/{total})"),
                        pct.min(87),
                        100,
                    )
                    .await;
                }
            }
        })
        .buffer_unordered(TMDB_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    Ok(())
}

/// Like [fetch_details] for a title the user searched for or one already in the
/// catalog (ignores the preferred-language lock; adult / unreleased / blocked
/// genres still apply).
pub async fn fetch_details_explicit(ctx: &IngestContext, tmdb_id: i32, kind: &str) -> Result<Uuid> {
    let id = if kind == "series" {
        let details = fetch_details_tv(ctx, tmdb_id).await?;
        upsert_tv_opts(ctx, details, false).await?
    } else {
        let details = fetch_details_movie(ctx, tmdb_id).await?;
        upsert_movie_opts(ctx, details, false).await?
    };
    id.ok_or_else(|| AppError::Message("title is adult, unreleased or a blocked genre".into()))
}

pub async fn fetch_details(ctx: &IngestContext, tmdb_id: i32, kind: &str) -> Result<Uuid> {
    let id = if kind == "series" {
        let details = fetch_details_tv(ctx, tmdb_id).await?;
        upsert_tv(ctx, details).await?
    } else {
        let details = fetch_details_movie(ctx, tmdb_id).await?;
        upsert_movie(ctx, details).await?
    };
    id.ok_or_else(|| AppError::Message("title skipped by preferred language filter".into()))
}

/// Which TMDB endpoint a stored title refreshes from: anything that isn't a movie
/// (series, anime) lives under /tv.
fn refresh_media(kind: &str) -> &'static str {
    if kind == "movie" {
        "movie"
    } else {
        "series"
    }
}

pub async fn refresh_stale_titles(ctx: &IngestContext) -> Result<()> {
    let rows: Vec<(Uuid, Option<i32>, String)> = sqlx::query_as(
        r#"
        SELECT id, tmdb_id, kind
        FROM titles
        WHERE tmdb_id IS NOT NULL
          AND (
            updated_at < now() - interval '7 days'
            OR last_synced_at IS NULL
            OR logo_path IS NULL
            OR thumb_path IS NULL
            OR content_rating IS NULL
            OR NOT EXISTS (SELECT 1 FROM title_people p WHERE p.title_id = titles.id)
          )
        ORDER BY updated_at ASC NULLS FIRST
        LIMIT 80
        "#,
    )
    .fetch_all(&ctx.pool)
    .await?;

    for (id, tmdb_id, kind) in rows {
        let Some(tmdb_id) = tmdb_id else { continue };
        // The language lock decides what gets added, not what stays up to date: a
        // title already in the catalog refreshes whatever its language.
        match fetch_details_explicit(ctx, tmdb_id, refresh_media(&kind)).await {
            Ok(_) => debug!(%id, tmdb_id, "refreshed title"),
            Err(e) => {
                warn!(%id, tmdb_id, error = %e, "stale refresh failed");
                // The batch takes the oldest rows first, so a title that keeps
                // failing would hold its slot forever and starve the rest. Send it
                // to the back of the queue.
                if let Err(e) = sqlx::query("UPDATE titles SET updated_at = now() WHERE id = $1")
                    .bind(id)
                    .execute(&ctx.pool)
                    .await
                {
                    warn!(%id, error = %e, "could not requeue failed title");
                }
            }
        }
    }
    Ok(())
}

async fn list_movie_ids(
    ctx: &IngestContext,
    path: &str,
    lang_filter: bool,
    max_pages: i32,
    record: Option<(&str, &str)>,
) -> Result<Vec<i32>> {
    let mut ids = Vec::new();
    let mut page: i32 = 1;
    let max_pages = max_pages.clamp(1, TMDB_LIST_MAX_PAGES);
    let locale = tmdb_locale(ctx);
    let lang_q = if lang_filter {
        original_language_query(ctx)
    } else {
        String::new()
    };
    let sep = if path.contains('?') { '&' } else { '?' };
    while page <= max_pages {
        let url = format!(
            "{TMDB}{path}{sep}api_key={}&language={locale}&page={page}{lang_q}",
            ctx.config.tmdb_key()
        );
        let page_data: Page<MovieListItem> = match get_json(ctx, &url).await {
            Ok(data) => data,
            Err(e) => {
                // End-of-list / transient errors must not abort the whole sync.
                warn!(path, page, error = %e, "TMDB movie page stopped");
                break;
            }
        };
        let batch: Vec<i32> = page_data
            .results
            .into_iter()
            .filter(|m| m.adult != Some(true))
            .map(|m| m.id)
            .collect();
        if batch.is_empty() {
            break;
        }
        let total = page_data
            .total_pages
            .unwrap_or(max_pages)
            .clamp(1, TMDB_LIST_MAX_PAGES);
        if let Some((shelf, media)) = record {
            let _ = db::record_tmdb_shelf_items(
                &ctx.pool,
                shelf,
                media,
                page,
                TMDB_LIST_PAGE_SIZE,
                &batch,
            )
            .await;
            let _ = db::record_tmdb_shelf_page(
                &ctx.pool,
                shelf,
                media,
                page,
                total,
                batch.len() as i32,
            )
            .await;
        }
        ids.extend(batch);
        if page >= total {
            break;
        }
        page += 1;
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

async fn list_tv_ids(
    ctx: &IngestContext,
    path: &str,
    lang_filter: bool,
    max_pages: i32,
    record: Option<(&str, &str)>,
) -> Result<Vec<i32>> {
    let mut ids = Vec::new();
    let mut page: i32 = 1;
    let max_pages = max_pages.clamp(1, TMDB_LIST_MAX_PAGES);
    let locale = tmdb_locale(ctx);
    let lang_q = if lang_filter {
        original_language_query(ctx)
    } else {
        String::new()
    };
    let sep = if path.contains('?') { '&' } else { '?' };
    while page <= max_pages {
        let url = format!(
            "{TMDB}{path}{sep}api_key={}&language={locale}&page={page}{lang_q}",
            ctx.config.tmdb_key()
        );
        let page_data: Page<TvListItem> = match get_json(ctx, &url).await {
            Ok(data) => data,
            Err(e) => {
                warn!(path, page, error = %e, "TMDB TV page stopped");
                break;
            }
        };
        let batch: Vec<i32> = page_data
            .results
            .into_iter()
            .filter(|m| m.adult != Some(true))
            .map(|m| m.id)
            .collect();
        if batch.is_empty() {
            break;
        }
        let total = page_data
            .total_pages
            .unwrap_or(max_pages)
            .clamp(1, TMDB_LIST_MAX_PAGES);
        if let Some((shelf, media)) = record {
            let _ = db::record_tmdb_shelf_items(
                &ctx.pool,
                shelf,
                media,
                page,
                TMDB_LIST_PAGE_SIZE,
                &batch,
            )
            .await;
            let _ = db::record_tmdb_shelf_page(
                &ctx.pool,
                shelf,
                media,
                page,
                total,
                batch.len() as i32,
            )
            .await;
        }
        ids.extend(batch);
        if page >= total {
            break;
        }
        page += 1;
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

fn shelf_ensure_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Catalog filters that can be translated to TMDB Discover parameters.
#[derive(Debug, Clone, Default)]
pub struct DiscoverFilter {
    pub genre: Option<String>,
    pub year_min: Option<i32>,
    pub year_max: Option<i32>,
    pub rating_min: Option<f64>,
    /// What the catalog is sorted by, so new titles come from the same end of the list.
    pub order: DiscoverOrder,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum DiscoverOrder {
    #[default]
    Popular,
    Rating,
    Newest,
}

impl DiscoverFilter {
    pub fn is_active(&self) -> bool {
        self.genre
            .as_deref()
            .is_some_and(|g| !g.trim().is_empty() && !g.eq_ignore_ascii_case("all"))
            || self.year_min.is_some()
            || self.year_max.is_some()
            || self.rating_min.is_some_and(|r| r > 0.0)
    }

    /// `/discover/{media}?…`, or None when the genre doesn't exist on TMDB
    /// (nothing there could match, so don't fetch).
    fn path(&self, media: &str, genre_id: Option<Option<i32>>) -> Option<String> {
        let date_field = if media == "tv" { "first_air_date" } else { "primary_release_date" };
        let sort_by = match self.order {
            DiscoverOrder::Popular => "popularity.desc".to_string(),
            DiscoverOrder::Rating => "vote_average.desc".to_string(),
            DiscoverOrder::Newest => format!("{date_field}.desc"),
        };
        let mut path = format!("/discover/{media}?sort_by={sort_by}&include_adult=false");
        match genre_id {
            Some(Some(id)) => path.push_str(&format!("&with_genres={id}")),
            Some(None) => return None,
            None => {}
        }
        let (gte, lte) = if media == "tv" {
            ("first_air_date.gte", "first_air_date.lte")
        } else {
            ("primary_release_date.gte", "primary_release_date.lte")
        };
        if let Some(y) = self.year_min {
            path.push_str(&format!("&{gte}={y}-01-01"));
        }
        if let Some(y) = self.year_max {
            path.push_str(&format!("&{lte}={y}-12-31"));
        } else if self.order == DiscoverOrder::Newest {
            // Newest first would otherwise be all unreleased titles.
            let today = chrono::Utc::now().date_naive();
            path.push_str(&format!("&{lte}={today}"));
        }
        if let Some(r) = self.rating_min.filter(|r| *r > 0.0) {
            path.push_str(&format!("&vote_average.gte={r:.1}"));
        }
        // A floor on votes keeps 2-vote 10/10 obscurities out.
        if self.rating_min.is_some_and(|r| r > 0.0) || self.order == DiscoverOrder::Rating {
            path.push_str("&vote_count.gte=100");
        }
        Some(path)
    }
}

#[derive(Debug, Deserialize)]
struct TmdbGenreList {
    #[serde(default)]
    genres: Vec<TmdbGenreEntry>,
}

#[derive(Debug, Deserialize)]
struct TmdbGenreEntry {
    id: i32,
    name: String,
}

/// TMDB genre id for a catalog genre name (catalog genres come from TMDB in
/// the same locale). Lists are cached per media + locale.
async fn tmdb_genre_id(ctx: &IngestContext, media: &str, name: &str) -> Result<Option<i32>> {
    static CACHE: OnceLock<std::sync::Mutex<std::collections::HashMap<String, Vec<(i32, String)>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let locale = tmdb_locale(ctx);
    let key = format!("{media}|{locale}");
    let cached = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
    let list = match cached {
        Some(list) => list,
        None => {
            let url = format!(
                "{TMDB}/genre/{media}/list?api_key={}&language={locale}",
                ctx.config.tmdb_key()
            );
            let fetched: TmdbGenreList = get_json(ctx, &url).await?;
            let list: Vec<(i32, String)> = fetched.genres.into_iter().map(|g| (g.id, g.name)).collect();
            cache.lock().unwrap_or_else(|e| e.into_inner()).insert(key, list.clone());
            list
        }
    };
    let want = name.trim().to_lowercase();
    Ok(list
        .into_iter()
        .find(|(_, n)| {
            let n = n.to_lowercase();
            n == want
                // TMDB TV uses combined names ("Action & Adventure", "Sci-Fi & Fantasy").
                || n.split(" & ").any(|part| part == want)
                || (want == "science fiction" && n.contains("sci-fi"))
        })
        .map(|(id, _)| id))
}

/// (pages fetched, total pages) per Discover query, so scrolling continues
/// where it left off. In memory: losing it on restart only refetches pages.
fn discover_progress() -> &'static moka::sync::Cache<String, (i32, i32)> {
    static CACHE: OnceLock<moka::sync::Cache<String, (i32, i32)>> = OnceLock::new();
    CACHE.get_or_init(|| {
        moka::sync::Cache::builder()
            .max_capacity(2_000)
            .time_to_live(Duration::from_secs(6 * 3600))
            .build()
    })
}

/// Catalog scrolling beyond the shelves: fetch TMDB Discover pages matching
/// the filters (or just the kind and sort, when no filter is set) until
/// `catalog_page` can be filled, saving every title to the catalog. Returns
/// whether TMDB has more pages.
///
/// It runs during a catalog sync too: every TMDB call shares one rate limit
/// (`wait_tmdb_slot`), and pausing here meant filtered scrolling showed only
/// what was already stored for as long as a sync ran.
pub async fn ensure_discover_pages_for_catalog(
    ctx: &IngestContext,
    kind: Option<&str>,
    filter: &DiscoverFilter,
    catalog_page: i32,
    per_page: i32,
) -> Result<bool> {
    if ctx.config.tmdb_key().is_empty() {
        return Ok(false);
    }
    let needed = discover_pages_needed(catalog_page, per_page);
    // No anime list: anime in TMDB's TV list is stored as a series, so
    // fetching it here never adds anything to an anime page.
    let medias: Vec<&str> = match kind {
        Some("movie") => vec!["movie"],
        Some("series") => vec!["tv"],
        Some("anime") => vec![],
        _ => vec!["movie", "tv"],
    };
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().await;

    let mut has_more = false;
    for media in medias {
        let genre_id = match filter.genre.as_deref().filter(|g| {
            !g.trim().is_empty() && !g.eq_ignore_ascii_case("all")
        }) {
            Some(g) => Some(tmdb_genre_id(ctx, media, g).await?),
            None => None,
        };
        let Some(path) = filter.path(media, genre_id) else {
            continue;
        };
        let key = format!("{path}|{}|{}", tmdb_locale(ctx), original_language_query(ctx));
        let (mut done, mut total) = discover_progress()
            .get(&key)
            .unwrap_or((0, TMDB_DISCOVER_MAX_PAGES));
        while done < needed && done < total {
            let page = done + 1;
            info!(media, page, path = %path, "fetching TMDB discover page for filtered catalog");
            let (ids, total_pages) = fetch_list_page_ids(ctx, &path, true, page).await?;
            total = total_pages.min(TMDB_DISCOVER_MAX_PAGES);
            done = page;
            if ids.is_empty() {
                discover_progress().insert(key.clone(), (done, total));
                break;
            }
            let kinds: &[&str] = if media == "tv" { &["series", "anime"] } else { &["movie"] };
            let known: Vec<(i32,)> = sqlx::query_as(
                "SELECT tmdb_id FROM titles WHERE tmdb_id = ANY($1) AND kind = ANY($2)",
            )
            .bind(&ids)
            .bind(kinds)
            .fetch_all(&ctx.pool)
            .await?;
            let known: std::collections::HashSet<i32> = known.into_iter().map(|(id,)| id).collect();
            let upsert_kind = if media == "tv" { "series" } else { "movie" };
            stream::iter(ids.into_iter().filter(|id| !known.contains(id)))
                .map(|id| {
                    let ctx = ctx.clone();
                    async move {
                        match fetch_details(&ctx, id, upsert_kind).await {
                            Ok(title_id) => {
                                if let Err(e) = reindex(&ctx, title_id).await {
                                    debug!(tmdb_id = id, error = %e, "meili reindex skipped");
                                }
                            }
                            Err(e) => debug!(tmdb_id = id, error = %e, "discover ingest skipped"),
                        }
                    }
                })
                .buffer_unordered(TMDB_CONCURRENCY.min(6))
                .collect::<Vec<_>>()
                .await;
            // Only now: marking the page done before its titles were stored meant a
            // cancelled request lost them for good, and filters stopped finding new titles.
            discover_progress().insert(key.clone(), (done, total));
        }
        has_more |= done < total;
    }
    Ok(has_more)
}

/// Most new titles the single-list "More like this" stores from TMDB, so a
/// title page opens quickly; later visits find them in the catalog.
const SIMILAR_MAX_NEW: usize = 8;

/// "More like this": the catalog ids of what TMDB recommends for a title
/// (its "similar" list when there are no recommendations), in TMDB's order.
/// Recommended titles the catalog doesn't have yet are stored first, so the
/// row always opens real title pages. Same filters as the rest of the catalog
/// (adult, blocked genres, preferred languages) through the normal upsert.
pub async fn similar_titles(ctx: &IngestContext, title_id: Uuid, limit: usize) -> Result<Vec<Uuid>> {
    Ok(similar_titles_page(ctx, title_id, 1, limit, SIMILAR_MAX_NEW).await?.0)
}

/// One TMDB page (20) of "More like this", at most [limit] titles, and
/// whether TMDB has another page after it. Up to [max_new] titles missing
/// from the catalog are stored first; a paged row passes a whole page, since
/// the next request moves on to the next page and would skip the rest.
pub async fn similar_titles_page(
    ctx: &IngestContext,
    title_id: Uuid,
    page: i32,
    limit: usize,
    max_new: usize,
) -> Result<(Vec<Uuid>, bool)> {
    let page = page.max(1);
    if ctx.config.tmdb_key().is_empty() {
        return Ok((vec![], false));
    }
    let row: Option<(Option<i32>, String)> =
        sqlx::query_as("SELECT tmdb_id, kind FROM titles WHERE id = $1")
            .bind(title_id)
            .fetch_optional(&ctx.pool)
            .await?;
    let Some((Some(tmdb_id), kind)) = row else {
        return Ok((vec![], false));
    };
    let media = if kind == "movie" { "movie" } else { "tv" };
    let recommendations = format!("/{media}/{tmdb_id}/recommendations");
    let (mut ids, mut total) = fetch_list_page_ids(ctx, &recommendations, false, page).await?;
    if ids.is_empty() {
        // Recommendations ran out, or there never were any: only in the
        // second case does the list continue with TMDB's "similar" one.
        let had_recommendations = page > 1
            && !fetch_list_page_ids(ctx, &recommendations, false, 1).await?.0.is_empty();
        if had_recommendations {
            return Ok((vec![], false));
        }
        (ids, total) = fetch_list_page_ids(ctx, &format!("/{media}/{tmdb_id}/similar"), false, page).await?;
    }
    let has_more = page < total;
    ids.retain(|id| *id != tmdb_id);
    if ids.is_empty() {
        return Ok((vec![], has_more));
    }
    let kinds: &[&str] = if media == "tv" { &["series", "anime"] } else { &["movie"] };
    let lookup = |ids: Vec<i32>| {
        let pool = ctx.pool.clone();
        async move {
            let rows: Vec<(Uuid, i32)> = sqlx::query_as(
                "SELECT id, tmdb_id FROM titles WHERE tmdb_id = ANY($1) AND kind = ANY($2)",
            )
            .bind(&ids)
            .bind(kinds)
            .fetch_all(&pool)
            .await?;
            Ok::<_, AppError>(rows.into_iter().map(|(id, t)| (t, id)).collect::<std::collections::HashMap<i32, Uuid>>())
        }
    };
    let mut known = lookup(ids.clone()).await?;
    if known.len() < limit {
        let upsert_kind = if media == "tv" { "series" } else { "movie" };
        let missing: Vec<i32> = ids
            .iter()
            .copied()
            .filter(|id| !known.contains_key(id))
            .take(max_new.min(limit - known.len()))
            .collect();
        stream::iter(missing)
            .map(|id| {
                let ctx = ctx.clone();
                async move {
                    match fetch_details(&ctx, id, upsert_kind).await {
                        Ok(title_id) => {
                            if let Err(e) = reindex(&ctx, title_id).await {
                                debug!(tmdb_id = id, error = %e, "meili reindex skipped");
                            }
                        }
                        Err(e) => debug!(tmdb_id = id, error = %e, "similar ingest skipped"),
                    }
                }
            })
            .buffer_unordered(TMDB_CONCURRENCY.min(6))
            .collect::<Vec<_>>()
            .await;
        known = lookup(ids.clone()).await?;
    }
    let found = ids
        .iter()
        .filter_map(|id| known.get(id).copied())
        .filter(|id| *id != title_id)
        .take(limit)
        .collect();
    Ok((found, has_more))
}

/// TMDB Discover pages needed to fill `catalog_page`, plus one of slack for
/// what filters discard (language lock, blocked genres).
fn discover_pages_needed(catalog_page: i32, per_page: i32) -> i32 {
    let items = (catalog_page.max(1) as i64) * (per_page.max(1) as i64);
    let pages = ((items + TMDB_LIST_PAGE_SIZE as i64 - 1) / TMDB_LIST_PAGE_SIZE as i64) as i32;
    (pages + 1).clamp(1, TMDB_DISCOVER_MAX_PAGES)
}

pub async fn ensure_shelf_pages_for_catalog(
    ctx: &IngestContext,
    shelf: &str,
    kind: Option<&str>,
    catalog_page: i32,
    per_page: i32,
) -> Result<bool> {
    if ctx.config.tmdb_key().is_empty() {
        return Ok(false);
    }
    // Runs during a catalog sync too (shared TMDB rate limit), see
    // ensure_discover_pages_for_catalog.

    let needed = {
        let items = (catalog_page.max(1) as i64) * (per_page.max(1) as i64);
        let pages = ((items + TMDB_LIST_PAGE_SIZE as i64 - 1) / TMDB_LIST_PAGE_SIZE as i64) as i32;
        pages.clamp(1, TMDB_LIST_MAX_PAGES)
    };

    let medias: Vec<&str> = match kind {
        Some("movie") => vec!["movie"],
        Some("series") => vec!["tv"],
        // No anime list (anime in TMDB's TV list is stored as a series).
        Some("anime") => vec![],
        _ => vec!["movie", "tv"],
    };

    let _guard = shelf_ensure_lock().lock().await;
    for media in medias {
        ensure_shelf_media_pages(ctx, shelf, media, needed).await?;
    }
    shelf_has_more_remote(ctx, shelf, kind).await
}

/// A sync re-reads the same lists every few hours: titles refreshed in the last
/// day only get their shelf tags, not another round of TMDB detail calls.
async fn skip_recently_refreshed(
    ctx: &IngestContext,
    ids: Vec<(i32, ShelfTags)>,
    media: &str,
) -> Vec<(i32, ShelfTags)> {
    let only_ids: Vec<i32> = ids.iter().map(|(id, _)| *id).collect();
    let kinds: &[&str] = if media == "tv" { &["series", "anime"] } else { &["movie"] };
    let fresh: Vec<(i32, Uuid)> = sqlx::query_as(
        r#"
        SELECT t.tmdb_id, t.id FROM titles t
        JOIN ratings r ON r.title_id = t.id
        WHERE t.tmdb_id = ANY($1) AND t.kind = ANY($2)
          AND r.updated_at > now() - interval '24 hours'
        "#,
    )
    .bind(&only_ids)
    .bind(kinds)
    .fetch_all(&ctx.pool)
    .await
    .unwrap_or_default();
    let fresh: std::collections::HashMap<i32, Uuid> = fresh.into_iter().collect();
    let mut todo = Vec::with_capacity(ids.len());
    for (id, tags) in ids {
        match fresh.get(&id) {
            Some(title_id) => {
                if let Err(e) = mark_shelf_tags(ctx, *title_id, tags).await {
                    warn!(tmdb_id = id, error = %e, "shelf tag update failed");
                }
            }
            None => todo.push((id, tags)),
        }
    }
    todo
}

/// Stamp titles already in the catalog as on this list; returns the ids still
/// to download.
async fn tag_known_titles(ctx: &IngestContext, ids: &[i32], media: &str, tags: ShelfTags) -> Vec<i32> {
    let kinds: &[&str] = if media == "tv" { &["series", "anime"] } else { &["movie"] };
    let known: Vec<(i32, Uuid)> = sqlx::query_as(
        "SELECT tmdb_id, id FROM titles WHERE tmdb_id = ANY($1) AND kind = ANY($2)",
    )
    .bind(ids)
    .bind(kinds)
    .fetch_all(&ctx.pool)
    .await
    .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    for (tmdb_id, title_id) in known {
        seen.insert(tmdb_id);
        if let Err(e) = mark_shelf_tags(ctx, title_id, tags).await {
            warn!(tmdb_id, error = %e, "shelf tag update failed");
        }
    }
    ids.iter().copied().filter(|id| !seen.contains(id)).collect()
}

async fn shelf_has_more_remote(
    ctx: &IngestContext,
    shelf: &str,
    kind: Option<&str>,
) -> Result<bool> {
    let medias: Vec<&str> = match kind {
        Some("movie") => vec!["movie"],
        Some("series") => vec!["tv"],
        // No anime list (anime in TMDB's TV list is stored as a series).
        Some("anime") => vec![],
        _ => vec!["movie", "tv"],
    };
    for media in medias {
        let max_page = db::tmdb_shelf_max_page(&ctx.pool, shelf, media).await?;
        let total = db::tmdb_shelf_total_pages(&ctx.pool, shelf, media).await?;
        if max_page > 0 && total > max_page && max_page < TMDB_LIST_MAX_PAGES {
            return Ok(true);
        }
        // Never synced this shelf yet — treat as "more available" so first scroll can fetch.
        if max_page == 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn ensure_shelf_media_pages(
    ctx: &IngestContext,
    shelf: &str,
    media: &str,
    needed_page: i32,
) -> Result<()> {
    let Some(path) = canonical_shelf_path(shelf, media) else {
        return Ok(());
    };
    let tags = ShelfTags::from_path(path);
    // From the top: pages go stale after 12 h (see tmdb_shelf_page_synced), and
    // deep pages were never refreshed once fetched.
    let mut page = 1;
    let known_total = db::tmdb_shelf_total_pages(&ctx.pool, shelf, media).await?;
    let mut total_cap = if known_total > 0 {
        known_total.min(TMDB_LIST_MAX_PAGES)
    } else {
        TMDB_LIST_MAX_PAGES
    };

    while page <= needed_page && page <= total_cap {
        if db::tmdb_shelf_page_synced(&ctx.pool, shelf, media, page).await? {
            page += 1;
            continue;
        }
        info!(shelf, media, page, path, "lazy-fetching TMDB shelf page");
        let ids = fetch_list_page_ids(ctx, path, false, page).await?;
        let (page_ids, total_pages) = ids;
        total_cap = total_pages.min(TMDB_LIST_MAX_PAGES);
        let _ = db::record_tmdb_shelf_items(
            &ctx.pool,
            shelf,
            media,
            page,
            TMDB_LIST_PAGE_SIZE,
            &page_ids,
        )
        .await;
        let _ = db::record_tmdb_shelf_page(
            &ctx.pool,
            shelf,
            media,
            page,
            total_cap,
            page_ids.len() as i32,
        )
        .await;
        if page_ids.is_empty() {
            break;
        }

        // Titles already here only get the tag; never download them again.
        let new_ids = tag_known_titles(ctx, &page_ids, media, tags).await;

        // Ingest the new titles (detail + shelf tag) so catalog can return them.
        stream::iter(new_ids)
            .map(|id| {
                let ctx = ctx.clone();
                async move {
                    let result = if media == "tv" {
                        match fetch_details_tv(&ctx, id).await {
                            Ok(d) => upsert_tv(&ctx, d).await,
                            Err(e) => Err(e),
                        }
                    } else {
                        match fetch_details_movie(&ctx, id).await {
                            Ok(d) => upsert_movie(&ctx, d).await,
                            Err(e) => Err(e),
                        }
                    };
                    match result {
                        Ok(Some(title_id)) => {
                            if let Err(e) = mark_shelf_tags(&ctx, title_id, tags).await {
                                warn!(tmdb_id = id, error = %e, "shelf tag update failed");
                            } else if let Err(e) = reindex(&ctx, title_id).await {
                                debug!(tmdb_id = id, error = %e, "meili reindex skipped");
                            }
                        }
                        Ok(None) => {}
                        Err(e) => warn!(tmdb_id = id, media, error = %e, "lazy shelf ingest failed"),
                    }
                }
            })
            .buffer_unordered(TMDB_CONCURRENCY.min(6))
            .collect::<Vec<_>>()
            .await;

        if page >= total_cap {
            break;
        }
        page += 1;
    }
    Ok(())
}

/// Returns the page's ids and TMDB's full page count; callers apply their own
/// page limit (shelves stop at `TMDB_LIST_MAX_PAGES`, Discover scrolling at
/// `TMDB_DISCOVER_MAX_PAGES`).
async fn fetch_list_page_ids(
    ctx: &IngestContext,
    path: &str,
    lang_filter: bool,
    page: i32,
) -> Result<(Vec<i32>, i32)> {
    let locale = tmdb_locale(ctx);
    let lang_q = if lang_filter {
        original_language_query(ctx)
    } else {
        String::new()
    };
    let sep = if path.contains('?') { '&' } else { '?' };
    let url = format!(
        "{TMDB}{path}{sep}api_key={}&language={locale}&page={page}{lang_q}",
        ctx.config.tmdb_key()
    );
    if path.contains("/tv") || path.contains("trending/tv") {
        let page_data: Page<TvListItem> = get_json(ctx, &url).await?;
        let ids = page_data
            .results
            .into_iter()
            .filter(|m| m.adult != Some(true))
            .map(|m| m.id)
            .collect();
        let total = page_data
            .total_pages
            .unwrap_or(1)
            .max(1);
        Ok((ids, total))
    } else {
        let page_data: Page<MovieListItem> = get_json(ctx, &url).await?;
        let ids = page_data
            .results
            .into_iter()
            .filter(|m| m.adult != Some(true))
            .map(|m| m.id)
            .collect();
        let total = page_data
            .total_pages
            .unwrap_or(1)
            .max(1);
        Ok((ids, total))
    }
}

async fn fetch_details_movie(ctx: &IngestContext, id: i32) -> Result<MovieDetails> {
    let locale = tmdb_locale(ctx);
    let img_lang = image_language_param(ctx);
    let url = format!(
        "{TMDB}/movie/{id}?api_key={}&language={locale}&append_to_response=videos,images,credits,release_dates,keywords,translations,alternative_titles&include_image_language={img_lang}",
        ctx.config.tmdb_key()
    );
    let mut d: MovieDetails = get_json(ctx, &url).await?;
    (d.title, d.overview) = english_text(&d.title, d.overview.as_deref(), d.translations.as_ref(), d.alternative_titles.as_ref());
    Ok(d)
}

async fn fetch_details_tv(ctx: &IngestContext, id: i32) -> Result<TvDetails> {
    let locale = tmdb_locale(ctx);
    let img_lang = image_language_param(ctx);
    let url = format!(
        "{TMDB}/tv/{id}?api_key={}&language={locale}&append_to_response=videos,external_ids,images,credits,aggregate_credits,content_ratings,keywords,translations,alternative_titles&include_image_language={img_lang}",
        ctx.config.tmdb_key()
    );
    let mut d: TvDetails = get_json(ctx, &url).await?;
    (d.name, d.overview) = english_text(&d.name, d.overview.as_deref(), d.translations.as_ref(), d.alternative_titles.as_ref());
    Ok(d)
}

async fn upsert_movie(ctx: &IngestContext, details: MovieDetails) -> Result<Option<Uuid>> {
    upsert_movie_opts(ctx, details, true).await
}

/// `respect_language = false` for titles the user asked for by name or id:
/// the preferred-language lock shapes browsing, it must not hide a search hit.
async fn upsert_movie_opts(
    ctx: &IngestContext,
    details: MovieDetails,
    respect_language: bool,
) -> Result<Option<Uuid>> {
    let rating = certification_from_releases(details.release_dates.as_ref());
    if let Some(reason) = explicit_reason(
        details.adult,
        details.genres.as_deref().unwrap_or(&[]),
        details.keywords.as_ref(),
        rating.as_deref(),
    ) {
        // Also drop it if an earlier sync stored it.
        let removed = purge_tmdb_title(ctx, details.id, "movie").await?;
        info!(tmdb_id = details.id, reason, removed, "blocked explicit movie");
        return Ok(None);
    }
    if details
        .release_date
        .as_deref()
        .is_some_and(crate::content_filter::is_unreleased_date)
    {
        debug!(tmdb_id = details.id, "skipping unreleased movie");
        return Ok(None);
    }
    if respect_language && !accepts_original_language(ctx, details.original_language.as_deref()) {
        debug!(
            tmdb_id = details.id,
            lang = ?details.original_language,
            "skipping movie outside preferred languages"
        );
        return Ok(None);
    }
    let year = year_from(&details.release_date);
    let synopsis = details.overview.clone();
    let id = upsert_title(
        ctx,
        "movie",
        &details.title,
        details.original_title.as_deref(),
        synopsis.as_deref(),
        details.overview.as_deref(),
        year,
        details.runtime,
        details.poster_path.as_deref(),
        details.backdrop_path.as_deref(),
        Some(details.id),
        details.imdb_id.as_deref(),
        None,
        None,
        details.original_language.as_deref(),
    )
    .await?;

    replace_genres(ctx, id, details.genres.as_deref().unwrap_or(&[])).await?;
    replace_trailers(ctx, id, details.videos.as_ref()).await?;
    apply_extra_art(ctx, id, details.images.as_ref()).await?;
    replace_people(ctx, id, details.credits.as_ref()).await?;
    apply_content_rating(ctx, id, rating).await?;
    mark_content_checked(ctx, id).await?;
    apply_released_at(ctx, id, details.release_date.as_deref()).await?;
    upsert_ratings(
        ctx,
        id,
        details.vote_average,
        details.vote_count,
        None,
        None,
        None,
        None,
        None,
        details.popularity,
    )
    .await?;
    reindex(ctx, id).await?;
    Ok(Some(id))
}

async fn upsert_tv(ctx: &IngestContext, details: TvDetails) -> Result<Option<Uuid>> {
    upsert_tv_opts(ctx, details, true).await
}

async fn upsert_tv_opts(
    ctx: &IngestContext,
    details: TvDetails,
    respect_language: bool,
) -> Result<Option<Uuid>> {
    let rating = certification_from_tv(details.content_ratings.as_ref());
    if let Some(reason) = explicit_reason(
        details.adult,
        details.genres.as_deref().unwrap_or(&[]),
        details.keywords.as_ref(),
        rating.as_deref(),
    ) {
        let removed = purge_tmdb_title(ctx, details.id, "series").await?;
        info!(tmdb_id = details.id, reason, removed, "blocked explicit series");
        return Ok(None);
    }
    if details
        .first_air_date
        .as_deref()
        .is_some_and(crate::content_filter::is_unreleased_date)
    {
        debug!(tmdb_id = details.id, "skipping unreleased series");
        return Ok(None);
    }
    if respect_language && !accepts_original_language(ctx, details.original_language.as_deref()) {
        debug!(
            tmdb_id = details.id,
            lang = ?details.original_language,
            "skipping series outside preferred languages"
        );
        return Ok(None);
    }
    let year = year_from(&details.first_air_date);
    let runtime = details
        .episode_run_time
        .as_ref()
        .and_then(|v| v.first().copied());

    let imdb_id = details
        .external_ids
        .as_ref()
        .and_then(|e| e.imdb_id.clone());

    let tmdb_tv_id = details.id;
    let id = upsert_title(
        ctx,
        "series",
        &details.name,
        details.original_name.as_deref(),
        details.overview.as_deref(),
        details.overview.as_deref(),
        year,
        runtime,
        details.poster_path.as_deref(),
        details.backdrop_path.as_deref(),
        Some(details.id),
        imdb_id.as_deref(),
        None,
        None,
        details.original_language.as_deref(),
    )
    .await?;

    replace_genres(ctx, id, details.genres.as_deref().unwrap_or(&[])).await?;
    replace_trailers(ctx, id, details.videos.as_ref()).await?;
    apply_extra_art(ctx, id, details.images.as_ref()).await?;
    replace_people(
        ctx,
        id,
        pick_credits(details.credits.as_ref(), details.aggregate_credits.as_ref()),
    )
    .await?;
    apply_content_rating(ctx, id, rating).await?;
    mark_content_checked(ctx, id).await?;
    apply_released_at(ctx, id, details.first_air_date.as_deref()).await?;
    upsert_ratings(
        ctx,
        id,
        details.vote_average,
        details.vote_count,
        None,
        None,
        None,
        None,
        None,
        details.popularity,
    )
    .await?;

    if let Some(seasons) = details.seasons {
        let season_jobs: Vec<_> = seasons
            .into_iter()
            .filter(|s| s.season_number >= 0)
            .collect();
        stream::iter(season_jobs)
            .map(|season| {
                let ctx = ctx.clone();
                async move {
                    match upsert_season(&ctx, id, &season).await {
                        Ok(season_id) => {
                            if let Err(e) =
                                sync_season_episodes(&ctx, tmdb_tv_id, season.season_number, season_id)
                                    .await
                            {
                                warn!(
                                    tmdb_id = tmdb_tv_id,
                                    season = season.season_number,
                                    error = %e,
                                    "season episodes failed"
                                );
                            }
                        }
                        Err(e) => warn!(
                            tmdb_id = tmdb_tv_id,
                            season = season.season_number,
                            error = %e,
                            "season upsert failed"
                        ),
                    }
                }
            })
            .buffer_unordered(6)
            .collect::<Vec<_>>()
            .await;
    }

    reindex(ctx, id).await?;
    Ok(Some(id))
}

async fn sync_season_episodes(
    ctx: &IngestContext,
    tmdb_tv_id: i32,
    season_number: i32,
    season_id: Uuid,
) -> Result<()> {
    let locale = tmdb_locale(ctx);
    let url = format!(
        "{TMDB}/tv/{tmdb_tv_id}/season/{season_number}?api_key={}&language={locale}",
        ctx.config.tmdb_key()
    );
    let details: SeasonDetails = get_json(ctx, &url).await?;
    for ep in details.episodes.unwrap_or_default() {
        sqlx::query(
            r#"
            INSERT INTO episodes (season_id, episode_number, name, overview, still_path, air_date, runtime, tmdb_episode_id)
            VALUES ($1, $2, $3, $4, $5, $6::date, $7, $8)
            ON CONFLICT (season_id, episode_number) DO UPDATE SET
                name = EXCLUDED.name,
                overview = EXCLUDED.overview,
                still_path = EXCLUDED.still_path,
                air_date = EXCLUDED.air_date,
                runtime = EXCLUDED.runtime,
                tmdb_episode_id = EXCLUDED.tmdb_episode_id
            "#,
        )
        .bind(season_id)
        .bind(ep.episode_number)
        .bind(ep.name)
        .bind(ep.overview)
        .bind(ep.still_path)
        .bind(ep.air_date)
        .bind(ep.runtime)
        .bind(ep.id)
        .execute(&ctx.pool)
        .await?;
    }
    Ok(())
}

async fn upsert_season(ctx: &IngestContext, title_id: Uuid, season: &TmdbSeason) -> Result<Uuid> {
    let row: (Uuid,) = sqlx::query_as(
        r#"
        INSERT INTO seasons (title_id, season_number, name, overview, poster_path, air_date, episode_count, tmdb_season_id)
        VALUES ($1, $2, $3, $4, $5, $6::date, $7, $8)
        ON CONFLICT (title_id, season_number) DO UPDATE SET
            name = EXCLUDED.name,
            overview = EXCLUDED.overview,
            poster_path = EXCLUDED.poster_path,
            air_date = EXCLUDED.air_date,
            episode_count = EXCLUDED.episode_count,
            tmdb_season_id = EXCLUDED.tmdb_season_id
        RETURNING id
        "#,
    )
    .bind(title_id)
    .bind(season.season_number)
    .bind(&season.name)
    .bind(&season.overview)
    .bind(&season.poster_path)
    .bind(&season.air_date)
    .bind(season.episode_count)
    .bind(season.id)
    .fetch_one(&ctx.pool)
    .await?;
    Ok(row.0)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn upsert_title(
    ctx: &IngestContext,
    kind: &str,
    title: &str,
    original_title: Option<&str>,
    synopsis: Option<&str>,
    description: Option<&str>,
    year: Option<i32>,
    runtime_minutes: Option<i32>,
    poster_path: Option<&str>,
    backdrop_path: Option<&str>,
    tmdb_id: Option<i32>,
    imdb_id: Option<&str>,
    anilist_id: Option<i32>,
    mal_id: Option<i32>,
    original_language: Option<&str>,
) -> Result<Uuid> {
    let mut existing: Option<(Uuid,)> = if let Some(tmdb_id) = tmdb_id {
        // TMDB movie/TV namespaces reuse integers — always scope by kind.
        sqlx::query_as("SELECT id FROM titles WHERE tmdb_id = $1 AND kind = $2")
            .bind(tmdb_id)
            .bind(kind)
            .fetch_optional(&ctx.pool)
            .await?
    } else {
        None
    };
    if existing.is_none() {
        if let Some(imdb_id) = imdb_id.filter(|s| !s.is_empty()) {
            existing = sqlx::query_as("SELECT id FROM titles WHERE imdb_id = $1 AND kind = $2")
                .bind(imdb_id)
                .bind(kind)
                .fetch_optional(&ctx.pool)
                .await?;
        }
    }
    // Merge into legacy catalog rows (YTS/TVMaze) that lack tmdb_id.
    if existing.is_none() {
        existing = sqlx::query_as(
            r#"
            SELECT id FROM titles
            WHERE kind = $1
              AND lower(title) = lower($2)
              AND ($3::int IS NULL OR year IS NULL OR year = $3)
            ORDER BY CASE WHEN tmdb_id IS NULL THEN 0 ELSE 1 END, updated_at DESC
            LIMIT 1
            "#,
        )
        .bind(kind)
        .bind(title)
        .bind(year)
        .fetch_optional(&ctx.pool)
        .await?;
    }

    if let Some((id,)) = existing {
        sqlx::query(
            r#"
            UPDATE titles SET
                kind = $2, title = $3,
                original_title = COALESCE($4, original_title),
                synopsis = COALESCE($5, synopsis),
                description = COALESCE($6, description),
                year = COALESCE($7, year),
                runtime_minutes = COALESCE($8, runtime_minutes),
                poster_path = COALESCE($9, poster_path),
                backdrop_path = COALESCE($10, backdrop_path),
                tmdb_id = COALESCE($11, tmdb_id),
                imdb_id = COALESCE($12, imdb_id), anilist_id = COALESCE($13, anilist_id),
                mal_id = COALESCE($14, mal_id),
                original_language = COALESCE($15, original_language),
                last_synced_at = now()
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(kind)
        .bind(title)
        .bind(original_title)
        .bind(synopsis)
        .bind(description)
        .bind(year)
        .bind(runtime_minutes)
        .bind(poster_path)
        .bind(backdrop_path)
        .bind(tmdb_id)
        .bind(imdb_id)
        .bind(anilist_id)
        .bind(mal_id)
        .bind(original_language)
        .execute(&ctx.pool)
        .await?;
        return Ok(id);
    }

    let row: (Uuid,) = sqlx::query_as(
        r#"
        INSERT INTO titles (
            kind, title, original_title, synopsis, description, year, runtime_minutes,
            poster_path, backdrop_path, tmdb_id, imdb_id, anilist_id, mal_id,
            original_language, last_synced_at
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14, now())
        RETURNING id
        "#,
    )
    .bind(kind)
    .bind(title)
    .bind(original_title)
    .bind(synopsis)
    .bind(description)
    .bind(year)
    .bind(runtime_minutes)
    .bind(poster_path)
    .bind(backdrop_path)
    .bind(tmdb_id)
    .bind(imdb_id)
    .bind(anilist_id)
    .bind(mal_id)
    .bind(original_language)
    .fetch_one(&ctx.pool)
    .await?;
    Ok(row.0)
}

fn pick_image<'a>(images: &'a [TmdbImage], prefer_text: bool, wanted: &[String]) -> Option<&'a TmdbImage> {
    let mut scored: Vec<(i32, &'a TmdbImage)> = images
        .iter()
        .map(|img| {
            let lang = img.iso_639_1.as_deref().unwrap_or("");
            let lang_score = language_match_score(wanted, Some(lang));
            let text_bonus = if prefer_text && !lang.is_empty() { 1 } else { 0 };
            let votes = (img.vote_average.unwrap_or(0.0) * 100.0) as i32;
            (lang_score * 10_000 + text_bonus * 1_000 + votes, img)
        })
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored.first().map(|(_, img)| *img)
}

/// Banner backdrops: preferred language first, then textless, then anything — highest votes.
fn pick_banner_backdrop<'a>(images: &'a [TmdbImage], wanted: &[String]) -> Option<&'a TmdbImage> {
    let mut scored: Vec<(i32, &'a TmdbImage)> = images
        .iter()
        .map(|img| {
            let lang = img.iso_639_1.as_deref().unwrap_or("");
            let lang_score = language_match_score(wanted, Some(lang));
            let votes = (img.vote_average.unwrap_or(0.0) * 100.0) as i32;
            (lang_score * 10_000 + votes, img)
        })
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored.first().map(|(_, img)| *img)
}

fn certification_from_releases(dates: Option<&ReleaseDateResults>) -> Option<String> {
    let results = dates?.results.as_ref()?;
    let us = results.iter().find(|c| c.iso_3166_1.as_deref() == Some("US"));
    let pick = |country: &ReleaseDateCountry| {
        country.release_dates.as_ref()?.iter().find_map(|d| {
            d.certification
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
    };
    us.and_then(pick).or_else(|| results.iter().find_map(pick))
}

fn certification_from_tv(ratings: Option<&TvRatingResults>) -> Option<String> {
    let results = ratings?.results.as_ref()?;
    let pick = |row: &TvRating| {
        row.rating
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    results
        .iter()
        .find(|c| c.iso_3166_1.as_deref() == Some("US"))
        .and_then(pick)
        .or_else(|| results.iter().find_map(pick))
}

pub(crate) async fn apply_content_rating(
    ctx: &IngestContext,
    title_id: Uuid,
    rating: Option<String>,
) -> Result<()> {
    let Some(rating) = rating.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    if crate::content_filter::is_blocked_content_rating(&rating) {
        // Explicit adult rating — drop the title entirely.
        sqlx::query("DELETE FROM titles WHERE id = $1")
            .bind(title_id)
            .execute(&ctx.pool)
            .await?;
        forget_titles(ctx, &[title_id]).await;
        return Ok(());
    }
    sqlx::query(
        r#"
        UPDATE titles SET content_rating = COALESCE($2, content_rating)
        WHERE id = $1
        "#,
    )
    .bind(title_id)
    .bind(&rating)
    .execute(&ctx.pool)
    .await?;
    Ok(())
}

/// Store theatrical / first-air date for Popcorn Time–style "Last added" sorting.
pub(crate) async fn apply_released_at(
    ctx: &IngestContext,
    title_id: Uuid,
    raw: Option<&str>,
) -> Result<()> {
    let Some(raw) = raw.map(str::trim).filter(|s| s.len() >= 8) else {
        return Ok(());
    };
    // TMDB dates are YYYY-MM-DD; reject partial years.
    if raw.len() < 10 {
        return Ok(());
    }
    sqlx::query(
        r#"
        UPDATE titles
        SET released_at = COALESCE($2::date, released_at)
        WHERE id = $1
        "#,
    )
    .bind(title_id)
    .bind(raw)
    .execute(&ctx.pool)
    .await?;
    Ok(())
}

async fn mark_shelf_tags(ctx: &IngestContext, title_id: Uuid, tags: ShelfTags) -> Result<()> {
    if !tags.trending && !tags.popular && !tags.fresh {
        return Ok(());
    }
    sqlx::query(
        r#"
        UPDATE titles SET
            list_trending_at = CASE WHEN $2 THEN now() ELSE list_trending_at END,
            list_popular_at  = CASE WHEN $3 THEN now() ELSE list_popular_at END,
            list_fresh_at    = CASE WHEN $4 THEN now() ELSE list_fresh_at END
        WHERE id = $1
        "#,
    )
    .bind(title_id)
    .bind(tags.trending)
    .bind(tags.popular)
    .bind(tags.fresh)
    .execute(&ctx.pool)
    .await?;
    Ok(())
}

async fn apply_extra_art(ctx: &IngestContext, title_id: Uuid, images: Option<&TmdbImages>) -> Result<()> {
    let Some(images) = images else { return Ok(()) };
    let wanted: Vec<String> = ART_LANGUAGES.iter().map(|c| c.to_string()).collect();
    let logo = images.logos.as_ref().and_then(|v| pick_image(v, true, &wanted));
    // Hero banners: English backdrops, then textless, by vote average.
    let backdrop = images
        .backdrops
        .as_ref()
        .and_then(|v| pick_banner_backdrop(v, &wanted));
    let thumb = images
        .backdrops
        .as_ref()
        .and_then(|v| pick_image(v, true, &wanted))
        .or(backdrop);
    sqlx::query(
        r#"
        UPDATE titles SET
            logo_path = COALESCE($2, logo_path),
            thumb_path = COALESCE($3, thumb_path),
            backdrop_path = COALESCE($4, backdrop_path)
        WHERE id = $1
        "#,
    )
    .bind(title_id)
    .bind(logo.map(|img| img.file_path.as_str()))
    .bind(thumb.map(|img| img.file_path.as_str()))
    .bind(backdrop.map(|img| img.file_path.as_str()))
    .execute(&ctx.pool)
    .await?;
    Ok(())
}

fn pick_credits<'a>(credits: Option<&'a TmdbCredits>, aggregate: Option<&'a TmdbCredits>) -> Option<&'a TmdbCredits> {
    let agg_len = aggregate.and_then(|c| c.cast.as_ref()).map(|v| v.len()).unwrap_or(0);
    let cred_len = credits.and_then(|c| c.cast.as_ref()).map(|v| v.len()).unwrap_or(0);
    if agg_len >= cred_len && agg_len > 0 {
        aggregate
    } else {
        credits.or(aggregate)
    }
}

fn cast_character(member: &TmdbCast) -> Option<String> {
    member
        .character
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            member.roles.as_ref()?.iter().find_map(|role| {
                role.character
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            })
        })
}

fn crew_job(member: &TmdbCrew) -> Option<String> {
    member
        .job
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            member.jobs.as_ref()?.iter().find_map(|job| {
                job.job
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            })
        })
}

pub(crate) struct CreditPerson {
    pub tmdb_person_id: Option<i32>,
    pub name: String,
    pub character: Option<String>,
    pub job: Option<String>,
    pub department: &'static str,
    pub profile_path: Option<String>,
    pub sort_order: i32,
}

pub(crate) async fn replace_credit_people(
    ctx: &IngestContext,
    title_id: Uuid,
    people: &[CreditPerson],
) -> Result<()> {
    sqlx::query("DELETE FROM title_people WHERE title_id = $1")
        .bind(title_id)
        .execute(&ctx.pool)
        .await?;
    for person in people {
        sqlx::query(
            r#"
            INSERT INTO title_people (title_id, name, character, job, department, profile_path, sort_order, tmdb_person_id)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            "#,
        )
        .bind(title_id)
        .bind(&person.name)
        .bind(&person.character)
        .bind(&person.job)
        .bind(person.department)
        .bind(&person.profile_path)
        .bind(person.sort_order)
        .bind(person.tmdb_person_id)
        .execute(&ctx.pool)
        .await?;
    }
    Ok(())
}

async fn replace_people(ctx: &IngestContext, title_id: Uuid, credits: Option<&TmdbCredits>) -> Result<()> {
    let Some(credits) = credits else { return Ok(()) };
    let mut people = Vec::new();
    for member in credits.cast.as_deref().unwrap_or(&[]).iter().take(12) {
        let Some(name) = member.name.as_deref().filter(|n| !n.is_empty()) else { continue };
        people.push(CreditPerson {
            tmdb_person_id: member.id,
            name: name.to_string(),
            character: cast_character(member),
            job: None,
            department: "cast",
            profile_path: member.profile_path.clone(),
            sort_order: member.order.unwrap_or(people.len() as i32),
        });
    }
    let mut crew_order = 0i32;
    for member in credits.crew.as_deref().unwrap_or(&[]) {
        let Some(job) = crew_job(member) else { continue };
        if !matches!(
            job.as_str(),
            "Director" | "Writer" | "Screenplay" | "Creator" | "Executive Producer" | "Producer"
        ) {
            continue;
        }
        let Some(name) = member.name.as_deref().filter(|n| !n.is_empty()) else { continue };
        people.push(CreditPerson {
            tmdb_person_id: member.id,
            name: name.to_string(),
            character: None,
            job: Some(job),
            department: "crew",
            profile_path: member.profile_path.clone(),
            sort_order: crew_order,
        });
        crew_order += 1;
        if crew_order >= 8 {
            break;
        }
    }
    replace_credit_people(ctx, title_id, &people).await
}

async fn replace_genres(ctx: &IngestContext, title_id: Uuid, genres: &[Genre]) -> Result<()> {
    let names: Vec<String> = genres.iter().map(|g| g.name.clone()).collect();
    replace_genre_names(ctx, title_id, &names).await
}

pub(crate) async fn replace_genre_names(
    ctx: &IngestContext,
    title_id: Uuid,
    names: &[String],
) -> Result<()> {
    sqlx::query("DELETE FROM title_genres WHERE title_id = $1")
        .bind(title_id)
        .execute(&ctx.pool)
        .await?;
    for name in names {
        let name = name.trim();
        if name.is_empty() || crate::content_filter::is_blocked_genre(name) {
            continue;
        }
        let (genre_id,): (Uuid,) = sqlx::query_as(
            r#"
            INSERT INTO genres (name) VALUES ($1)
            ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name
            RETURNING id
            "#,
        )
        .bind(name)
        .fetch_one(&ctx.pool)
        .await?;
        sqlx::query(
            "INSERT INTO title_genres (title_id, genre_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(title_id)
        .bind(genre_id)
        .execute(&ctx.pool)
        .await?;
    }
    Ok(())
}

async fn replace_trailers(ctx: &IngestContext, title_id: Uuid, videos: Option<&VideoResults>) -> Result<()> {
    let Some(videos) = videos else { return Ok(()) };
    let wanted = preferred_codes(ctx);

    // Prefer preferred-language Trailer > Teaser; highest size wins. Keep exactly one.
    let mut best: Option<&Video> = None;
    let mut best_score: (i32, i32, i32) = (-1, -1, -1); // (lang, kind_rank, size)
    for v in &videos.results {
        if !v.site.eq_ignore_ascii_case("YouTube") {
            continue;
        }
        let kind = v.kind.as_deref().unwrap_or("");
        let kind_rank = if kind.eq_ignore_ascii_case("Trailer") {
            2
        } else if kind.eq_ignore_ascii_case("Teaser") {
            1
        } else {
            continue;
        };
        if v.size.unwrap_or(0) > 0 && v.size.unwrap_or(0) < 720 {
            continue;
        }
        if v.name.to_ascii_lowercase().contains("mobile") {
            continue;
        }
        // When languages are locked, skip trailers in other languages.
        let lang_score = language_match_score(&wanted, v.iso_639_1.as_deref());
        if !wanted.is_empty() && lang_score == 0 {
            continue;
        }
        let size = v.size.unwrap_or(0);
        let score = (lang_score, kind_rank, size);
        if score > best_score {
            best_score = score;
            best = Some(v);
        }
    }

    // Fallback: if nothing matched preferred language, take best Trailer/Teaser of any language.
    if best.is_none() && !wanted.is_empty() {
        for v in &videos.results {
            if !v.site.eq_ignore_ascii_case("YouTube") {
                continue;
            }
            let kind = v.kind.as_deref().unwrap_or("");
            let kind_rank = if kind.eq_ignore_ascii_case("Trailer") {
                2
            } else if kind.eq_ignore_ascii_case("Teaser") {
                1
            } else {
                continue;
            };
            if v.size.unwrap_or(0) > 0 && v.size.unwrap_or(0) < 720 {
                continue;
            }
            if v.name.to_ascii_lowercase().contains("mobile") {
                continue;
            }
            let size = v.size.unwrap_or(0);
            let score = (0, kind_rank, size);
            if score > best_score {
                best_score = score;
                best = Some(v);
            }
        }
    }

    sqlx::query("DELETE FROM trailers WHERE title_id = $1")
        .bind(title_id)
        .execute(&ctx.pool)
        .await?;

    if let Some(v) = best {
        sqlx::query(
            r#"
            INSERT INTO trailers (title_id, name, youtube_key, site, size)
            VALUES ($1, $2, $3, $4, $5)
            "#,
        )
        .bind(title_id)
        .bind(&v.name)
        .bind(&v.key)
        .bind(&v.site)
        .bind(v.size)
        .execute(&ctx.pool)
        .await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_ratings(
    ctx: &IngestContext,
    title_id: Uuid,
    tmdb_vote_average: Option<f64>,
    tmdb_vote_count: Option<i32>,
    imdb_rating: Option<f64>,
    imdb_votes: Option<i32>,
    anilist_score: Option<f64>,
    anilist_popularity: Option<i32>,
    rt_score: Option<i32>,
    tmdb_popularity: Option<f64>,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO ratings (
            title_id, tmdb_vote_average, tmdb_vote_count, imdb_rating, imdb_votes,
            anilist_score, anilist_popularity, rt_score, tmdb_popularity, updated_at
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9, now())
        ON CONFLICT (title_id) DO UPDATE SET
            tmdb_vote_average = COALESCE(EXCLUDED.tmdb_vote_average, ratings.tmdb_vote_average),
            tmdb_vote_count = COALESCE(EXCLUDED.tmdb_vote_count, ratings.tmdb_vote_count),
            imdb_rating = COALESCE(EXCLUDED.imdb_rating, ratings.imdb_rating),
            imdb_votes = COALESCE(EXCLUDED.imdb_votes, ratings.imdb_votes),
            anilist_score = COALESCE(EXCLUDED.anilist_score, ratings.anilist_score),
            anilist_popularity = COALESCE(EXCLUDED.anilist_popularity, ratings.anilist_popularity),
            rt_score = COALESCE(EXCLUDED.rt_score, ratings.rt_score),
            tmdb_popularity = COALESCE(EXCLUDED.tmdb_popularity, ratings.tmdb_popularity),
            updated_at = now()
        "#,
    )
    .bind(title_id)
    .bind(tmdb_vote_average)
    .bind(tmdb_vote_count)
    .bind(imdb_rating)
    .bind(imdb_votes)
    .bind(anilist_score)
    .bind(anilist_popularity)
    .bind(rt_score)
    .bind(tmdb_popularity)
    .execute(&ctx.pool)
    .await?;
    Ok(())
}

pub async fn reindex(ctx: &IngestContext, title_id: Uuid) -> Result<()> {
    let row: Option<TitleRow> = sqlx::query_as(
        r#"
        SELECT id, kind, title, original_title, synopsis, description, year, runtime_minutes,
               poster_path, backdrop_path, logo_path, thumb_path, content_rating, tmdb_id, imdb_id, anilist_id,
               mal_id, metadata, created_at, updated_at, last_synced_at
        FROM titles WHERE id = $1
        "#,
    )
    .bind(title_id)
    .fetch_optional(&ctx.pool)
    .await?;
    let Some(row) = row else { return Ok(()) };
    let genres = db::genre_names_for_title(&ctx.pool, title_id).await?;
    let rating: Option<(Option<f64>,)> =
        sqlx::query_as("SELECT tmdb_vote_average FROM ratings WHERE title_id = $1")
            .bind(title_id)
            .fetch_optional(&ctx.pool)
            .await?;
    ctx.search
        .index_title(&row, &genres, rating.and_then(|r| r.0))
        .await?;
    Ok(())
}

/// Fast end-of-sync search rebuild: batch Meili docs without waiting per title.
pub async fn reindex_all_titles(ctx: &IngestContext) -> Result<()> {
    let rows: Vec<TitleRow> = sqlx::query_as(
        r#"
        SELECT id, kind, title, original_title, synopsis, description, year, runtime_minutes,
               poster_path, backdrop_path, logo_path, thumb_path, content_rating, tmdb_id, imdb_id, anilist_id,
               mal_id, metadata, created_at, updated_at, last_synced_at
        FROM titles
        ORDER BY updated_at DESC NULLS LAST
        "#,
    )
    .fetch_all(&ctx.pool)
    .await?;

    let mut batch = Vec::with_capacity(100);
    for row in rows {
        batch.push(crate::search::SearchClient::title_document(&row, &[], None));
        if batch.len() >= 100 {
            ctx.search.index_titles_batch(&batch).await?;
            batch.clear();
        }
    }
    if !batch.is_empty() {
        ctx.search.index_titles_batch(&batch).await?;
    }
    Ok(())
}

fn year_from(date: &Option<String>) -> Option<i32> {
    date.as_ref()
        .and_then(|d| d.get(0..4))
        .and_then(|y| y.parse().ok())
        .filter(|y| *y > 1800)
}

/// Delete a stored TMDB title (and what hangs off it). Returns rows removed.
async fn purge_tmdb_title(ctx: &IngestContext, tmdb_id: i32, kind: &str) -> Result<u64> {
    let ids: Vec<Uuid> =
        sqlx::query_scalar("DELETE FROM titles WHERE tmdb_id = $1 AND kind = $2 RETURNING id")
            .bind(tmdb_id)
            .bind(kind)
            .fetch_all(&ctx.pool)
            .await?;
    forget_titles(ctx, &ids).await;
    Ok(ids.len() as u64)
}

/// After titles are deleted: rows without a foreign key, and search docs.
async fn forget_titles(ctx: &IngestContext, ids: &[Uuid]) {
    if ids.is_empty() {
        return;
    }
    let _ = sqlx::query("DELETE FROM stream_progress WHERE title_id = ANY($1)")
        .bind(ids)
        .execute(&ctx.pool)
        .await;
    for id in ids {
        if let Err(e) = ctx.search.delete_title(*id).await {
            warn!(%id, "search delete failed: {e}");
        }
    }
}

async fn mark_content_checked(ctx: &IngestContext, title_id: Uuid) -> Result<()> {
    sqlx::query("UPDATE titles SET content_checked_at = now() WHERE id = $1")
        .bind(title_id)
        .execute(&ctx.pool)
        .await?;
    Ok(())
}

/// One-time (resumable) re-fetch of every stored title in English. Titles
/// fetched while the text followed the Languages setting kept that language
/// (Hindi titles and descriptions in the carousel). `text_locale` is NULL for
/// those rows and set once a title has been fetched again.
pub async fn relocalize_titles(ctx: &IngestContext) -> Result<()> {
    if ctx.config.tmdb_key().is_empty() {
        return Ok(());
    }
    let mut refreshed = 0u64;
    let mut failed = 0u64;
    let mut after = Uuid::nil();
    loop {
        let batch: Vec<(Uuid, i32, String)> = sqlx::query_as(
            r#"
            SELECT id, tmdb_id, kind FROM titles
            WHERE text_locale IS NULL AND tmdb_id IS NOT NULL
              AND kind IN ('movie', 'series') AND id > $1
            ORDER BY id LIMIT 200
            "#,
        )
        .bind(after)
        .fetch_all(&ctx.pool)
        .await?;
        let Some(last) = batch.last() else { break };
        after = last.0;
        for (id, tmdb_id, kind) in batch {
            match fetch_details_explicit(ctx, tmdb_id, refresh_media(&kind)).await {
                Ok(_) => refreshed += 1,
                // Gone from TMDB: nothing to fetch, don't retry it.
                Err(AppError::Provider(msg)) if msg.contains("404") => {}
                // Left for the next start.
                Err(e) => {
                    failed += 1;
                    debug!(%id, tmdb_id, "re-fetch in English failed: {e}");
                    continue;
                }
            }
            sqlx::query("UPDATE titles SET text_locale = $2 WHERE id = $1")
                .bind(id)
                .bind(TEXT_LOCALE)
                .execute(&ctx.pool)
                .await?;
            if refreshed % 500 == 0 && refreshed > 0 {
                info!(refreshed, failed, "English re-fetch progress");
            }
        }
    }
    // Genres only ever named in the old language are now unused.
    sqlx::query("DELETE FROM genres g WHERE NOT EXISTS (SELECT 1 FROM title_genres tg WHERE tg.genre_id = g.id)")
        .execute(&ctx.pool)
        .await?;
    info!(refreshed, failed, "English re-fetch done");
    Ok(())
}

/// One-time (resumable) cleanup of explicit titles stored before the
/// keyword check existed. Runs at boot: drops titles already flagged by
/// rating / genre, then asks TMDB for the keywords of every stored title
/// not yet checked and removes the erotic / softcore ones.
pub async fn purge_explicit_titles(ctx: &IngestContext) -> Result<()> {
    if ctx.config.tmdb_key().is_empty() {
        return Ok(());
    }
    let sql = format!(
        r#"
        DELETE FROM titles t
        WHERE upper(trim(COALESCE(t.content_rating, ''))) IN ('NC-17', 'NC17', 'XXX', 'AO')
           OR upper(COALESCE(t.content_rating, '')) LIKE '%XXX%'
           OR EXISTS (
                SELECT 1 FROM title_genres tg JOIN genres g ON g.id = tg.genre_id
                WHERE tg.title_id = t.id
                  AND (lower(g.name) IN ({list}) OR lower(g.name) LIKE '%porn%' OR lower(g.name) LIKE '%hentai%')
           )
        RETURNING t.id
        "#,
        list = crate::content_filter::BLOCKED_GENRE_SQL_LIST
    );
    let flagged: Vec<Uuid> = sqlx::query_scalar(&sql).fetch_all(&ctx.pool).await?;
    forget_titles(ctx, &flagged).await;

    let mut checked = 0u64;
    let mut removed = 0u64;
    let mut failed = 0u64;
    let mut done = 0u64;
    let mut after = Uuid::nil();
    loop {
        let batch: Vec<(Uuid, i32, String)> = sqlx::query_as(
            r#"
            SELECT id, tmdb_id, kind FROM titles
            WHERE content_checked_at IS NULL AND tmdb_id IS NOT NULL
              AND kind IN ('movie', 'series') AND id > $1
            ORDER BY id LIMIT 200
            "#,
        )
        .bind(after)
        .fetch_all(&ctx.pool)
        .await?;
        let Some(last) = batch.last() else { break };
        after = last.0;
        for (id, tmdb_id, kind) in batch {
            let media = if kind == "series" { "tv" } else { "movie" };
            let url = format!("{TMDB}/{media}/{tmdb_id}/keywords?api_key={}", ctx.config.tmdb_key());
            match get_json::<TmdbKeywords>(ctx, &url).await {
                Ok(k) if k.names().any(crate::content_filter::is_blocked_keyword) => {
                    sqlx::query("DELETE FROM titles WHERE id = $1").bind(id).execute(&ctx.pool).await?;
                    forget_titles(ctx, &[id]).await;
                    removed += 1;
                }
                Ok(_) => {
                    mark_content_checked(ctx, id).await?;
                    checked += 1;
                }
                // Gone from TMDB: nothing to check against.
                Err(AppError::Provider(msg)) if msg.contains("404") => {
                    mark_content_checked(ctx, id).await?;
                }
                // Left unchecked: retried on the next start.
                Err(e) => {
                    failed += 1;
                    debug!(%id, tmdb_id, "keyword check failed: {e}");
                }
            }
            done += 1;
            if done % 500 == 0 {
                info!(checked, removed, failed, "explicit-content check progress");
            }
        }
    }
    info!(
        flagged = flagged.len(),
        checked,
        removed,
        failed,
        "explicit-content cleanup done"
    );
    Ok(())
}

/// A person's TMDB page for the app: who they are and everything they made.
#[derive(Debug, Clone)]
pub struct PersonPage {
    pub tmdb_id: i32,
    pub name: String,
    pub biography: Option<String>,
    pub birthday: Option<String>,
    pub deathday: Option<String>,
    pub place_of_birth: Option<String>,
    pub known_for: Option<String>,
    pub profile_path: Option<String>,
    /// Newest first; one entry per title with every role they had in it.
    pub acting: Vec<PersonCredit>,
    pub crew: Vec<PersonCredit>,
    /// Credits left out while their content check runs in the background:
    /// ask again shortly for them.
    pub checking: usize,
}

#[derive(Debug, Clone)]
pub struct PersonCredit {
    pub tmdb_id: i32,
    /// "movie" or "series".
    pub kind: &'static str,
    pub title: String,
    /// Characters (acting) or jobs (crew), joined.
    pub role: Option<String>,
    pub date: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub vote_average: Option<f64>,
    /// How many TMDB votes: with popularity, what a person is known for.
    pub vote_count: i32,
    pub popularity: f64,
    /// The catalog title, when it is in the catalog already.
    pub title_id: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
struct TmdbPerson {
    id: i32,
    name: String,
    biography: Option<String>,
    birthday: Option<String>,
    deathday: Option<String>,
    place_of_birth: Option<String>,
    known_for_department: Option<String>,
    profile_path: Option<String>,
    #[serde(default)]
    combined_credits: TmdbCombinedCredits,
}

#[derive(Debug, Default, Deserialize)]
struct TmdbCombinedCredits {
    #[serde(default)]
    cast: Vec<TmdbPersonCredit>,
    #[serde(default)]
    crew: Vec<TmdbPersonCredit>,
}

#[derive(Debug, Deserialize)]
struct TmdbPersonCredit {
    id: i32,
    media_type: Option<String>,
    title: Option<String>,
    name: Option<String>,
    character: Option<String>,
    job: Option<String>,
    release_date: Option<String>,
    first_air_date: Option<String>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    vote_average: Option<f64>,
    #[serde(default)]
    vote_count: Option<i32>,
    #[serde(default)]
    popularity: Option<f64>,
    #[serde(default)]
    adult: Option<bool>,
    #[serde(default)]
    genre_ids: Vec<i32>,
}

/// TMDB's Talk and News genres: guest spots there aren't filmography.
const PERSON_SKIP_GENRES: &[i32] = &[10767, 10763];

/// One person from TMDB with their full filmography (acting and crew), merged
/// per title, newest first, and matched to catalog titles where present.
pub async fn person_page(ctx: &IngestContext, person_id: i32) -> Result<PersonPage> {
    if ctx.config.tmdb_key().is_empty() {
        return Err(AppError::Message("TMDB is not set up on this server".into()));
    }
    let url = format!(
        "{TMDB}/person/{person_id}?api_key={}&language={}&append_to_response=combined_credits",
        ctx.config.tmdb_key(),
        tmdb_locale(ctx)
    );
    let person: TmdbPerson = get_json(ctx, &url).await?;
    let today = chrono::Utc::now().date_naive().format("%Y-%m-%d").to_string();
    let merge = |credits: Vec<TmdbPersonCredit>, crew: bool| -> Vec<PersonCredit> {
        let mut out: Vec<PersonCredit> = Vec::new();
        let mut at: std::collections::HashMap<(i32, &'static str), usize> = Default::default();
        for c in credits {
            if c.adult == Some(true) || c.genre_ids.iter().any(|g| PERSON_SKIP_GENRES.contains(g)) {
                continue;
            }
            let kind = match c.media_type.as_deref() {
                Some("movie") => "movie",
                Some("tv") => "series",
                _ => continue,
            };
            let Some(title) = c.title.or(c.name).filter(|t| !t.trim().is_empty()) else { continue };
            let role = if crew { c.job } else { c.character }.filter(|r| !r.trim().is_empty());
            // Only what's out: no date (announced) or a future one stays off the page.
            let date = c.release_date.or(c.first_air_date).filter(|d| !d.is_empty());
            if date.as_deref().is_none_or(|d| d > today.as_str()) {
                continue;
            }
            match at.get(&(c.id, kind)) {
                Some(&i) => {
                    if let Some(r) = role {
                        let entry = &mut out[i];
                        match &mut entry.role {
                            Some(roles) if !roles.split(", ").any(|x| x == r) => {
                                roles.push_str(", ");
                                roles.push_str(&r);
                            }
                            Some(_) => {}
                            None => entry.role = Some(r),
                        }
                    }
                }
                None => {
                    at.insert((c.id, kind), out.len());
                    out.push(PersonCredit {
                        tmdb_id: c.id,
                        kind,
                        title,
                        role,
                        date,
                        poster_path: c.poster_path,
                        backdrop_path: c.backdrop_path,
                        vote_average: c.vote_average.filter(|v| *v > 0.0),
                        vote_count: c.vote_count.unwrap_or(0),
                        popularity: c.popularity.unwrap_or(0.0),
                        title_id: None,
                    });
                }
            }
        }
        // Newest first; undated (often announced) ones first of all.
        out.sort_by(|a, b| match (&a.date, &b.date) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => y.cmp(x),
        });
        out
    };
    let mut acting = merge(person.combined_credits.cast, false);
    let mut crew = merge(person.combined_credits.crew, true);

    // Which of these the catalog already has, to open them directly.
    let movies: Vec<i32> = acting.iter().chain(&crew).filter(|c| c.kind == "movie").map(|c| c.tmdb_id).collect();
    let series: Vec<i32> = acting.iter().chain(&crew).filter(|c| c.kind == "series").map(|c| c.tmdb_id).collect();
    let rows: Vec<(Uuid, i32, String)> = sqlx::query_as(
        "SELECT id, tmdb_id, kind FROM titles
         WHERE (kind = 'movie' AND tmdb_id = ANY($1))
            OR (kind IN ('series', 'anime') AND tmdb_id = ANY($2))",
    )
    .bind(&movies)
    .bind(&series)
    .fetch_all(&ctx.pool)
    .await?;
    let known: std::collections::HashMap<(i32, &str), Uuid> = rows
        .iter()
        .map(|(id, tmdb, kind)| ((*tmdb, if kind == "movie" { "movie" } else { "series" }), *id))
        .collect();
    for c in acting.iter_mut().chain(crew.iter_mut()) {
        c.title_id = known.get(&(c.tmdb_id, c.kind)).copied();
    }

    // Catalog titles passed the content checks when they were stored. The
    // rest get the same checks (TMDB's adult flag misses erotic films), which
    // run in the background so the page opens at once: a credit shows only
    // once it has passed, and `checking` says how many are still pending.
    let unchecked: std::collections::HashSet<(i32, bool)> = acting
        .iter()
        .chain(&crew)
        .filter(|c| c.title_id.is_none())
        .map(|c| (c.tmdb_id, c.kind == "movie"))
        .collect();
    let verdicts: std::collections::HashMap<(i32, bool), bool> = {
        let cache = credit_verdicts().lock().await;
        unchecked.iter().filter_map(|k| cache.get(k).map(|v| (*k, *v))).collect()
    };
    let pending: Vec<(i32, bool)> = unchecked.into_iter().filter(|k| !verdicts.contains_key(k)).collect();
    let checking = pending.len();
    if !pending.is_empty() {
        check_credits_in_background(ctx, pending).await;
    }
    let keep = |c: &PersonCredit| {
        c.title_id.is_some() || verdicts.get(&(c.tmdb_id, c.kind == "movie")) == Some(&true)
    };
    acting.retain(keep);
    crew.retain(keep);

    Ok(PersonPage {
        tmdb_id: person.id,
        name: person.name,
        biography: person.biography.filter(|b| !b.trim().is_empty()),
        birthday: person.birthday.filter(|d| !d.is_empty()),
        deathday: person.deathday.filter(|d| !d.is_empty()),
        place_of_birth: person.place_of_birth.filter(|p| !p.trim().is_empty()),
        known_for: person.known_for_department.filter(|k| !k.trim().is_empty()),
        profile_path: person.profile_path,
        acting,
        crew,
        checking,
    })
}

/// Starts content checks for credits no one is checking yet; [person_page]
/// picks up their verdicts on the next request.
async fn check_credits_in_background(ctx: &IngestContext, credits: Vec<(i32, bool)>) {
    static IN_FLIGHT: OnceLock<Mutex<std::collections::HashSet<(i32, bool)>>> = OnceLock::new();
    let in_flight = IN_FLIGHT.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    let fresh: Vec<(i32, bool)> = {
        let mut running = in_flight.lock().await;
        credits.into_iter().filter(|k| running.insert(*k)).collect()
    };
    if fresh.is_empty() {
        return;
    }
    let ctx = ctx.clone();
    tokio::spawn(async move {
        stream::iter(fresh)
            .map(|key: (i32, bool)| {
                let ctx = ctx.clone();
                async move {
                    credit_is_clean(&ctx, key.0, key.1).await;
                    in_flight.lock().await.remove(&key);
                }
            })
            .buffer_unordered(TMDB_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
    });
}

/// Content-check verdicts for filmography credits outside the catalog, so a
/// person's page doesn't re-fetch them on every visit. Errors aren't kept.
fn credit_verdicts() -> &'static Mutex<std::collections::HashMap<(i32, bool), bool>> {
    static CACHE: OnceLock<Mutex<std::collections::HashMap<(i32, bool), bool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Whether a title passes the same hard content checks as an import (adult
/// flag, blocked genres, erotic keywords, explicit rating). False when it
/// fails them or TMDB can't be asked right now.
async fn credit_is_clean(ctx: &IngestContext, tmdb_id: i32, movie: bool) -> bool {
    if let Some(v) = credit_verdicts().lock().await.get(&(tmdb_id, movie)) {
        return *v;
    }
    let key = ctx.config.tmdb_key();
    let verdict = if movie {
        let url = format!("{TMDB}/movie/{tmdb_id}?api_key={key}&append_to_response=keywords,release_dates");
        get_json::<MovieDetails>(ctx, &url).await.map(|d| {
            let rating = certification_from_releases(d.release_dates.as_ref());
            explicit_reason(d.adult, d.genres.as_deref().unwrap_or_default(), d.keywords.as_ref(), rating.as_deref())
                .is_none()
        })
    } else {
        let url = format!("{TMDB}/tv/{tmdb_id}?api_key={key}&append_to_response=keywords,content_ratings");
        get_json::<TvDetails>(ctx, &url).await.map(|d| {
            let rating = certification_from_tv(d.content_ratings.as_ref());
            explicit_reason(d.adult, d.genres.as_deref().unwrap_or_default(), d.keywords.as_ref(), rating.as_deref())
                .is_none()
        })
    };
    match verdict {
        Ok(v) => {
            let mut cache = credit_verdicts().lock().await;
            if cache.len() > 50_000 {
                cache.clear();
            }
            cache.insert((tmdb_id, movie), v);
            v
        }
        Err(e) => {
            debug!(tmdb_id, movie, error = %e, "filmography content check failed");
            false
        }
    }
}

/// The catalog title for a TMDB id, stored first when the catalog doesn't
/// have it yet (opening a credit from a person's filmography).
pub async fn title_for_tmdb(ctx: &IngestContext, tmdb_id: i32, kind: &str) -> Result<Uuid> {
    let kinds: &[&str] = if kind == "movie" { &["movie"] } else { &["series", "anime"] };
    let found: Option<(Uuid,)> = sqlx::query_as("SELECT id FROM titles WHERE tmdb_id = $1 AND kind = ANY($2) LIMIT 1")
        .bind(tmdb_id)
        .bind(kinds)
        .fetch_optional(&ctx.pool)
        .await?;
    if let Some((id,)) = found {
        return Ok(id);
    }
    let id = fetch_details_explicit(ctx, tmdb_id, if kind == "movie" { "movie" } else { "series" }).await?;
    if let Err(e) = reindex(ctx, id).await {
        debug!(tmdb_id, error = %e, "meili reindex skipped");
    }
    Ok(id)
}

async fn get_json<T: serde::de::DeserializeOwned>(ctx: &IngestContext, url: &str) -> Result<T> {
    wait_tmdb_slot().await;
    let resp = ctx
        .http
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(AppError::Provider(format!(
            "TMDB {status}: {}",
            body.chars().take(200).collect::<String>()
        )));
    }
    Ok(resp.json().await?)
}

#[cfg(test)]
mod explicit_tests {
    use super::*;

    fn kw(names: &[&str]) -> TmdbKeywords {
        TmdbKeywords {
            keywords: names.iter().map(|n| TmdbKeyword { name: n.to_string() }).collect(),
            results: vec![],
        }
    }

    #[test]
    fn blocks_erotic_titles_tmdb_does_not_flag() {
        let drama = [Genre { name: "Drama".into() }, Genre { name: "Romance".into() }];
        assert_eq!(
            explicit_reason(Some(false), &drama, Some(&kw(&["sister-in-law", "erotic movie"])), Some("18")),
            Some("erotic keyword")
        );
        assert_eq!(explicit_reason(Some(true), &drama, None, None), Some("adult"));
        assert_eq!(explicit_reason(None, &drama, None, Some("NC-17")), Some("explicit rating"));
        // TV keywords come back under `results`.
        let tv: TmdbKeywords = serde_json::from_str(r#"{"results":[{"id":1,"name":"softcore"}]}"#).unwrap();
        assert_eq!(explicit_reason(None, &drama, Some(&tv), None), Some("erotic keyword"));
    }

    #[test]
    fn keeps_mature_mainstream_titles() {
        let crime = [Genre { name: "Crime".into() }];
        assert_eq!(
            explicit_reason(Some(false), &crime, Some(&kw(&["erotic thriller", "drug dealer"])), Some("TV-MA")),
            None
        );
        assert_eq!(explicit_reason(None, &crime, None, Some("R")), None);
    }
}

#[cfg(test)]
mod title_ref_tests {
    use super::*;

    #[test]
    fn parses_ids_and_links() {
        assert_eq!(parse_title_ref("tt0111161"), Some(TitleRef::Imdb("tt0111161".into())));
        assert_eq!(parse_title_ref(" TT1160419 "), Some(TitleRef::Imdb("tt1160419".into())));
        assert_eq!(
            parse_title_ref("https://www.imdb.com/title/tt0903747/?ref_=nv"),
            Some(TitleRef::Imdb("tt0903747".into()))
        );
        assert_eq!(
            parse_title_ref("https://www.themoviedb.org/tv/1396-breaking-bad"),
            Some(TitleRef::Tmdb { id: 1396, media: Some("series") })
        );
        assert_eq!(
            parse_title_ref("https://www.themoviedb.org/movie/438631-dune"),
            Some(TitleRef::Tmdb { id: 438631, media: Some("movie") })
        );
        assert_eq!(parse_title_ref("tmdb:278"), Some(TitleRef::Tmdb { id: 278, media: None }));
        assert_eq!(parse_title_ref("tmdb tv 1396"), Some(TitleRef::Tmdb { id: 1396, media: Some("series") }));
        assert_eq!(parse_title_ref("TMDB movie:550"), Some(TitleRef::Tmdb { id: 550, media: Some("movie") }));
    }

    #[test]
    fn titles_are_not_ids() {
        assert_eq!(parse_title_ref("1917"), None);
        assert_eq!(parse_title_ref("2012"), None);
        assert_eq!(parse_title_ref("the matrix"), None);
        assert_eq!(parse_title_ref("tt"), None);
        assert_eq!(parse_title_ref("Tron: Legacy"), None);
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;

    #[test]
    fn only_movies_refresh_from_the_movie_endpoint() {
        assert_eq!(refresh_media("movie"), "movie");
        assert_eq!(refresh_media("series"), "series");
        assert_eq!(refresh_media("anime"), "series");
    }
}

#[cfg(test)]
mod discover_tests {
    use super::*;

    #[test]
    fn builds_discover_paths() {
        let f = DiscoverFilter {
            order: DiscoverOrder::Popular,
            genre: Some("Horror".into()),
            year_min: Some(1980),
            year_max: Some(1989),
            rating_min: Some(7.0),
        };
        assert!(f.is_active());
        assert_eq!(
            f.path("movie", Some(Some(27))).unwrap(),
            "/discover/movie?sort_by=popularity.desc&include_adult=false&with_genres=27\
&primary_release_date.gte=1980-01-01&primary_release_date.lte=1989-12-31\
&vote_average.gte=7.0&vote_count.gte=100"
        );
        assert!(f.path("tv", Some(None)).is_none());
        let tv = DiscoverFilter { year_min: Some(2010), ..Default::default() }.path("tv", None).unwrap();
        assert!(tv.contains("first_air_date.gte=2010-01-01"));
        assert!(!DiscoverFilter { genre: Some("All".into()), ..Default::default() }.is_active());

        // The fetch follows the catalog's sort.
        let rated = DiscoverFilter {
            genre: Some("Horror".into()),
            order: DiscoverOrder::Rating,
            ..Default::default()
        }
        .path("movie", None)
        .unwrap();
        assert!(rated.contains("sort_by=vote_average.desc"), "{rated}");
        assert!(rated.contains("vote_count.gte=100"), "{rated}");
        let newest = DiscoverFilter { year_min: Some(2020), order: DiscoverOrder::Newest, ..Default::default() }
            .path("tv", None)
            .unwrap();
        assert!(newest.contains("sort_by=first_air_date.desc"), "{newest}");
        assert!(newest.contains("first_air_date.lte="), "unreleased titles stay out: {newest}");
        assert!(!DiscoverFilter::default().is_active());
        // No filter (a Rating / Year / Title sort): still a valid Discover query.
        let plain = DiscoverFilter { order: DiscoverOrder::Rating, ..Default::default() }.path("movie", None).unwrap();
        assert!(plain.starts_with("/discover/movie?sort_by=vote_average.desc"), "{plain}");
    }

    #[test]
    fn discover_scrolls_past_the_old_30_page_stop() {
        // Page 1 of 24: two TMDB pages of 20, plus one of slack.
        assert_eq!(discover_pages_needed(1, 24), 3);
        // Page 30 of 24 = 720 titles = 36 TMDB pages (+1); it used to stop at 30.
        assert_eq!(discover_pages_needed(30, 24), 37);
        assert_eq!(discover_pages_needed(10_000, 24), TMDB_DISCOVER_MAX_PAGES);
    }
}

#[cfg(test)]
mod english_text_tests {
    use super::*;

    fn tr(lang: &str, country: &str, title: Option<&str>, overview: Option<&str>) -> TmdbTranslation {
        TmdbTranslation {
            iso_639_1: lang.into(),
            iso_3166_1: country.into(),
            data: TmdbTranslationData { title: title.map(Into::into), name: None, overview: overview.map(Into::into) },
        }
    }

    #[test]
    fn hindi_title_and_empty_overview_take_another_english_translation() {
        let t = TmdbTranslations {
            translations: vec![
                tr("hi", "IN", Some("पठान"), Some("हिंदी विवरण")),
                tr("en", "IN", Some("Pathaan"), Some("A spy returns.")),
            ],
        };
        let (title, overview) = english_text("पठान", Some(""), Some(&t), None);
        assert_eq!(title, "Pathaan");
        assert_eq!(overview.as_deref(), Some("A spy returns."));
    }

    #[test]
    fn falls_back_to_a_romanised_alternative_title() {
        let alts = TmdbAltTitles {
            titles: vec![
                TmdbAltTitle { iso_3166_1: "IN".into(), title: "पठान".into() },
                TmdbAltTitle { iso_3166_1: "IN".into(), title: "Pathaan".into() },
            ],
            results: vec![],
        };
        let (title, _) = english_text("पठान", None, None, Some(&alts));
        assert_eq!(title, "Pathaan");
    }

    #[test]
    fn english_text_is_left_alone() {
        let t = TmdbTranslations { translations: vec![tr("en", "GB", Some("Other"), Some("Other text"))] };
        let (title, overview) = english_text("Amélie", Some("A shy waitress."), Some(&t), None);
        assert_eq!(title, "Amélie");
        assert_eq!(overview.as_deref(), Some("A shy waitress."));
    }
}
