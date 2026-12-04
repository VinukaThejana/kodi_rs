//! Apple TV's catalogue search, for the remote's Search: the API tv.apple.com's own pages call,
//! asked as a signed-out visitor. Titles found open in the browser (see `browser`), since
//! Apple's licence server refuses Kodi's CDM.

use std::time::Duration;

use jiff::{Timestamp, tz::TimeZone};
use serde_json::Value;

use crate::browser::{Site, SiteTitle};

const SEARCH_URL: &str = "https://tv.apple.com/api/uts/v3/search";
/// What tv.apple.com sends signed out, including the anonymous session token (`utsk`) its pages
/// carry, for the US storefront (the account's).
const PARAMS: [(&str, &str); 7] = [
    ("caller", "web"),
    ("pfm", "web"),
    ("v", "90"),
    ("locale", "en-US"),
    ("sf", "143441"),
    ("utscf", "OjAAAAAAAAA~"),
    ("utsk", "6e3013c6d6fae3c2::::::235656c069bb0efb"),
];

#[derive(Clone)]
pub struct AppleTv {
    http: reqwest::Client,
}

impl AppleTv {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("a client with only a timeout builds");
        Self { http }
    }

    /// The movies and shows Apple TV finds for `query`, best match first.
    pub async fn search(&self, query: &str) -> reqwest::Result<Vec<SiteTitle>> {
        let page: Value = self
            .http
            .get(SEARCH_URL)
            .query(&PARAMS)
            .query(&[("searchTerm", query)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(titles(&page))
    }
}

/// A search response's movies and shows, in Apple's order. Its shelves (Top Results, Movies,
/// TV Shows) overlap, so each title is kept once.
fn titles(page: &Value) -> Vec<SiteTitle> {
    let shelves = page["data"]["canvas"]["shelves"].as_array().into_iter().flatten();
    let mut found: Vec<SiteTitle> = Vec::new();
    for item in shelves.flat_map(|shelf| shelf["items"].as_array().into_iter().flatten()) {
        if let Some(title) = title(item)
            && !found.iter().any(|f| f.path == title.path)
        {
            found.push(title);
        }
    }
    found
}

fn title(item: &Value) -> Option<SiteTitle> {
    let kind = match item["type"].as_str()? {
        "Movie" => "Movie",
        "Show" => "Show",
        _ => return None,
    };
    let path = item["url"].as_str()?.strip_prefix("https://tv.apple.com")?;
    Site::AppleTv.page_url(path)?;
    let year = item["releaseDate"]
        .as_i64()
        .and_then(|ms| Timestamp::from_millisecond(ms).ok())
        .map(|t| t.to_zoned_datetime(TimeZone::UTC).year());
    // The 16:9 background; the shelf image is a portrait crop.
    let image = ["shelfImageBackground", "transitionImage"]
        .iter()
        .find_map(|key| item["images"][key]["url"].as_str())
        .map(|url| url.replace("{w}", "640").replace("{h}", "360").replace("{f}", "jpg"));
    Some(SiteTitle {
        site: Site::AppleTv,
        title: item["title"].as_str()?.to_owned(),
        detail: match year {
            Some(year) => format!("{kind} · {year}"),
            None => kind.to_owned(),
        },
        image,
        path: path.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn keeps_movies_and_shows_once_each() {
        let show = json!({ "type": "Show", "title": "Ted Lasso", "releaseDate": 1597363200000_i64,
            "url": "https://tv.apple.com/us/show/ted-lasso/umc.cmc.vtoh0mn0xn7t3c643xqonfzy",
            "images": { "shelfImageBackground": { "url": "https://is1-ssl.mzstatic.com/image/thumb/a/{w}x{h}.{f}" } } });
        let page = json!({ "data": { "canvas": { "shelves": [
            { "items": [show.clone(), { "type": "Person", "title": "Jason Sudeikis", "url": "https://tv.apple.com/us/person/x/umc.cpc.1" }] },
            { "items": [show, { "type": "Movie", "title": "Elsewhere", "url": "https://example.com/us/movie/x/umc.cmc.2" }] },
        ] } } });

        let found = titles(&page);
        assert_eq!(found.len(), 1, "the person, the off-site link and the repeat are dropped");
        assert_eq!(found[0].title, "Ted Lasso");
        assert_eq!(found[0].detail, "Show · 2020");
        assert_eq!(found[0].path, "/us/show/ted-lasso/umc.cmc.vtoh0mn0xn7t3c643xqonfzy");
        assert_eq!(found[0].image.as_deref(), Some("https://is1-ssl.mzstatic.com/image/thumb/a/640x360.jpg"));
    }
}
