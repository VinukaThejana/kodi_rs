//! F1 for the F1 TV segment: the race weekend, and while a session runs, its live timing.
//!
//! - The weekend comes from Jolpica (api.jolpi.ca), the free continuation of the Ergast API,
//!   read at most every few hours ([`F1::weekend`]).
//! - What's on F1 TV now comes from its public home page API, with each stream's player link,
//!   so Home can open a live race in one press ([`F1::on_air`]).
//! - Search finds a weekend of the season by name, country or circuit in F1 TV's public
//!   catalogue API, and lists that weekend's sessions and highlights ([`F1::search`]).
//! - Live timing is F1's own feed, the one F1 TV and the F1 app draw from: SignalR Core over a
//!   WebSocket at livetiming.formula1.com. Its timing topics need no login. The remote connects
//!   only while someone looks at the board ([`Live::board`]) and lets go [`IDLE`] after the last
//!   look. Each topic arrives as a snapshot, then as partial updates merged into it ([`merge`]).
//!   Between sessions the feed still holds the last one, so the board shows its final order.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest, http::HeaderValue};

use crate::browser::{Site, SiteTitle};

const CALENDAR_URL: &str = "https://api.jolpi.ca/ergast/f1/current.json";
const CALENDAR_TTL: Duration = Duration::from_secs(6 * 3600);
const NEGOTIATE_URL: &str = "https://livetiming.formula1.com/signalrcore/negotiate?negotiateVersion=1";
const SOCKET_URL: &str = "wss://livetiming.formula1.com/signalrcore";
const TOPICS: [&str; 11] = [
    "SessionInfo",
    "SessionStatus",
    "TrackStatus",
    "LapCount",
    "DriverList",
    "TimingData",
    "TimingAppData",
    "TimingStats",
    "RaceControlMessages",
    "WeatherData",
    "ExtrapolatedClock",
];
/// SignalR's record separator, which ends every JSON message.
const RS: char = '\u{1e}';
/// How long the feed stays connected after the board was last asked for.
const IDLE: Duration = Duration::from_secs(90);
/// SignalR drops a client it hasn't heard from in 30 s.
const PING: Duration = Duration::from_secs(15);
const USER_AGENT: &str = concat!("kodi-remote/", env!("CARGO_PKG_VERSION"));
/// Race control messages the board lists, newest first.
const MESSAGES: usize = 6;

/// F1 TV's home page as the web app reads it, public; it lists the weekend's streams.
const F1TV_PAGE_URL: &str = "https://f1tv.formula1.com/2.0/R/ENG/WEB_DASH/ALL/PAGE/395/F1_TV_Pro_Annual/2";
const F1TV: &str = "https://f1tv.formula1.com";
/// F1 TV's catalogue as its pages filter it, public: the season's weekends, a weekend's videos.
const F1TV_SEARCH_URL: &str = "https://f1tv.formula1.com/2.0/R/ENG/WEB_DASH/ALL/PAGE/SEARCH/VOD/F1_TV_Pro_Annual/2";
/// Words in a search that name no weekend in particular.
const NOISE: [&str; 6] = ["formula", "f1", "grand", "prix", "gp", "the"];
/// Weekends a search lists at most ("united states" names three).
const MEETINGS: usize = 3;
/// The genres F1 TV gives a session's replay; shows have their own ("Pre-Race Show").
const SESSIONS: [&str; 7] = ["Race", "Sprint", "Qualifying", "Sprint Qualifying", "Practice", "Full Race", "Full Session"];
const ON_AIR_TTL: Duration = Duration::from_secs(60);
/// How early Home lists a stream before it starts.
const SOON: SignedDuration = SignedDuration::from_mins(30);
/// Streams Home lists at most.
const ON_AIR: usize = 4;

#[derive(Debug, thiserror::Error)]
#[error("couldn't read the F1 calendar: {0}")]
pub struct CalendarError(#[from] reqwest::Error);

/// A value fetched over HTTP, kept for `ttl`. A failed refresh falls back to the last good one.
struct Cache<T> {
    ttl: Duration,
    slot: tokio::sync::Mutex<Option<(Instant, Arc<T>)>>,
}

impl<T> Cache<T> {
    fn new(ttl: Duration) -> Self {
        Self { ttl, slot: tokio::sync::Mutex::default() }
    }

    async fn get(&self, what: &str, fetch: impl Future<Output = reqwest::Result<T>>) -> reqwest::Result<Arc<T>> {
        let mut slot = self.slot.lock().await;
        if let Some((at, value)) = slot.as_ref()
            && at.elapsed() < self.ttl
        {
            return Ok(value.clone());
        }
        match fetch.await {
            Ok(value) => {
                let value = Arc::new(value);
                *slot = Some((Instant::now(), value.clone()));
                Ok(value)
            }
            Err(e) => match slot.as_ref() {
                Some((_, stale)) => {
                    tracing::warn!("couldn't refresh {what}: {e}");
                    Ok(stale.clone())
                }
                None => Err(e),
            },
        }
    }
}

#[derive(Clone)]
pub struct F1 {
    http: reqwest::Client,
    calendar: Arc<Cache<Vec<Weekend>>>,
    streams: Arc<Cache<Vec<Broadcast>>>,
    meetings: Arc<Cache<Vec<Meeting>>>,
    pub live: Live,
}

impl F1 {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(15))
            .build()
            .expect("a client with only a user agent and a timeout builds");
        Self {
            http: http.clone(),
            calendar: Arc::new(Cache::new(CALENDAR_TTL)),
            streams: Arc::new(Cache::new(ON_AIR_TTL)),
            meetings: Arc::new(Cache::new(CALENDAR_TTL)),
            live: Live::new(http),
        }
    }

    /// This weekend, or the next one, as the F1 TV segment shows it.
    pub async fn weekend(&self, now: Timestamp) -> Result<Option<WeekendView>, CalendarError> {
        let weekends = self.weekends().await?;
        Ok(WeekendView::pick(&weekends, now, &TimeZone::system()))
    }

    /// The season's weekends, fetched again once [`CALENDAR_TTL`] old.
    async fn weekends(&self) -> Result<Arc<Vec<Weekend>>, CalendarError> {
        let fetch = async {
            let calendar: Calendar = self.http.get(CALENDAR_URL).send().await?.error_for_status()?.json().await?;
            Ok(calendar.weekends())
        };
        Ok(self.calendar.get("the F1 calendar", fetch).await?)
    }

    /// F1 TV's streams, from its home page, fetched again once [`ON_AIR_TTL`] old.
    async fn streams(&self) -> reqwest::Result<Arc<Vec<Broadcast>>> {
        let fetch = async {
            let page: Value = self.http.get(F1TV_PAGE_URL).send().await?.error_for_status()?.json().await?;
            Ok(Broadcast::all(&page))
        };
        self.streams.get("F1 TV's streams", fetch).await
    }

    /// What Home lists: streams on now, then those starting within [`SOON`]. Empty if F1 TV's
    /// page can't be read.
    pub async fn on_air(&self, now: Timestamp) -> Vec<OnAir> {
        match self.streams().await {
            Ok(streams) => OnAir::pick(&streams, now),
            Err(e) => {
                tracing::warn!("couldn't read F1 TV's streams: {e}");
                Vec::new()
            }
        }
    }

    /// The player URL of the stream `id`, if F1 TV lists it: Home only opens those.
    pub async fn player_url(&self, id: u64) -> Option<String> {
        let streams = self.streams().await.ok()?;
        streams.iter().find(|b| b.id == id).map(Broadcast::url)
    }

    /// What F1 TV has for the weekend `query` names ("qatar", "abu dhabi qualifying"): the
    /// weekend's page, then its videos (see [`videos`]). Words that don't name the weekend
    /// ("qualifying", "f2") narrow the videos, unless that would leave none. Only this season's
    /// weekends; empty when none matches.
    pub async fn search(&self, query: &str, now: Timestamp) -> reqwest::Result<Vec<SiteTitle>> {
        let season = now.to_zoned_datetime(TimeZone::system()).year().to_string();
        let fetch = async {
            let filter = [("filter_objectSubtype", "Meeting"), ("filter_season", &season), ("filter_fetchAll", "Y")];
            let page: Value = self.http.get(F1TV_SEARCH_URL).query(&filter).send().await?.error_for_status()?.json().await?;
            Ok(Meeting::all(&page))
        };
        let meetings = self.meetings.get("F1 TV's weekends", fetch).await?;
        let query = words(query);
        let picked = Meeting::pick(&meetings, &query);
        let pages = futures_util::future::try_join_all(picked.iter().map(|m| async {
            let filter = [("filter_MeetingKey", m.key.as_str()), ("orderBy", "session_index"), ("sortOrder", "asc")];
            let page: Value = self.http.get(F1TV_SEARCH_URL).query(&filter).send().await?.error_for_status()?.json().await?;
            reqwest::Result::Ok(page)
        }))
        .await?;
        let mut found = Vec::new();
        for (meeting, page) in picked.iter().zip(&pages) {
            let rest: Vec<&str> = query.iter().filter(|w| !meeting.words.contains(w)).map(String::as_str).collect();
            found.push(meeting.title());
            found.extend(videos(page, &rest));
        }
        Ok(found)
    }
}

// ── Searching F1 TV ───────────────────────────────────────────────────────────────────────────

/// A race weekend in F1 TV's catalogue.
#[derive(Debug)]
struct Meeting {
    /// F1 TV's id for it, which filters its videos.
    key: String,
    /// "Qatar Grand Prix".
    name: String,
    /// "27 NOV - 29 NOV".
    dates: String,
    /// "2026-11-27T00:00:00+00:00", which sorts as text.
    start: String,
    /// Its own page on F1 TV, which lists the whole weekend.
    path: String,
    picture: String,
    /// Its name, country, circuit and city, as search matches them (see [`words`]).
    words: Vec<String>,
}

impl Meeting {
    fn all(page: &Value) -> Vec<Self> {
        items(&page["resultObj"]["containers"]).into_iter().filter_map(Self::from_item).collect()
    }

    fn from_item(item: &Value) -> Option<Self> {
        let meta = &item["metadata"];
        if meta["contentSubtype"].as_str()? != "MEETING" {
            return None;
        }
        let emf = &meta["emfAttributes"];
        let key = text(&emf["MeetingKey"]);
        let path = items(&item["actions"]).into_iter().find_map(|a| a["href"].as_str())?;
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_digit()) || Site::F1Tv.page_url(path).is_none() {
            return None;
        }
        let place = ["Meeting_Name", "Meeting_Country_Name", "Circuit_Short_Name", "Meeting_Location", "Circuit_Location"]
            .map(|k| text(&emf[k]))
            .join(" ");
        Some(Self {
            key,
            name: text(&emf["Meeting_Name"]),
            dates: text(&emf["Meeting_Display_Date"]),
            start: text(&emf["Meeting_Start_Date"]),
            path: path.to_owned(),
            picture: picture(meta),
            words: words(&place),
        })
    }

    /// The weekends a search names: those matching the most of its words, newest first.
    fn pick<'a>(meetings: &'a [Self], query: &[String]) -> Vec<&'a Self> {
        let hits = |m: &Self| query.iter().filter(|w| m.words.contains(w)).count();
        let best = meetings.iter().map(hits).max().unwrap_or(0);
        if best == 0 {
            return Vec::new();
        }
        let mut picked: Vec<&Self> = meetings.iter().filter(|m| hits(m) == best).collect();
        picked.sort_by(|a, b| b.start.cmp(&a.start));
        picked.truncate(MEETINGS);
        picked
    }

    fn title(&self) -> SiteTitle {
        SiteTitle {
            site: Site::F1Tv,
            title: self.name.clone(),
            detail: format!("Weekend · {}", self.dates),
            image: image_url(&self.picture),
            path: self.path.clone(),
        }
    }
}

/// A weekend's videos worth watching (sessions live or replayed, shows, highlights; not press
/// conferences), those whose title has every word of `narrow` if any do. Live sessions come
/// first, then replayed sessions, shows and highlights; within each, F1 before other series,
/// newest first, and F1 TV's own feed before alternatives added later (F1 Kids).
fn videos(page: &Value, narrow: &[&str]) -> Vec<SiteTitle> {
    struct Video {
        /// Live, replayed session, show, highlights.
        rank: u8,
        formula1: bool,
        start: i64,
        id: u64,
        /// The title's words, its genres ("Race", "Qualifying") and its series ("FORMULA 2").
        words: Vec<String>,
        title: SiteTitle,
    }
    let mut found: Vec<Video> = Vec::new();
    for item in items(&page["resultObj"]["containers"]) {
        let meta = &item["metadata"];
        let kind = match meta["contentSubtype"].as_str() {
            Some("LIVE") => "Live",
            Some("REPLAY") => "Replay",
            Some("HIGHLIGHTS" | "RACE HIGHLIGHTS" | "EXTENDED HIGHLIGHTS") => "Highlights",
            _ => continue,
        };
        let Some(path) = items(&item["actions"]).into_iter().find_map(|a| a["href"].as_str()) else { continue };
        if Site::F1Tv.page_url(path).is_none() {
            continue;
        }
        let emf = &meta["emfAttributes"];
        let series = text(&emf["Series"]);
        let genres: Vec<String> = items(&meta["genres"]).into_iter().map(text).collect();
        let rank = match kind {
            "Live" => 0,
            "Replay" if genres.iter().any(|g| SESSIONS.contains(&g.as_str())) => 1,
            "Replay" => 2,
            _ => 3,
        };
        let detail = match meta["duration"].as_i64() {
            Some(secs) if kind != "Live" && secs > 0 => format!("{kind} · {}", countdown(SignedDuration::from_secs(secs))),
            _ => kind.to_owned(),
        };
        let title = text(&meta["title"]);
        found.push(Video {
            rank,
            formula1: series.is_empty() || series == "FORMULA 1",
            start: emf["sessionStartDate"].as_i64().unwrap_or(0),
            id: meta["contentId"].as_u64().unwrap_or(u64::MAX),
            words: words(&format!("{title} {} {series}", genres.join(" "))),
            title: SiteTitle { site: Site::F1Tv, title, detail, image: image_url(&picture(meta)), path: path.to_owned() },
        });
    }
    let narrowed = |v: &Video| narrow.iter().all(|w| v.words.iter().any(|x| x == w));
    if found.iter().any(narrowed) {
        found.retain(narrowed);
    }
    found.sort_by_key(|v| (v.rank, !v.formula1, std::cmp::Reverse(v.start), v.id));
    found.into_iter().map(|v| v.title).collect()
}

/// `text` as search compares it: lowercase words, without [`NOISE`].
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !NOISE.contains(w))
        .map(str::to_owned)
        .collect()
}

/// F1 TV's image id for an item's artwork; empty if it has none. Some copies name a variant
/// after the id: "1000010449-b893…/landscape_hero".
fn picture(meta: &Value) -> String {
    let picture = text(&meta["pictureUrl"]).split('/').next().unwrap_or_default().to_owned();
    if picture.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') { picture } else { String::new() }
}

/// The artwork for an image id, from F1 TV's image service; `None` if there's no id.
fn image_url(picture: &str) -> Option<String> {
    (!picture.is_empty()).then(|| format!("{F1TV}/image-resizer/image/{picture}?w=640&h=360&q=HI&o=L"))
}

// ── What's on F1 TV ───────────────────────────────────────────────────────────────────────────

/// A live stream (or one to come) on F1 TV's home page.
#[derive(Debug, Clone)]
pub struct Broadcast {
    id: u64,
    /// "Race", "Pre-Race Show", "F2 Feature Race".
    label: String,
    /// "Qatar Grand Prix".
    meeting: String,
    start: Timestamp,
    end: Timestamp,
    /// F1 TV marks it live now (rather than scheduled).
    live: bool,
    formula1: bool,
    /// The web player's path: "/detail/1000010453/2026-qatar-grand-prix?action=play".
    path: String,
    /// F1 TV's image id for the artwork.
    picture: String,
}

impl Broadcast {
    /// Every live or scheduled-live stream on F1 TV's page (other entries are replays,
    /// highlights and the like), once each. Entries missing a player path, an id or times are
    /// skipped.
    fn all(page: &Value) -> Vec<Self> {
        let mut found: Vec<Self> = Vec::new();
        let mut stack = vec![page];
        while let Some(value) = stack.pop() {
            match value {
                Value::Object(object) => {
                    if let Some(b) = Self::from_item(value) {
                        match found.iter_mut().find(|f| f.id == b.id) {
                            // A copy elsewhere on the page may carry the artwork this one lacks.
                            Some(seen) if seen.picture.is_empty() => seen.picture = b.picture,
                            Some(_) => {}
                            None => found.push(b),
                        }
                    }
                    stack.extend(object.values());
                }
                Value::Array(items) => stack.extend(items),
                _ => {}
            }
        }
        found.sort_by_key(|b| b.start);
        found
    }

    fn from_item(item: &Value) -> Option<Self> {
        let meta = item.get("metadata")?;
        let live = match meta["contentSubtype"].as_str()? {
            "LIVE" => true,
            "LIVE_EVENT" => false,
            _ => return None,
        };
        let path = items(&item["actions"]).into_iter().find_map(|a| a["href"].as_str())?;
        // Only F1 TV's own player pages, so Home can't be made to open anything else.
        let safe = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || "/-?=_".contains(c));
        if !path.starts_with("/detail/") || !safe(path) {
            return None;
        }
        let emf = &meta["emfAttributes"];
        let millis = |key: &str| emf[key].as_i64().and_then(|ms| Timestamp::from_millisecond(ms).ok());
        let series = text(&emf["Series"]);
        let formula1 = series.is_empty() || series == "FORMULA 1";
        let brief = Some(text(&meta["titleBrief"])).filter(|t| !t.is_empty()).unwrap_or_else(|| text(&meta["title"]));
        // Other series say which: "F2 Feature Race".
        let label = match series.strip_prefix("FORMULA ") {
            Some(n) if !formula1 && !brief.starts_with(&format!("F{n} ")) => format!("F{n} {brief}"),
            _ => brief,
        };
        Some(Self {
            id: meta["contentId"].as_u64()?,
            label,
            meeting: text(&emf["Meeting_Name"]),
            start: millis("sessionStartDate")?,
            end: millis("sessionEndDate")?,
            live,
            formula1,
            path: path.to_owned(),
            picture: picture(meta),
        })
    }

    fn url(&self) -> String {
        format!("{F1TV}{}", self.path)
    }
}

/// A stream as Home lists it.
pub struct OnAir {
    pub id: u64,
    pub label: String,
    pub meeting: String,
    /// The artwork, from F1 TV's image service; `None` if F1 TV gave none.
    pub image: Option<String>,
    /// "Live" or "In 12 min".
    pub when: String,
    pub live: bool,
}

impl OnAir {
    /// The streams on at `now` (marked live, or inside their time slot), then those starting
    /// within [`SOON`]; F1 before other series, earliest first.
    fn pick(streams: &[Broadcast], now: Timestamp) -> Vec<Self> {
        let mut picked: Vec<(&Broadcast, bool)> = streams
            .iter()
            .filter(|b| now < b.end && (b.live || b.start.duration_since(now) <= SOON))
            .map(|b| (b, b.live || b.start <= now))
            .collect();
        picked.sort_by_key(|(b, live)| (!live, !b.formula1, b.start));
        picked
            .into_iter()
            .take(ON_AIR)
            .map(|(b, live)| Self {
                id: b.id,
                label: b.label.clone(),
                meeting: b.meeting.clone(),
                image: image_url(&b.picture),
                when: if live { "Live".to_owned() } else { format!("In {}", countdown(b.start.duration_since(now))) },
                live,
            })
            .collect()
    }
}

// ── The calendar ──────────────────────────────────────────────────────────────────────────────

/// Jolpica's season JSON, as far as the remote reads it.
#[derive(Deserialize)]
struct Calendar {
    #[serde(rename = "MRData")]
    data: CalendarData,
}

#[derive(Deserialize)]
struct CalendarData {
    #[serde(rename = "RaceTable")]
    table: RaceTable,
}

#[derive(Deserialize)]
struct RaceTable {
    #[serde(rename = "Races")]
    races: Vec<Race>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Race {
    #[serde(rename = "round")]
    round: String,
    #[serde(rename = "raceName")]
    name: String,
    circuit: Circuit,
    #[serde(flatten)]
    race: When,
    first_practice: Option<When>,
    second_practice: Option<When>,
    third_practice: Option<When>,
    sprint_qualifying: Option<When>,
    sprint: Option<When>,
    qualifying: Option<When>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Circuit {
    #[serde(rename = "circuitName")]
    name: String,
    location: Location,
}

#[derive(Deserialize)]
struct Location {
    locality: String,
    country: String,
}

#[derive(Deserialize)]
struct When {
    date: String,
    time: Option<String>,
}

impl When {
    fn start(&self) -> Option<Timestamp> {
        format!("{}T{}", self.date, self.time.as_deref()?).parse().ok()
    }
}

impl Calendar {
    fn weekends(self) -> Vec<Weekend> {
        let rounds = self.data.table.races.len();
        self.data
            .table
            .races
            .into_iter()
            .map(|race| {
                let minutes = |m: i64| SignedDuration::from_mins(m);
                let sessions = [
                    ("Practice 1", race.first_practice.as_ref(), minutes(60)),
                    ("Practice 2", race.second_practice.as_ref(), minutes(60)),
                    ("Practice 3", race.third_practice.as_ref(), minutes(60)),
                    ("Sprint Qualifying", race.sprint_qualifying.as_ref(), minutes(45)),
                    ("Sprint", race.sprint.as_ref(), minutes(60)),
                    ("Qualifying", race.qualifying.as_ref(), minutes(60)),
                    ("Race", Some(&race.race), minutes(120)),
                ];
                let mut sessions: Vec<SessionTime> = sessions
                    .into_iter()
                    .filter_map(|(name, when, length)| Some(SessionTime { name, start: when?.start()?, length }))
                    .collect();
                sessions.sort_by_key(|s| s.start);
                Weekend {
                    round: race.round.parse().unwrap_or(0),
                    rounds,
                    name: race.name,
                    circuit: race.circuit.name,
                    place: format!("{}, {}", race.circuit.location.locality, race.circuit.location.country),
                    sessions,
                }
            })
            .collect()
    }
}

/// One Grand Prix weekend of the season.
#[derive(Debug)]
pub struct Weekend {
    round: u32,
    rounds: usize,
    name: String,
    circuit: String,
    place: String,
    /// In order; sessions without a published time are left out.
    sessions: Vec<SessionTime>,
}

#[derive(Debug)]
struct SessionTime {
    name: &'static str,
    start: Timestamp,
    /// Roughly how long it runs, to tell when it's live.
    length: SignedDuration,
}

impl SessionTime {
    fn end(&self) -> Timestamp {
        self.start + self.length
    }
}

/// The weekend card: what the F1 TV segment lists above the board.
pub struct WeekendView {
    pub name: String,
    /// "Round 22 of 23".
    pub round: String,
    /// "Lusail International Circuit · Lusail, Qatar".
    pub place: String,
    /// "Qualifying is on now", "Race in 19 h 30 min".
    pub next: Option<String>,
    pub sessions: Vec<SessionRow>,
}

pub struct SessionRow {
    pub name: &'static str,
    /// Local day and time, "Sat 23:30".
    pub when: String,
    /// "done", "live", "next" or "later", for CSS.
    pub state: &'static str,
}

impl WeekendView {
    /// The first weekend that isn't over yet at `now`, with times in `tz`.
    fn pick(weekends: &[Weekend], now: Timestamp, tz: &TimeZone) -> Option<Self> {
        let weekend = weekends.iter().find(|w| w.sessions.last().is_some_and(|s| s.end() > now))?;
        let live = weekend.sessions.iter().position(|s| s.start <= now && now < s.end());
        let next = weekend.sessions.iter().position(|s| s.start > now);
        let sessions = weekend
            .sessions
            .iter()
            .enumerate()
            .map(|(i, s)| SessionRow {
                name: s.name,
                when: s.start.to_zoned_datetime(tz.clone()).strftime("%a %H:%M").to_string(),
                state: match (Some(i) == live, Some(i) == next, s.end() <= now) {
                    (true, _, _) => "live",
                    (_, true, _) if live.is_none() => "next",
                    (_, _, true) => "done",
                    _ => "later",
                },
            })
            .collect();
        let next = match (live, next) {
            (Some(i), _) => Some(format!("{} is on now", weekend.sessions[i].name)),
            (None, Some(i)) => {
                let s = &weekend.sessions[i];
                Some(format!("{} in {}", s.name, countdown(s.start.duration_since(now))))
            }
            (None, None) => None,
        };
        Some(Self {
            name: weekend.name.clone(),
            round: format!("Round {} of {}", weekend.round, weekend.rounds),
            place: format!("{} · {}", weekend.circuit, weekend.place),
            next,
            sessions,
        })
    }
}

/// "2 d 3 h", "3 h 20 min", "12 min".
fn countdown(left: SignedDuration) -> String {
    let minutes = left.as_mins().max(1);
    let (days, hours, mins) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours) {
        (0, 0) => format!("{mins} min"),
        (0, _) => format!("{hours} h {mins} min"),
        _ => format!("{days} d {hours} h"),
    }
}

// ── Live timing ───────────────────────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
enum FeedError {
    #[error("negotiating: {0}")]
    Negotiate(#[from] reqwest::Error),
    #[error(transparent)]
    Socket(#[from] tungstenite::Error),
    #[error("the server sent a cookie that isn't a header value")]
    Cookie,
    #[error("the server closed the connection: {0}")]
    Closed(String),
}

/// The live timing feed's state: every topic as merged so far.
#[derive(Clone)]
pub struct Live {
    http: reqwest::Client,
    shared: Arc<Mutex<Shared>>,
}

#[derive(Default)]
struct Shared {
    topics: Map<String, Value>,
    /// When the board was last asked for.
    wanted: Option<Instant>,
    /// The connection task is running.
    running: bool,
}

impl Shared {
    fn wanted(&self) -> bool {
        self.wanted.is_some_and(|at| at.elapsed() < IDLE)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Negotiated {
    connection_token: String,
}

impl Live {
    fn new(http: reqwest::Client) -> Self {
        Self { http, shared: Arc::default() }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The board from what the feed has sent so far, or `None` before its first snapshot. Asking
    /// keeps the feed connected, and connects it if it isn't.
    pub fn board(&self, now: Timestamp) -> Option<Board> {
        let start = {
            let mut shared = self.lock();
            shared.wanted = Some(Instant::now());
            !std::mem::replace(&mut shared.running, true)
        };
        if start {
            tokio::spawn(self.clone().run());
        }
        Board::from_topics(&self.lock().topics, now)
    }

    /// Stays connected while the board is wanted, reconnecting after a failure.
    async fn run(self) {
        loop {
            if let Err(e) = self.connection().await {
                tracing::warn!("F1 live timing: {e}");
            }
            {
                let mut shared = self.lock();
                if !shared.wanted() {
                    shared.running = false;
                    return;
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    /// One connection: negotiate, subscribe, then merge what arrives until the board isn't
    /// wanted any more or the connection drops.
    async fn connection(&self) -> Result<(), FeedError> {
        let negotiated = self.http.post(NEGOTIATE_URL).send().await?.error_for_status()?;
        // The load balancer's cookies keep the socket on the server that negotiated it.
        let cookies: Vec<String> = negotiated
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|c| c.to_str().ok()?.split(';').next().map(str::to_owned))
            .collect();
        let token = negotiated.json::<Negotiated>().await?.connection_token;
        let token: String = url::form_urlencoded::byte_serialize(token.as_bytes()).collect();

        let mut request = format!("{SOCKET_URL}?id={token}").into_client_request()?;
        let headers = request.headers_mut();
        headers.insert("user-agent", HeaderValue::from_static(USER_AGENT));
        if !cookies.is_empty() {
            headers.insert("cookie", HeaderValue::from_str(&cookies.join("; ")).map_err(|_| FeedError::Cookie)?);
        }
        let (socket, _) = tokio_tungstenite::connect_async(request).await?;
        let (mut tx, mut rx) = socket.split();
        tx.send(Message::text(format!(r#"{{"protocol":"json","version":1}}{RS}"#))).await?;
        let subscribe = json!({ "type": 1, "invocationId": "0", "target": "Subscribe", "arguments": [TOPICS] });
        tx.send(Message::text(format!("{subscribe}{RS}"))).await?;

        let mut ping = tokio::time::interval(PING);
        loop {
            tokio::select! {
                message = rx.next() => match message {
                    Some(Ok(Message::Text(text))) => self.apply(text.as_str())?,
                    Some(Ok(Message::Close(_))) | None => return Ok(()),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(e.into()),
                },
                _ = ping.tick() => {
                    if !self.lock().wanted() {
                        let _ = tx.close().await;
                        return Ok(());
                    }
                    tx.send(Message::text(format!(r#"{{"type":6}}{RS}"#))).await?;
                }
            }
        }
    }

    /// Merges one WebSocket frame (one or more SignalR messages) into the topics.
    fn apply(&self, frame: &str) -> Result<(), FeedError> {
        let mut shared = self.lock();
        for message in frame.split(RS).filter(|m| !m.is_empty()) {
            let Ok(message) = serde_json::from_str::<Value>(message) else { continue };
            apply_message(&mut shared.topics, message)?;
        }
        Ok(())
    }
}

/// Applies one SignalR message: the subscription's result replaces every topic (a snapshot),
/// a `feed` invocation merges one topic's update, and a close ends the connection.
fn apply_message(topics: &mut Map<String, Value>, message: Value) -> Result<(), FeedError> {
    match message["type"].as_u64() {
        Some(3) => {
            if let Some(Value::Object(snapshot)) = message.get("result") {
                *topics = snapshot.clone();
            }
        }
        Some(1) if message["target"] == "feed" => {
            if let Some([Value::String(topic), update, ..]) = message["arguments"].as_array().map(Vec::as_slice) {
                merge(topics.entry(topic.clone()).or_insert(Value::Null), update.clone());
            }
        }
        Some(7) => return Err(FeedError::Closed(message["error"].as_str().unwrap_or("no reason").to_owned())),
        _ => {}
    }
    Ok(())
}

/// Merges a feed update into a topic: objects merge key by key, an object updates an array by
/// index (`{"3": …}` changes element 3, or appends it), and anything else replaces.
fn merge(target: &mut Value, update: Value) {
    match (target, update) {
        (Value::Object(target), Value::Object(update)) => {
            for (key, value) in update {
                match target.get_mut(&key) {
                    Some(slot) => merge(slot, value),
                    None => {
                        target.insert(key, value);
                    }
                }
            }
        }
        (Value::Array(target), Value::Object(update)) => {
            for (key, value) in update {
                let Ok(index) = key.parse::<usize>() else { continue };
                if index >= target.len() {
                    target.resize(index + 1, Value::Null);
                }
                merge(&mut target[index], value);
            }
        }
        (target, update) => *target = update,
    }
}

/// The elements of a list the feed sends either as an array or as an object keyed by index.
fn items(value: &Value) -> Vec<&Value> {
    match value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(items) => {
            let mut indexed: Vec<(usize, &Value)> =
                items.iter().filter_map(|(k, v)| Some((k.parse().ok()?, v))).collect();
            indexed.sort_by_key(|(i, _)| *i);
            indexed.into_iter().map(|(_, v)| v).collect()
        }
        _ => Vec::new(),
    }
}

/// A field as text, whether the feed sent a string or a number; empty if missing.
fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

// ── The board ─────────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Race,
    Qualifying,
    Practice,
}

/// The live board: the session, the order with gaps and tyres, and race control.
pub struct Board {
    kind: Kind,
    /// "Qatar Grand Prix · Qualifying".
    pub title: String,
    /// "Live", "Red flag", "Finished"…
    pub status: &'static str,
    pub live: bool,
    /// "Lap 23 of 57", "Q2 · 3:21 left".
    pub progress: String,
    /// The flag on track while live: its words and a tone for CSS.
    pub track: Option<(&'static str, &'static str)>,
    /// "Air 22° · Track 26° · Humidity 64% · Dry".
    pub weather: String,
    /// "NOR 1:22.079".
    pub fastest: Option<String>,
    /// The headings of the three timing columns.
    pub columns: [&'static str; 3],
    pub rows: Vec<Row>,
    pub messages: Vec<RaceControl>,
}

pub struct Row {
    pub position: String,
    pub tla: String,
    pub name: String,
    /// The team colour as six hex digits.
    pub colour: String,
    /// The three timing columns: gap, interval and stops in a race; best lap, gap to the
    /// fastest and laps otherwise.
    pub cells: [String; 3],
    pub tyre: Option<Tyre>,
    /// "Pit", "Out lap", "Out", "Stopped", "Retired".
    pub note: Option<&'static str>,
    /// Out of the session (knocked out in qualifying, retired).
    pub out: bool,
}

pub struct Tyre {
    /// "S", "M", "H", "I", "W".
    pub letter: &'static str,
    /// "soft", "medium"…, for CSS.
    pub compound: &'static str,
    /// Laps on this set.
    pub laps: u32,
}

pub struct RaceControl {
    /// Local time, "21:32".
    pub time: String,
    pub text: String,
    /// "red", "yellow", "green", "orange" or "".
    pub tone: &'static str,
}

impl Board {
    fn from_topics(topics: &Map<String, Value>, now: Timestamp) -> Option<Self> {
        let info = topics.get("SessionInfo")?;
        let timing = topics.get("TimingData")?;
        let kind = match info["Type"].as_str() {
            Some("Race") => Kind::Race,
            Some("Qualifying") => Kind::Qualifying,
            _ => Kind::Practice,
        };
        let raw_status = topics.get("SessionStatus").map(|s| text(&s["Status"])).unwrap_or_default();
        let (status, live) = match raw_status.as_str() {
            "Started" => ("Live", true),
            "Aborted" => ("Suspended", true),
            "Inactive" => ("Not started", false),
            "Finished" | "Ends" => ("Finished", false),
            "Finalised" => ("Final", false),
            _ => ("", false),
        };
        // Qualifying's part (1 to 3), whose best laps and gaps the board shows.
        let part = timing["SessionPart"].as_u64().unwrap_or(1).max(1) as usize - 1;

        let progress = match kind {
            Kind::Race => topics
                .get("LapCount")
                .filter(|l| !l["CurrentLap"].is_null())
                .map(|l| format!("Lap {} of {}", text(&l["CurrentLap"]), text(&l["TotalLaps"])))
                .unwrap_or_default(),
            _ if !live => String::new(),
            _ => {
                let left = topics.get("ExtrapolatedClock").and_then(|c| clock_left(c, now)).unwrap_or_default();
                match kind {
                    Kind::Qualifying => format!("Q{} · {left} left", part + 1),
                    _ => format!("{left} left"),
                }
            }
        };

        let track = live
            .then(|| topics.get("TrackStatus").map(|t| text(&t["Status"])))
            .flatten()
            .and_then(|s| match s.as_str() {
                "1" => Some(("Track clear", "green")),
                "2" => Some(("Yellow flag", "yellow")),
                "4" => Some(("Safety car", "orange")),
                "5" => Some(("Red flag", "red")),
                "6" => Some(("Virtual safety car", "orange")),
                "7" => Some(("VSC ending", "yellow")),
                _ => None,
            });

        let drivers = topics.get("DriverList");
        let stints = topics.get("TimingAppData").map(|a| &a["Lines"]);
        let mut rows: Vec<(u32, Row)> = timing["Lines"]
            .as_object()?
            .iter()
            .filter(|(_, line)| line.is_object())
            .map(|(number, line)| {
                let driver = drivers.map(|d| &d[number.as_str()]).unwrap_or(&Value::Null);
                let position = text(&line["Position"]);
                let stats = items(&line["Stats"]).get(part).copied().unwrap_or(&Value::Null);
                let best = items(&line["BestLapTimes"])
                    .get(part)
                    .map(|b| text(&b["Value"]))
                    .filter(|b| !b.is_empty())
                    .unwrap_or_else(|| text(&line["BestLapTime"]["Value"]));
                let first_non_empty = |values: [&Value; 2]| values.iter().map(|v| text(v)).find(|v| !v.is_empty()).unwrap_or_default();
                let cells = match kind {
                    Kind::Race => {
                        // The leader's gap and interval read "LAP 23".
                        let leader = position == "1" || text(&line["GapToLeader"]).starts_with("LAP");
                        let stops = line["NumberOfPitStops"].as_u64().unwrap_or(0);
                        if leader {
                            ["Leader".to_owned(), String::new(), stops.to_string()]
                        } else {
                            [text(&line["GapToLeader"]), text(&line["IntervalToPositionAhead"]["Value"]), stops.to_string()]
                        }
                    }
                    Kind::Qualifying => {
                        [best, first_non_empty([&stats["TimeDiffToFastest"], &line["TimeDiffToFastest"]]), text(&line["NumberOfLaps"])]
                    }
                    Kind::Practice => {
                        [best, first_non_empty([&line["TimeDiffToFastest"], &stats["TimeDiffToFastest"]]), text(&line["NumberOfLaps"])]
                    }
                };
                let flag = |key: &str| line[key].as_bool().unwrap_or(false);
                let note = if flag("Retired") {
                    Some("Retired")
                } else if flag("KnockedOut") {
                    Some("Out")
                } else if flag("Stopped") {
                    Some("Stopped")
                } else if flag("InPit") {
                    Some("Pit")
                } else if flag("PitOut") {
                    Some("Out lap")
                } else {
                    None
                };
                let colour = text(&driver["TeamColour"]);
                let row = Row {
                    tla: Some(text(&driver["Tla"])).filter(|t| !t.is_empty()).unwrap_or_else(|| format!("#{number}")),
                    name: text(&driver["FullName"]),
                    colour: if colour.len() == 6 && colour.chars().all(|c| c.is_ascii_hexdigit()) { colour } else { "8e8e93".into() },
                    cells,
                    tyre: stints.and_then(|s| items(&s[number.as_str()]["Stints"]).last().and_then(|s| Tyre::from_stint(s))),
                    note,
                    out: flag("Retired") || flag("KnockedOut"),
                    position: position.clone(),
                };
                (position.parse().unwrap_or(u32::MAX), row)
            })
            .collect();
        rows.sort_by_key(|(position, _)| *position);

        let fastest = topics.get("TimingStats").and_then(|stats| {
            let lines = stats["Lines"].as_object()?;
            let (number, line) = lines.iter().find(|(_, l)| l["PersonalBestLapTime"]["Position"].as_u64() == Some(1))?;
            let tla = drivers.map(|d| text(&d[number.as_str()]["Tla"])).unwrap_or_default();
            Some(format!("{tla} {}", text(&line["PersonalBestLapTime"]["Value"])).trim().to_owned())
        });

        let tz = TimeZone::system();
        let messages = topics
            .get("RaceControlMessages")
            .map(|rc| items(&rc["Messages"]))
            .unwrap_or_default()
            .into_iter()
            .rev()
            .filter(|m| m["Flag"] != "BLUE")
            .take(MESSAGES)
            .map(|m| RaceControl {
                time: format!("{}Z", text(&m["Utc"]).trim_end_matches('Z'))
                    .parse::<Timestamp>()
                    .map(|t| t.to_zoned_datetime(tz.clone()).strftime("%H:%M").to_string())
                    .unwrap_or_default(),
                text: text(&m["Message"]),
                tone: match (m["Flag"].as_str(), m["Category"].as_str()) {
                    (Some("RED"), _) => "red",
                    (Some("YELLOW" | "DOUBLE YELLOW"), _) => "yellow",
                    (Some("GREEN" | "CLEAR"), _) => "green",
                    (_, Some("SafetyCar")) => "orange",
                    _ => "",
                },
            })
            .collect();

        let meeting = text(&info["Meeting"]["Name"]);
        let session = text(&info["Name"]);
        Some(Self {
            kind,
            title: [meeting, session].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · "),
            status,
            live,
            progress,
            track,
            weather: topics.get("WeatherData").map(weather).unwrap_or_default(),
            fastest,
            columns: match kind {
                Kind::Race => ["Gap", "Int", "Stops"],
                Kind::Qualifying | Kind::Practice => ["Best", "Gap", "Laps"],
            },
            rows: rows.into_iter().map(|(_, row)| row).collect(),
            messages,
        })
    }
}

/// The remote view's line of live timing, under the now-playing card while F1 TV plays: the
/// flag, the lap or clock, and the top three.
pub struct Strip {
    pub track: Option<(&'static str, &'static str)>,
    pub progress: String,
    pub leaders: Vec<Leader>,
}

pub struct Leader {
    pub position: String,
    pub tla: String,
    pub colour: String,
    /// To the leader in a race, to the fastest lap otherwise; empty for the first.
    pub gap: String,
}

impl Board {
    /// The strip, while the session is live; a finished session's order isn't news.
    pub fn strip(&self) -> Option<Strip> {
        if !self.live {
            return None;
        }
        let leaders = self
            .rows
            .iter()
            .take(3)
            .enumerate()
            .map(|(i, row)| Leader {
                position: row.position.clone(),
                tla: row.tla.clone(),
                colour: row.colour.clone(),
                gap: match (i, self.kind) {
                    (0, _) => String::new(),
                    (_, Kind::Race) => row.cells[0].clone(),
                    _ => row.cells[1].clone(),
                },
            })
            .collect();
        Some(Strip { track: self.track, progress: self.progress.clone(), leaders })
    }
}

impl Tyre {
    fn from_stint(stint: &Value) -> Option<Self> {
        let (letter, compound) = match stint["Compound"].as_str()? {
            "SOFT" => ("S", "soft"),
            "MEDIUM" => ("M", "medium"),
            "HARD" => ("H", "hard"),
            "INTERMEDIATE" => ("I", "inter"),
            "WET" => ("W", "wet"),
            _ => return None,
        };
        Some(Self { letter, compound, laps: stint["TotalLaps"].as_u64().unwrap_or(0) as u32 })
    }
}

// ── F1 TV's now playing ───────────────────────────────────────────────────────────────────────

/// What F1 TV plays, read from the title Chrome reports. F1 TV's player gives Chrome no media
/// metadata, so Chrome reports the tab's title ("F1 TV | 2026 Qatar GP - Qualifying") and its own
/// logo as the artwork; the card shows this and [`tile`] instead.
#[derive(Debug, PartialEq)]
pub struct Playing {
    /// "Qatar GP · Qualifying", or "F1 TV" for a title that names nothing.
    pub title: String,
    /// "Qualifying"; empty when the title has no session.
    pub session: String,
}

pub fn playing(tab_title: &str) -> Playing {
    let title = tab_title.trim();
    let rest = title.strip_prefix("F1 TV").map_or(title, |r| r.trim_start_matches([' ', '|']).trim());
    // The season leads the event's name: "2026 Qatar GP".
    let rest = rest
        .split_once(' ')
        .filter(|(year, _)| year.len() == 4 && year.chars().all(|c| c.is_ascii_digit()))
        .map_or(rest, |(_, event)| event);
    match rest.rsplit_once(" - ") {
        Some((event, session)) => {
            Playing { title: format!("{} · {}", event.trim(), session.trim()), session: session.trim().to_owned() }
        }
        None if rest.is_empty() => Playing { title: "F1 TV".to_owned(), session: String::new() },
        None => Playing { title: rest.to_owned(), session: String::new() },
    }
}

/// The card's artwork for F1 TV, drawn here as SVG: a red tile with "F1 TV" and the session.
pub fn tile(session: &str) -> String {
    let session: String = session.chars().take(24).collect::<String>().to_uppercase();
    let escaped = session
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;");
    let font = "system-ui, -apple-system, Helvetica, Arial, sans-serif";
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 400 600" width="400" height="600"><defs><linearGradient id="g" x1="0" y1="0" x2="0.4" y2="1"><stop offset="0" stop-color="#e10600"/><stop offset="1" stop-color="#4a0200"/></linearGradient></defs><rect width="400" height="600" fill="url(#g)"/><text x="200" y="300" text-anchor="middle" font-family="{font}" font-size="108" font-weight="800" font-style="italic" fill="#fff">F1 TV</text><text x="200" y="368" text-anchor="middle" font-family="{font}" font-size="28" font-weight="700" letter-spacing="3" fill="#fff" fill-opacity="0.85">{escaped}</text></svg>"##
    )
}

/// The session clock: what's left at `now`, counting down from the last update while the feed
/// says it's running ("Extrapolating"). "3:21" or "1:04:10".
fn clock_left(clock: &Value, now: Timestamp) -> Option<String> {
    let mut parts = clock["Remaining"].as_str()?.split(':').map(|p| p.parse::<i64>().ok());
    let (h, m, s) = (parts.next()??, parts.next()??, parts.next()??);
    let mut left = SignedDuration::from_secs(h * 3600 + m * 60 + s);
    if clock["Extrapolating"].as_bool() == Some(true)
        && let Ok(at) = clock["Utc"].as_str()?.parse::<Timestamp>()
    {
        left -= now.duration_since(at);
    }
    let secs = left.as_secs().max(0);
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    Some(if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") })
}

fn weather(w: &Value) -> String {
    let field = |key: &str| text(&w[key]);
    let number = |key: &str| field(key).parse::<f64>().ok();
    let mut parts = Vec::new();
    if let Some(air) = number("AirTemp") {
        parts.push(format!("Air {air:.0}°"));
    }
    if let Some(track) = number("TrackTemp") {
        parts.push(format!("Track {track:.0}°"));
    }
    if let Some(humidity) = number("Humidity") {
        parts.push(format!("Humidity {humidity:.0}%"));
    }
    if !parts.is_empty() {
        parts.push(if field("Rainfall") == "0" || field("Rainfall").is_empty() { "Dry".into() } else { "Rain".into() });
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn merges_updates_into_objects_and_arrays() {
        let mut topic = json!({ "Lines": { "1": { "Position": "2", "Stints": [{ "Compound": "SOFT", "TotalLaps": 3 }] } } });
        merge(&mut topic, json!({ "Lines": { "1": { "Position": "1", "Stints": { "0": { "TotalLaps": 4 }, "1": { "Compound": "HARD" } } } } }));
        merge(&mut topic, json!({ "Lines": { "44": { "Position": "2" } } }));
        assert_eq!(
            topic,
            json!({ "Lines": {
                "1": { "Position": "1", "Stints": [{ "Compound": "SOFT", "TotalLaps": 4 }, { "Compound": "HARD" }] },
                "44": { "Position": "2" },
            } })
        );
    }

    #[test]
    fn a_snapshot_replaces_every_topic_and_feeds_merge_into_one() {
        let mut topics = Map::new();
        topics.insert("LapCount".into(), json!({ "CurrentLap": 9 }));
        apply_message(&mut topics, json!({ "type": 3, "result": { "TimingData": { "Lines": {} } } })).unwrap();
        assert!(!topics.contains_key("LapCount"), "a new snapshot drops the last session's topics");
        let feed = json!({ "type": 1, "target": "feed", "arguments": ["TimingData", { "Lines": { "4": { "Position": "1" } } }, "2026-11-28T18:37:46Z"] });
        apply_message(&mut topics, feed).unwrap();
        assert_eq!(topics["TimingData"]["Lines"]["4"]["Position"], "1");
        assert!(apply_message(&mut topics, json!({ "type": 7, "error": "bye" })).is_err());
    }

    /// Qualifying, Q2, three drivers: one knocked out in Q1, one in the pits.
    fn qualifying() -> Map<String, Value> {
        let topics = json!({
            "SessionInfo": { "Type": "Qualifying", "Name": "Qualifying", "Meeting": { "Name": "Qatar Grand Prix" } },
            "SessionStatus": { "Status": "Started" },
            "TrackStatus": { "Status": "2" },
            "ExtrapolatedClock": { "Utc": "2026-11-28T18:36:00Z", "Remaining": "00:05:00", "Extrapolating": true },
            "DriverList": {
                "63": { "Tla": "RUS", "FullName": "George RUSSELL", "TeamColour": "00D7B6" },
                "1": { "Tla": "NOR", "FullName": "Lando NORRIS", "TeamColour": "F47600" },
                "5": { "Tla": "BOR", "FullName": "Gabriel BORTOLETO", "TeamColour": "<script>" },
                "_kf": true,
            },
            "TimingData": { "SessionPart": 2, "Lines": {
                "1": { "Position": "2", "BestLapTimes": [{ "Value": "1:22.6" }, { "Value": "1:22.3" }], "Stats": [{}, { "TimeDiffToFastest": "+0.224" }], "NumberOfLaps": 8, "InPit": true },
                "63": { "Position": "1", "BestLapTimes": [{ "Value": "1:22.5" }, { "Value": "1:22.079" }], "Stats": [{}, { "TimeDiffToFastest": "" }], "NumberOfLaps": 7 },
                "5": { "Position": "16", "BestLapTimes": [{ "Value": "1:23.9" }, {}], "BestLapTime": { "Value": "1:23.9" }, "KnockedOut": true, "NumberOfLaps": 5 },
            } },
            "TimingAppData": { "Lines": { "1": { "Stints": [{ "Compound": "SOFT", "TotalLaps": 3 }, { "Compound": "MEDIUM", "TotalLaps": 2 }] } } },
            "TimingStats": { "Lines": { "63": { "PersonalBestLapTime": { "Value": "1:22.079", "Position": 1 } } } },
            "WeatherData": { "AirTemp": "22.2", "TrackTemp": "26.1", "Humidity": "63.8", "Rainfall": "0" },
            "RaceControlMessages": { "Messages": [
                { "Utc": "2026-11-28T18:30:00", "Message": "YELLOW IN TRACK SECTOR 3", "Flag": "YELLOW" },
                { "Utc": "2026-11-28T18:31:00", "Message": "BLUE FLAG FOR CAR 5", "Flag": "BLUE" },
                { "Utc": "2026-11-28T18:32:00", "Message": "CLEAR IN TRACK SECTOR 3", "Flag": "CLEAR" },
            ] },
        });
        topics.as_object().unwrap().clone()
    }

    #[test]
    fn reads_qualifying() {
        let board = Board::from_topics(&qualifying(), at("2026-11-28T18:37:30Z")).unwrap();
        assert_eq!(board.title, "Qatar Grand Prix · Qualifying");
        assert_eq!((board.status, board.live), ("Live", true));
        assert_eq!(board.progress, "Q2 · 3:30 left", "the clock counts down from its last update");
        assert_eq!(board.track, Some(("Yellow flag", "yellow")));
        assert_eq!(board.weather, "Air 22° · Track 26° · Humidity 64% · Dry");
        assert_eq!(board.fastest.as_deref(), Some("RUS 1:22.079"));
        assert_eq!(board.columns, ["Best", "Gap", "Laps"]);

        let tlas: Vec<&str> = board.rows.iter().map(|r| r.tla.as_str()).collect();
        assert_eq!(tlas, ["RUS", "NOR", "BOR"]);
        let nor = &board.rows[1];
        assert_eq!(nor.cells, ["1:22.3", "+0.224", "8"].map(String::from), "Q2's best lap and gap");
        assert_eq!(nor.note, Some("Pit"));
        assert_eq!(nor.tyre.as_ref().map(|t| (t.letter, t.laps)), Some(("M", 2)));
        let bor = &board.rows[2];
        assert_eq!(bor.cells[0], "1:23.9", "falls back to the session's best lap");
        assert!(bor.out);
        assert_eq!(bor.colour, "8e8e93", "a colour that isn't hex isn't used");

        let messages: Vec<&str> = board.messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(messages, ["CLEAR IN TRACK SECTOR 3", "YELLOW IN TRACK SECTOR 3"], "newest first, no blue flags");
        assert_eq!(board.messages[0].tone, "green");
    }

    #[test]
    fn reads_a_race() {
        let topics = json!({
            "SessionInfo": { "Type": "Race", "Name": "Race", "Meeting": { "Name": "Qatar Grand Prix" } },
            "SessionStatus": { "Status": "Started" },
            "TrackStatus": { "Status": "4" },
            "LapCount": { "CurrentLap": 23, "TotalLaps": 57 },
            "TimingData": { "Lines": {
                "4": { "Position": "1", "GapToLeader": "LAP 23", "IntervalToPositionAhead": { "Value": "LAP 23" }, "NumberOfPitStops": 1 },
                "81": { "Position": "2", "GapToLeader": "+2.315", "IntervalToPositionAhead": { "Value": "+2.315", "Catching": true }, "NumberOfPitStops": 1 },
            } },
        });
        let board = Board::from_topics(topics.as_object().unwrap(), at("2026-11-29T16:40:00Z")).unwrap();
        assert_eq!(board.progress, "Lap 23 of 57");
        assert_eq!(board.track, Some(("Safety car", "orange")));
        assert_eq!(board.columns, ["Gap", "Int", "Stops"]);
        assert_eq!(board.rows[0].cells, ["Leader", "", "1"].map(String::from));
        assert_eq!(board.rows[1].cells, ["+2.315", "+2.315", "1"].map(String::from));
        assert_eq!(board.rows[1].tla, "#81", "a driver missing from the list shows by number");
    }

    #[test]
    fn the_strip_shows_the_top_three_while_live() {
        let now = at("2026-11-28T18:37:30Z");
        let strip = Board::from_topics(&qualifying(), now).unwrap().strip().unwrap();
        let leaders: Vec<(&str, &str)> = strip.leaders.iter().map(|l| (l.tla.as_str(), l.gap.as_str())).collect();
        assert_eq!(leaders, [("RUS", ""), ("NOR", "+0.224"), ("BOR", "")]);
        assert_eq!(strip.progress, "Q2 · 3:30 left");

        let mut finished = qualifying();
        finished.insert("SessionStatus".into(), json!({ "Status": "Finalised" }));
        assert!(Board::from_topics(&finished, now).unwrap().strip().is_none());
    }

    #[test]
    fn has_no_board_before_the_first_snapshot() {
        assert!(Board::from_topics(&Map::new(), at("2026-11-28T18:00:00Z")).is_none());
    }

    fn calendar() -> Vec<Weekend> {
        let json = json!({ "MRData": { "RaceTable": { "Races": [
            {
                "round": "21", "raceName": "Las Vegas Grand Prix", "date": "2026-11-22", "time": "04:00:00Z",
                "Circuit": { "circuitName": "Las Vegas Strip Street Circuit", "Location": { "locality": "Las Vegas", "country": "USA" } },
                "Qualifying": { "date": "2026-11-21", "time": "04:00:00Z" },
            },
            {
                "round": "22", "raceName": "Qatar Grand Prix", "date": "2026-11-29", "time": "16:00:00Z",
                "Circuit": { "circuitName": "Lusail International Circuit", "Location": { "locality": "Lusail", "country": "Qatar" } },
                "FirstPractice": { "date": "2026-11-27", "time": "13:30:00Z" },
                "SprintQualifying": { "date": "2026-11-27", "time": "17:30:00Z" },
                "Sprint": { "date": "2026-11-28", "time": "14:00:00Z" },
                "Qualifying": { "date": "2026-11-28", "time": "18:00:00Z" },
                "SecondPractice": { "date": "2026-11-28" },
            },
        ] } } });
        serde_json::from_value::<Calendar>(json).unwrap().weekends()
    }

    #[test]
    fn picks_the_weekend_that_isnt_over() {
        let weekends = calendar();
        let utc = TimeZone::UTC;
        let view = WeekendView::pick(&weekends, at("2026-11-28T18:20:00Z"), &utc).unwrap();
        assert_eq!(view.name, "Qatar Grand Prix");
        assert_eq!(view.round, "Round 22 of 2");
        assert_eq!(view.place, "Lusail International Circuit · Lusail, Qatar");
        assert_eq!(view.next.as_deref(), Some("Qualifying is on now"));
        let rows: Vec<(&str, &str, &str)> = view.sessions.iter().map(|s| (s.name, s.when.as_str(), s.state)).collect();
        assert_eq!(
            rows,
            [
                ("Practice 1", "Fri 13:30", "done"),
                ("Sprint Qualifying", "Fri 17:30", "done"),
                ("Sprint", "Sat 14:00", "done"),
                ("Qualifying", "Sat 18:00", "live"),
                ("Race", "Sun 16:00", "later"),
            ],
            "a session without a time is left out"
        );

        let view = WeekendView::pick(&weekends, at("2026-11-28T20:30:00Z"), &utc).unwrap();
        assert_eq!(view.next.as_deref(), Some("Race in 19 h 30 min"));
        assert_eq!(view.sessions.last().map(|s| s.state), Some("next"));
        assert!(WeekendView::pick(&weekends, at("2026-11-29T18:00:01Z"), &utc).is_none());
    }

    #[test]
    fn reads_what_f1_tv_plays_from_the_tab_title() {
        let p = playing("F1 TV | 2026 Qatar GP - Qualifying");
        assert_eq!(p, Playing { title: "Qatar GP · Qualifying".into(), session: "Qualifying".into() });
        assert_eq!(playing("F1 TV | 2026 Abu Dhabi GP - Sprint Qualifying").session, "Sprint Qualifying");
        assert_eq!(playing("F1 TV").title, "F1 TV");
        assert_eq!(playing("").title, "F1 TV");
        assert_eq!(playing("Season review").title, "Season review");
    }

    #[test]
    fn the_tile_escapes_the_session() {
        let svg = tile("Q&A <live>");
        assert!(svg.contains("Q&amp;A &lt;LIVE&gt;"));
        assert!(!svg.contains("<live>"));
    }

    /// F1 TV's page, trimmed: the shape its items come in, nested in containers.
    fn f1tv_page() -> Value {
        let item = |id: u64, subtype: &str, brief: &str, series: &str, start: &str, end: &str, href: &str| {
            let ms = |t: &str| at(t).as_millisecond();
            json!({
                "actions": [{ "key": "onClick", "href": href }],
                "metadata": {
                    "contentId": id, "contentSubtype": subtype, "titleBrief": brief, "title": brief,
                    "pictureUrl": if id == 1 { format!("{id}-abc/landscape_hero") } else { format!("{id}-abc") },
                    "emfAttributes": { "Series": series, "Meeting_Name": "Qatar Grand Prix", "sessionStartDate": ms(start), "sessionEndDate": ms(end) },
                },
            })
        };
        json!({ "resultObj": { "containers": [
            { "retrieveItems": { "resultObj": { "containers": [
                item(1, "LIVE", "Post-Qualifying Show", "FORMULA 1", "2026-11-28T19:00:00Z", "2026-11-28T19:30:00Z", "/detail/1/post-qualifying-show?action=play"),
                item(2, "LIVE_EVENT", "Race", "FORMULA 1", "2026-11-29T16:00:00Z", "2026-11-29T18:00:00Z", "/detail/2/2026-qatar-grand-prix?action=play"),
                item(3, "LIVE_EVENT", "Feature Race", "FORMULA 2", "2026-11-29T15:50:00Z", "2026-11-29T17:00:00Z", "/detail/3/f2?action=play"),
                item(4, "REPLAY", "Qualifying", "FORMULA 1", "2026-11-28T18:00:00Z", "2026-11-28T19:00:00Z", "/detail/4/q?action=play"),
                item(5, "LIVE_EVENT", "Sneaky", "FORMULA 1", "2026-11-29T16:00:00Z", "2026-11-29T18:00:00Z", "https://example.com/"),
            ] } } },
            { "retrieveItems": { "resultObj": { "containers": [
                item(2, "LIVE_EVENT", "Race", "FORMULA 1", "2026-11-29T16:00:00Z", "2026-11-29T18:00:00Z", "/detail/2/2026-qatar-grand-prix?action=play"),
            ] } } },
        ] } })
    }

    #[test]
    fn reads_f1_tvs_live_streams_once_each() {
        let streams = Broadcast::all(&f1tv_page());
        let ids: Vec<u64> = streams.iter().map(|b| b.id).collect();
        assert_eq!(ids, [1, 3, 2], "replays and links off F1 TV are skipped, repeats read once");
        assert_eq!(streams[1].label, "F2 Feature Race");
        assert_eq!(streams[2].url(), "https://f1tv.formula1.com/detail/2/2026-qatar-grand-prix?action=play");
        assert_eq!(streams[0].picture, "1-abc", "the image id, without the variant after it");
    }

    #[test]
    fn home_lists_what_is_on_then_what_starts_soon() {
        let streams = Broadcast::all(&f1tv_page());
        let at_qualifying = OnAir::pick(&streams, at("2026-11-28T19:10:00Z"));
        assert_eq!(at_qualifying.iter().map(|o| (o.id, o.when.as_str())).collect::<Vec<_>>(), [(1, "Live")]);

        let before_race = OnAir::pick(&streams, at("2026-11-29T15:45:00Z"));
        let listed: Vec<(u64, &str)> = before_race.iter().map(|o| (o.id, o.when.as_str())).collect();
        assert_eq!(listed, [(2, "In 15 min"), (3, "In 5 min")], "F1 first, even when F2 starts sooner");

        let during = OnAir::pick(&streams, at("2026-11-29T16:20:00Z"));
        assert_eq!(during.iter().map(|o| (o.id, o.live)).collect::<Vec<_>>(), [(2, true), (3, true)], "inside its slot counts as live");
        assert_eq!(during[0].image.as_deref(), Some("https://f1tv.formula1.com/image-resizer/image/2-abc?w=640&h=360&q=HI&o=L"));
    }

    #[test]
    fn counts_down_in_the_largest_units() {
        assert_eq!(countdown(SignedDuration::from_mins(12)), "12 min");
        assert_eq!(countdown(SignedDuration::from_mins(200)), "3 h 20 min");
        assert_eq!(countdown(SignedDuration::from_mins(3 * 1440 + 125)), "3 d 2 h");
        assert_eq!(countdown(SignedDuration::from_secs(20)), "1 min");
    }

    fn meeting(key: &str, name: &str, country: &str, start: &str) -> Value {
        json!({ "actions": [{ "href": format!("/page/{key}/x") }], "metadata": { "contentSubtype": "MEETING",
            "emfAttributes": { "MeetingKey": key, "Meeting_Name": name, "Meeting_Country_Name": country, "Meeting_Start_Date": start } } })
    }

    #[test]
    fn search_picks_the_weekends_matching_most_words() {
        let page = json!({ "resultObj": { "containers": [
            meeting("1297", "United States Grand Prix", "United States", "2026-10-23"),
            meeting("1302", "Abu Dhabi Grand Prix", "United Arab Emirates", "2026-12-04"),
            meeting("1300", "Las Vegas Grand Prix", "United States", "2026-11-19"),
            meeting("1301", "Qatar Grand Prix", "Qatar", "2026-11-27"),
        ] } });
        let meetings = Meeting::all(&page);
        let keys = |q: &str| Meeting::pick(&meetings, &words(q)).iter().map(|m| m.key.as_str()).collect::<Vec<_>>();

        assert_eq!(keys("Qatar Grand Prix"), ["1301"]);
        assert_eq!(keys("united states"), ["1300", "1297"], "both words, newest first; not Abu Dhabi");
        assert!(keys("formula 1 grand prix").is_empty(), "no word names a weekend");
    }

    #[test]
    fn search_narrows_a_weekends_videos_by_the_other_words() {
        let video = |id: u64, subtype: &str, title: &str, genre: &str, series: &str, start: i64| {
            json!({ "actions": [{ "href": format!("/detail/{id}/x?action=play") }], "metadata": { "contentSubtype": subtype,
                "contentId": id, "title": title, "genres": [genre], "duration": 7061, "emfAttributes": { "Series": series, "sessionStartDate": start } } })
        };
        let page = json!({ "resultObj": { "containers": [
            video(1, "REPLAY", "2026 Qatar GP - Qualifying", "Qualifying", "FORMULA 1", 2),
            video(6, "REPLAY", "2026 Qatar GP - F1 Kids", "Race", "FORMULA 1", 3),
            video(2, "REPLAY", "2026 Qatar Grand Prix", "Race", "FORMULA 1", 3),
            video(5, "REPLAY", "Post-Race Show - Qatar", "Post-Race Show", "FORMULA 1", 4),
            video(3, "PRESS CONFERENCE", "Post-Race Press Conference - Qatar", "Race", "FORMULA 1", 4),
            video(4, "REPLAY", "2026 Qatar GP - F2 Feature Race", "Race", "FORMULA 2", 5),
        ] } });
        let titles = |narrow: &[&str]| videos(&page, narrow).into_iter().map(|t| t.title).collect::<Vec<_>>();

        assert_eq!(
            titles(&[]),
            ["2026 Qatar Grand Prix", "2026 Qatar GP - F1 Kids", "2026 Qatar GP - Qualifying", "2026 Qatar GP - F2 Feature Race", "Post-Race Show - Qatar"]
        );
        assert_eq!(titles(&["qualifying"]), ["2026 Qatar GP - Qualifying"]);
        assert_eq!(titles(&["sprint"]).len(), 5, "a word nothing has narrows nothing");
        assert_eq!(videos(&page, &[])[0].detail, "Replay · 1 h 57 min");
    }
}
