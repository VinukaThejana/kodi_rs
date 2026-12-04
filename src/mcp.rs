//! The agent's tools: an MCP server (Streamable HTTP) at `/mcp`, built on [`control`] and the
//! same Kodi, browser and F1 code as the web remote.
//!
//! The agent gets named actions only. There is no pointer, clicking or typing in the browser
//! (that is how an agent ends up on "Buy" or "Subscribe"), nothing that signs in or changes
//! accounts, and nothing that reaches Kodi's settings or files. Titles are addressed by the
//! opaque ids [`Target`] makes, which only lead into the library, the Netflix add-on, or pages of
//! Apple TV and F1 TV.
//!
//! `/mcp` answers this machine only: the caller's socket address must be loopback (see
//! [`loopback_only`]), and rmcp refuses requests whose `Host` isn't loopback or that carry an
//! `Origin` header, so a web page can't drive the TV through someone's browser.

use std::{fmt::Debug, net::SocketAddr};

use axum::{
    Router,
    extract::{ConnectInfo, Request},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use jiff::Timestamp;
use rmcp::{
    ServerHandler,
    handler::server::wrapper::{Json, Parameters},
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    bluetooth::Address,
    browser::{self, Page, Site},
    control::{self, AppError, Percent, Seconds},
    kodi::{KodiError, NavKey, Subtitle, VolumeStep},
    routes::AppState,
    target::Target,
    views::{AddonItem, AddonPage, Choice, Row, Status},
};

/// `/mcp`, for the router in `main`. Needs the server's connection info (see [`loopback_only`]).
pub fn router(app: AppState) -> Router {
    let config = StreamableHttpServerConfig::default().enforce_origin_validation();
    let service: StreamableHttpService<Tv, LocalSessionManager> =
        StreamableHttpService::new(move || Ok(Tv { app: app.clone() }), Default::default(), config);
    Router::new().route_service("/mcp", service).layer(middleware::from_fn(loopback_only))
}

/// Refuses anyone but this machine: the rest of the remote is open to the network, the
/// agent's endpoint isn't.
async fn loopback_only(ConnectInfo(peer): ConnectInfo<SocketAddr>, req: Request, next: Next) -> Response {
    if !peer.ip().to_canonical().is_loopback() {
        tracing::warn!("refused /mcp from {peer}");
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

/// One agent session's view of the TV. Cheap to make: it shares the app's handles.
#[derive(Clone)]
pub struct Tv {
    app: AppState,
}

/// A tool's failure as the agent reads it.
type ToolResult<T> = Result<T, String>;

fn fail(e: impl Into<AppError>) -> String {
    e.into().user_message()
}

/// Logs a tool call, so the journal shows what the agent did.
fn called(tool: &str, args: impl Debug) {
    tracing::info!("mcp {tool} {args:?}");
}

/// Something to play or open, from `search`, `home_row` or `list`.
#[derive(Serialize, JsonSchema)]
struct Entry {
    /// Pass to `play` when `plays` is true, otherwise to `list`.
    id: String,
    title: String,
    /// Year for titles; season and episode, or running time, for episodes.
    #[serde(skip_serializing_if = "String::is_empty")]
    detail: String,
    plays: bool,
    /// How far it was watched, for items started but not finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    progress_percent: Option<f64>,
    /// Library episodes only: watched to the end at least once.
    #[serde(skip_serializing_if = "Option::is_none")]
    watched: Option<bool>,
}

impl From<AddonItem> for Entry {
    fn from(item: AddonItem) -> Self {
        Self {
            id: item.target.to_string(),
            plays: item.target.plays(),
            progress_percent: item.progress.and_then(|p| p.parse().ok()),
            title: item.title,
            detail: item.detail,
            watched: None,
        }
    }
}

fn entries(items: impl IntoIterator<Item = AddonItem>) -> Vec<Entry> {
    items.into_iter().map(Entry::from).collect()
}

/// Where the TV's picture comes from.
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Screen {
    Kodi,
    AppleTv,
    F1Tv,
    /// Neither Kodi nor the browser is running.
    Off,
    /// Kodi runs but its remote control API doesn't answer; restart it on the TV.
    Unreachable,
}

#[derive(Serialize, JsonSchema)]
struct NowPlaying {
    screen: Screen,
    /// `None` when nothing plays.
    playing: Option<Playing>,
    /// Kodi's volume, 0–100; `None` while the browser is on screen.
    volume: Option<u8>,
    muted: bool,
}

#[derive(Serialize, JsonSchema)]
struct Playing {
    title: String,
    /// The show and episode, the year, or the site.
    subtitle: String,
    position_seconds: u64,
    duration_seconds: u64,
    paused: bool,
    /// A live stream, which can't be skipped or seeked.
    live: bool,
}

#[derive(Deserialize, JsonSchema)]
struct SearchArgs {
    /// A title, or part of one; for F1 TV, a race weekend ("Qatar", "Abu Dhabi qualifying").
    query: String,
}

#[derive(Serialize, JsonSchema)]
struct SearchResults {
    /// False while Kodi is off (the browser is on the TV, or the TV is off): the library and
    /// Netflix weren't searched.
    kodi_searched: bool,
    library_movies: Vec<Entry>,
    library_shows: Vec<Entry>,
    /// Netflix's matches (the first page). Netflix answers loosely: check the titles.
    netflix: Vec<Entry>,
    /// Apple TV's movies and shows. `play` opens the title's page in the browser; starting it
    /// there is left to the person with the remote.
    apple_tv: Vec<Entry>,
    /// The F1 TV race weekend the query names (its page lists the whole weekend), then its
    /// sessions, shows and highlights: live first, then F1 before F2 and F3, newest first.
    /// `play` opens one in the browser, and a live or replayed session starts playing.
    f1_tv: Vec<Entry>,
}

/// A library listing, or nothing while Kodi is off.
fn unless_off<T>(result: Result<Vec<T>, KodiError>) -> ToolResult<Vec<T>> {
    match result {
        Ok(found) => Ok(found),
        Err(KodiError::Offline) => Ok(vec![]),
        Err(e) => Err(fail(e)),
    }
}

#[derive(Deserialize, JsonSchema)]
struct RowArgs {
    row: Row,
}

#[derive(Deserialize, JsonSchema)]
struct IdArgs {
    /// An id from `search`, `home_row` or `list`, exactly as given.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct SkipArgs {
    /// Seconds to jump; negative goes back. At most 600 either way.
    seconds: i64,
}

#[derive(Deserialize, JsonSchema)]
struct SeekArgs {
    /// Where to go, as a percentage of the item's length (0–100).
    percent: f64,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum VolumeChange {
    Up,
    Down,
    /// Toggles mute.
    Mute,
}

#[derive(Deserialize, JsonSchema)]
struct VolumeArgs {
    change: VolumeChange,
}

#[derive(Serialize, JsonSchema)]
struct VolumeLevel {
    /// 0–100.
    volume: u8,
    muted: bool,
}

#[derive(Deserialize, JsonSchema)]
struct PressArgs {
    key: NavKey,
}

/// A choice in the audio menu.
#[derive(Serialize, JsonSchema)]
struct AudioChoice {
    /// What to pass back to the matching `set_*` tool or `connect_headphones`.
    value: String,
    title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    detail: String,
    selected: bool,
}

impl From<Choice> for AudioChoice {
    fn from(c: Choice) -> Self {
        Self { value: c.value, title: c.title, detail: c.detail, selected: c.selected }
    }
}

fn choices(list: Vec<Choice>) -> Vec<AudioChoice> {
    list.into_iter().map(AudioChoice::from).collect()
}

#[derive(Serialize, JsonSchema)]
struct AudioOptions {
    /// Audio tracks of what Kodi plays; empty in the browser.
    audio_tracks: Vec<AudioChoice>,
    /// Subtitle tracks of what Kodi plays; empty in the browser.
    subtitles: Vec<AudioChoice>,
    subtitles_off: bool,
    /// Where the sound goes now (Kodi's outputs, or the system's while the browser is open).
    outputs: Vec<AudioChoice>,
    /// Paired Bluetooth headphones that aren't an output yet; `connect_headphones` takes one.
    headphones: Vec<AudioChoice>,
}

#[derive(Deserialize, JsonSchema)]
struct TrackArgs {
    /// An audio track's `value` from `audio_options`.
    index: i64,
}

#[derive(Deserialize, JsonSchema)]
struct SubtitleArgs {
    /// A subtitle track's `value` from `audio_options`; leave out to turn subtitles off.
    index: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
struct OutputArgs {
    /// An output's `value` from `audio_options`.
    device: String,
}

#[derive(Deserialize, JsonSchema)]
struct HeadphonesArgs {
    /// A headphones `value` from `audio_options`: the Bluetooth address.
    address: String,
}

#[derive(Serialize, JsonSchema)]
struct F1Schedule {
    /// This race weekend, or the next; `None` between seasons.
    weekend: Option<F1Weekend>,
    /// F1 TV streams live now or starting soon; `watch_f1` takes their ids.
    streams: Vec<F1Stream>,
}

#[derive(Serialize, JsonSchema)]
struct F1Weekend {
    name: String,
    round: String,
    place: String,
    /// "Qualifying is on now", "Race in 19 h 30 min".
    next: Option<String>,
    sessions: Vec<F1Session>,
}

#[derive(Serialize, JsonSchema)]
struct F1Session {
    name: String,
    /// Local day and time, "Sat 23:30".
    when: String,
    /// "done", "live", "next" or "later".
    state: String,
}

#[derive(Serialize, JsonSchema)]
struct F1Stream {
    id: u64,
    label: String,
    meeting: String,
    /// "Live" or "In 12 min".
    when: String,
    live: bool,
}

#[derive(Deserialize, JsonSchema)]
struct WatchArgs {
    /// A stream id from `f1_schedule`.
    stream_id: u64,
}

#[derive(Deserialize, JsonSchema)]
struct AppleTvArgs {
    /// What to search Apple TV for; leave out for its home page.
    search: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Power {
    On,
    Off,
}

#[derive(Deserialize, JsonSchema)]
struct PowerArgs {
    /// `on` starts Kodi; `off` closes Kodi or the browser, whichever is on screen.
    power: Power,
}

impl Tv {
    /// Kodi-only actions need Kodi in front: with the browser open, Kodi isn't running, and
    /// "Kodi is off" would send the agent to turn it on over the browser.
    async fn require_kodi(&self) -> ToolResult<()> {
        match browser::open_site().await {
            Some(site) => Err(format!("{} is on the TV instead of Kodi; call back_to_kodi first", site.name())),
            None => Ok(()),
        }
    }
}

#[tool_router]
impl Tv {
    /// What's on the TV: Kodi, Apple TV or F1 TV in the browser, or nothing; what plays and
    /// how far in; and the volume.
    #[tool(annotations(read_only_hint = true))]
    async fn now_playing(&self) -> ToolResult<Json<NowPlaying>> {
        let app = &self.app;
        let status = Status::load(&app.kodi, &app.mpris, &app.f1).await;
        let screen = match (status.browser, status.online, status.unreachable) {
            (Some(Site::AppleTv), ..) => Screen::AppleTv,
            (Some(Site::F1Tv), ..) => Screen::F1Tv,
            (None, true, _) => Screen::Kodi,
            (None, false, true) => Screen::Unreachable,
            (None, false, false) => Screen::Off,
        };
        let volume = if status.online { app.kodi.volume().await.ok() } else { None };
        let playing = status.now.map(|n| Playing {
            title: n.title,
            subtitle: n.subtitle,
            position_seconds: n.position,
            duration_seconds: n.duration,
            paused: n.paused,
            live: n.live,
        });
        Ok(Json(NowPlaying { screen, playing, volume: volume.as_ref().map(|v| v.volume), muted: status.muted }))
    }

    /// Finds titles in the library and on Netflix (both through Kodi), Apple TV and F1 TV,
    /// all at once.
    #[tool(annotations(read_only_hint = true))]
    async fn search(&self, Parameters(args): Parameters<SearchArgs>) -> ToolResult<Json<SearchResults>> {
        called("search", &args.query);
        let query = args.query.trim();
        if query.is_empty() {
            return Err("query is empty".into());
        }
        let kodi = &self.app.kodi;
        let (movies, shows, found) = tokio::join!(kodi.movies(), kodi.tv_shows(), control::search(&self.app, query));
        let lowered = query.to_lowercase();
        let matches = |title: &str| title.to_lowercase().contains(&lowered);
        let sites = |titles: Vec<browser::SiteTitle>| entries(titles.into_iter().map(AddonItem::from));
        Ok(Json(SearchResults {
            kodi_searched: found.kodi_online,
            library_movies: entries(unless_off(movies)?.into_iter().filter(|m| matches(&m.title)).map(AddonItem::from)),
            library_shows: entries(unless_off(shows)?.into_iter().filter(|s| matches(&s.title)).map(AddonItem::from)),
            netflix: entries(found.netflix),
            apple_tv: sites(found.apple_tv),
            f1_tv: sites(found.f1_tv),
        }))
    }

    /// One row of Kodi's home screen, such as Netflix's Continue Watching or My List. A
    /// Netflix row is empty when Netflix doesn't show that list today.
    #[tool(annotations(read_only_hint = true))]
    async fn home_row(&self, Parameters(args): Parameters<RowArgs>) -> ToolResult<Json<Vec<Entry>>> {
        self.require_kodi().await?;
        Ok(Json(entries(args.row.load(&self.app.kodi).await.map_err(fail)?)))
    }

    /// What's inside an id that doesn't play: a show's episodes, a Netflix show's seasons, a
    /// season's episodes.
    #[tool(annotations(read_only_hint = true))]
    async fn list(&self, Parameters(args): Parameters<IdArgs>) -> ToolResult<Json<Vec<Entry>>> {
        called("list", &args.id);
        let target = args.id.parse::<Target>().map_err(|e| e.to_string())?;
        self.require_kodi().await?;
        let kodi = &self.app.kodi;
        match target {
            Target::Show(id) => {
                let episodes = kodi.episodes(id).await.map_err(fail)?;
                Ok(Json(
                    episodes
                        .into_iter()
                        .map(|e| {
                            let watched = e.playcount > 0;
                            Entry { watched: Some(watched), ..Entry::from(AddonItem::from(e)) }
                        })
                        .collect(),
                ))
            }
            Target::AddonFolder { service, path } => {
                let found = kodi.directory(&path).await.map_err(fail)?;
                let page = AddonPage::new(service, &path, String::new(), false, found);
                Ok(Json(entries(page.titles.into_iter().chain(page.episodes).chain(page.folders))))
            }
            _ => Err("that id plays; pass it to play".into()),
        }
    }

    /// Plays an id from `search`, `home_row` or `list`: in Kodi, resuming where it was left,
    /// or for an Apple TV or F1 TV id, by opening its page in the browser in Kodi's place.
    #[tool]
    async fn play(&self, Parameters(args): Parameters<IdArgs>) -> ToolResult<String> {
        called("play", &args.id);
        let target = args.id.parse::<Target>().map_err(|e| e.to_string())?;
        if target.plays() && !matches!(target, Target::Page { .. }) {
            self.require_kodi().await?;
        }
        let kodi = &self.app.kodi;
        match target {
            Target::Movie(id) => kodi.play_movie(id).await.map_err(fail)?,
            Target::Episode(id) => kodi.play_episode(id).await.map_err(fail)?,
            Target::AddonFile { path, .. } => kodi.play_file(&path).await.map_err(fail)?,
            Target::Page { site, path } => {
                control::open_page(&self.app, site, &path).await.map_err(fail)?;
                return Ok(format!("{} is opening on the TV", site.name()));
            }
            Target::Show(_) | Target::AddonFolder { .. } => return Err("that id is a folder; pass it to list".into()),
        }
        Ok("Started".into())
    }

    /// Pauses what plays, or resumes it, in Kodi or the browser.
    #[tool]
    async fn pause_resume(&self) -> ToolResult<String> {
        called("pause_resume", ());
        control::play_pause(&self.app).await.map_err(fail)?;
        Ok("Done".into())
    }

    /// Stops what plays, in Kodi or the browser.
    #[tool]
    async fn stop(&self) -> ToolResult<String> {
        called("stop", ());
        control::stop(&self.app).await.map_err(fail)?;
        Ok("Stopped".into())
    }

    /// Jumps forward or back from the current position.
    #[tool]
    async fn skip(&self, Parameters(args): Parameters<SkipArgs>) -> ToolResult<String> {
        called("skip", args.seconds);
        let seconds = Seconds::try_from(args.seconds)?;
        control::skip(&self.app, seconds).await.map_err(fail)?;
        Ok("Done".into())
    }

    /// Jumps to a point in what plays, as a percentage of its length.
    #[tool]
    async fn seek(&self, Parameters(args): Parameters<SeekArgs>) -> ToolResult<String> {
        called("seek", args.percent);
        let percent = Percent::try_from(args.percent)?;
        control::seek(&self.app, percent).await.map_err(fail)?;
        Ok("Done".into())
    }

    /// Turns the volume up or down a step, or toggles mute; returns the new level.
    #[tool]
    async fn volume(&self, Parameters(args): Parameters<VolumeArgs>) -> ToolResult<Json<VolumeLevel>> {
        called("volume", &args.change);
        let kodi = &self.app.kodi;
        let level = match args.change {
            VolumeChange::Up => control::step_volume(kodi, VolumeStep::Up).await,
            VolumeChange::Down => control::step_volume(kodi, VolumeStep::Down).await,
            VolumeChange::Mute => control::toggle_mute(kodi).await,
        }
        .map_err(fail)?;
        Ok(Json(VolumeLevel { volume: level.volume, muted: level.muted }))
    }

    /// Presses a key on Kodi's remote, such as Select to answer "Are you still watching?".
    /// Kodi only: refused while the browser is on screen.
    #[tool]
    async fn press(&self, Parameters(args): Parameters<PressArgs>) -> ToolResult<String> {
        called("press", args.key);
        self.require_kodi().await?;
        self.app.kodi.nav(args.key).await.map_err(fail)?;
        Ok("Pressed".into())
    }

    /// Audio tracks, subtitles, sound outputs and Bluetooth headphones, with what's selected.
    #[tool(annotations(read_only_hint = true))]
    async fn audio_options(&self) -> ToolResult<Json<AudioOptions>> {
        let sheet = control::audio_sheet(&self.app).await.map_err(fail)?;
        Ok(Json(AudioOptions {
            audio_tracks: choices(sheet.tracks),
            subtitles: choices(sheet.subtitles),
            subtitles_off: sheet.subtitles_off,
            outputs: choices(sheet.outputs),
            headphones: choices(sheet.headphones),
        }))
    }

    /// Switches what Kodi plays to another audio track.
    #[tool]
    async fn set_audio_track(&self, Parameters(args): Parameters<TrackArgs>) -> ToolResult<String> {
        called("set_audio_track", args.index);
        self.require_kodi().await?;
        self.app.kodi.set_audio_stream(args.index).await.map_err(fail)?;
        Ok("Done".into())
    }

    /// Shows a subtitle track in Kodi, or turns subtitles off.
    #[tool]
    async fn set_subtitles(&self, Parameters(args): Parameters<SubtitleArgs>) -> ToolResult<String> {
        called("set_subtitles", args.index);
        self.require_kodi().await?;
        let subtitle = args.index.map_or(Subtitle::Off, Subtitle::Track);
        self.app.kodi.set_subtitle(subtitle).await.map_err(fail)?;
        Ok("Done".into())
    }

    /// Sends the sound to one of the outputs `audio_options` lists.
    #[tool]
    async fn set_audio_output(&self, Parameters(args): Parameters<OutputArgs>) -> ToolResult<String> {
        called("set_audio_output", &args.device);
        // Kodi takes any string as its device and goes silent on a wrong one.
        let sheet = control::audio_sheet(&self.app).await.map_err(fail)?;
        if !sheet.outputs.iter().any(|o| o.value == args.device) {
            return Err("not an output audio_options lists".into());
        }
        control::set_output(&self.app, &args.device).await.map_err(fail)?;
        Ok("Done".into())
    }

    /// Connects paired Bluetooth headphones (taking them from a phone if need be) and sends
    /// the sound to them.
    #[tool]
    async fn connect_headphones(&self, Parameters(args): Parameters<HeadphonesArgs>) -> ToolResult<String> {
        called("connect_headphones", &args.address);
        let address = Address::try_from(args.address)?;
        let output = control::connect_headphones(&self.app, &address).await.map_err(fail)?;
        Ok(format!("Sound goes to {output}"))
    }

    /// This race weekend's sessions, and F1 TV's streams that are live or start soon.
    #[tool(annotations(read_only_hint = true))]
    async fn f1_schedule(&self) -> ToolResult<Json<F1Schedule>> {
        let f1 = &self.app.f1;
        let now = Timestamp::now();
        let (weekend, streams) = tokio::join!(f1.weekend(now), f1.on_air(now));
        let weekend = weekend.map_err(|e| e.to_string())?.map(|w| F1Weekend {
            name: w.name,
            round: w.round,
            place: w.place,
            next: w.next,
            sessions: w
                .sessions
                .into_iter()
                .map(|s| F1Session { name: s.name.to_owned(), when: s.when, state: s.state.to_owned() })
                .collect(),
        });
        let streams = streams
            .into_iter()
            .map(|s| F1Stream { id: s.id, label: s.label, meeting: s.meeting, when: s.when, live: s.live })
            .collect();
        Ok(Json(F1Schedule { weekend, streams }))
    }

    /// Puts an F1 TV stream on the TV, in the browser in Kodi's place.
    #[tool]
    async fn watch_f1(&self, Parameters(args): Parameters<WatchArgs>) -> ToolResult<String> {
        called("watch_f1", args.stream_id);
        control::watch_f1(&self.app, args.stream_id).await.map_err(fail)?;
        Ok("F1 TV is opening on the TV".into())
    }

    /// Opens Apple TV in the browser in Kodi's place, on its home page or a search. Picking
    /// and starting a title there is left to the person with the remote.
    #[tool]
    async fn open_apple_tv(&self, Parameters(args): Parameters<AppleTvArgs>) -> ToolResult<String> {
        called("open_apple_tv", &args.search);
        let page = if args.search.is_some() { Page::Search } else { Page::Home };
        let url = page.url(Site::AppleTv, args.search.as_deref());
        control::show_site(&self.app, Site::AppleTv, url.as_deref()).await.map_err(fail)?;
        Ok("Apple TV is opening on the TV".into())
    }

    /// Closes the browser and brings Kodi back.
    #[tool]
    async fn back_to_kodi(&self) -> ToolResult<String> {
        called("back_to_kodi", ());
        if !browser::is_open().await {
            return Ok("Kodi is already on the TV".into());
        }
        control::back_to_kodi(&self.app.kodi).await.map_err(fail)?;
        Ok("Kodi is back".into())
    }

    /// Starts Kodi, or closes whatever is on the TV.
    #[tool]
    async fn tv(&self, Parameters(args): Parameters<PowerArgs>) -> ToolResult<String> {
        called("tv", &args.power);
        let kodi = &self.app.kodi;
        match args.power {
            Power::On => control::turn_on(kodi).await.map_err(fail)?,
            Power::Off => control::turn_off(kodi).await.map_err(fail)?,
        }
        Ok("Done".into())
    }
}

/// `instructions` tells the agent how the TV is set up and how ids work.
#[tool_handler(
    name = "kodi-remote",
    instructions = "\
Controls the TV in the living room. Kodi plays the local library and Netflix. Apple TV+ and \
F1 TV play in a full-screen browser that replaces Kodi while it's open; `back_to_kodi` closes \
it. Start with `now_playing` to see what's on screen. `search` looks everywhere at once; for \
F1, search by race weekend (\"Qatar\", \"Abu Dhabi qualifying\"). Titles are addressed by ids \
from `search`, `home_row` and `list`: pass them back exactly as given, never build one \
yourself. An id with `plays: true` goes to `play`; any other goes to `list`. Playing an Apple \
TV title opens its page; the person with the remote starts it there."
)]
impl ServerHandler for Tv {}
