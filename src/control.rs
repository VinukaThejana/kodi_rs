//! What the remote does to the TV, shared by the web routes (`routes`) and the agent's tools
//! (`mcp`). Each action works on whatever is on screen: Kodi, or the browser in its place.

use std::time::Duration;

use serde::Deserialize;
use tokio::process::Command;

use crate::{
    bluetooth::{Address, BluetoothError},
    browser::{self, BrowserError, Input, Key, Page, Site, SiteTitle},
    kodi::{self, Kodi, KodiError, Volume, VolumeStep},
    listen::ListenError,
    mpris::MprisError,
    routes::AppState,
    sound::{self, SoundError},
    views::{AddonItem, AddonPage, AudioSheet, Service, netflix_search_path},
};

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Kodi(#[from] KodiError),
    #[error(transparent)]
    Render(#[from] askama::Error),
    #[error("{0}")]
    Launch(String),
    #[error(transparent)]
    Listen(ListenError),
    #[error(transparent)]
    Bluetooth(#[from] BluetoothError),
    #[error(transparent)]
    Browser(#[from] BrowserError),
    #[error(transparent)]
    Mpris(#[from] MprisError),
    #[error(transparent)]
    Sound(#[from] SoundError),
    #[error("not a path in the {0} add-on")]
    ForeignPath(&'static str),
    #[error("That isn't a YouTube link or a direct video link")]
    NotPlayable,
}

impl AppError {
    /// What to tell the person (or agent) who asked: Kodi's own words for an RPC error, a plain
    /// sentence for a dead connection, the error itself otherwise.
    pub fn user_message(self) -> String {
        match self {
            Self::Kodi(KodiError::Rpc { message, .. }) => message,
            Self::Kodi(KodiError::Http(_)) => "Kodi didn't respond".to_owned(),
            other => other.to_string(),
        }
    }
}

impl From<ListenError> for AppError {
    fn from(e: ListenError) -> Self {
        match e {
            ListenError::Kodi(e) => Self::Kodi(e),
            other => Self::Listen(other),
        }
    }
}

pub type Result<T, E = AppError> = std::result::Result<T, E>;

/// A relative jump, capped at ten minutes either way.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(try_from = "i64")]
pub struct Seconds(i64);

impl TryFrom<i64> for Seconds {
    type Error = &'static str;

    fn try_from(n: i64) -> Result<Self, Self::Error> {
        if (-600..=600).contains(&n) { Ok(Self(n)) } else { Err("skip must be within ±600 seconds") }
    }
}

/// A position in the item, as a percentage of its length.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(try_from = "f64")]
pub struct Percent(f64);

impl TryFrom<f64> for Percent {
    type Error = &'static str;

    fn try_from(n: f64) -> Result<Self, Self::Error> {
        if (0.0..=100.0).contains(&n) { Ok(Self(n)) } else { Err("percent must be within 0–100") }
    }
}

/// In the browser: the page's media session over MPRIS, or Space when it has none (a page
/// whose player hasn't started).
pub async fn play_pause(app: &AppState) -> Result<()> {
    if browser::is_open().await {
        match app.mpris.play_pause().await {
            Err(MprisError::NoPlayer) => app.input.press(Key::Space)?,
            other => other?,
        }
        return Ok(());
    }
    Ok(app.kodi.play_pause().await?)
}

pub async fn stop(app: &AppState) -> Result<()> {
    if browser::is_open().await {
        return Ok(app.mpris.stop().await?);
    }
    Ok(app.kodi.stop().await?)
}

pub async fn skip(app: &AppState, seconds: Seconds) -> Result<()> {
    if browser::is_open().await {
        return Ok(app.mpris.skip(seconds.0).await?);
    }
    Ok(app.kodi.skip(seconds.0).await?)
}

pub async fn seek(app: &AppState, percent: Percent) -> Result<()> {
    if browser::is_open().await {
        return Ok(app.mpris.seek_to(percent.0).await?);
    }
    Ok(app.kodi.seek_to(percent.0).await?)
}

pub async fn step_volume(kodi: &Kodi, step: VolumeStep) -> Result<Volume> {
    if browser::is_open().await {
        return Ok(browser::step_volume(step).await?);
    }
    Ok(kodi.step_volume(step).await?)
}

pub async fn toggle_mute(kodi: &Kodi) -> Result<Volume> {
    if browser::is_open().await {
        return Ok(browser::toggle_mute().await?);
    }
    Ok(kodi.toggle_mute().await?)
}

/// The audio sheet as it stands. Bluetooth trouble only hides the headphones rows.
pub async fn audio_sheet(app: &AppState) -> Result<AudioSheet> {
    let headphones = app.bluetooth.headphones().await.unwrap_or_else(|e| {
        tracing::debug!("listing Bluetooth headphones: {e}");
        vec![]
    });
    if browser::is_open().await {
        return Ok(AudioSheet::load_browser(headphones).await?);
    }
    Ok(AudioSheet::load(&app.kodi, app.listen.sync_earlier_ms(), app.listen.sync_auto(), headphones).await?)
}

/// Kodi's output, or in the browser the system's default output, which Chrome plays to.
pub async fn set_output(app: &AppState, device: &str) -> Result<()> {
    if browser::is_open().await {
        return Ok(sound::set_output(device).await?);
    }
    app.kodi.set_audio_output(device).await?;
    // Picking "System Default" must cancel switching back to headphones; see `switch_back`.
    app.bluetooth.remember_choice(device);
    Ok(())
}

/// Connects paired Bluetooth headphones (taking them from e.g. a phone) and switches the sound
/// to them once their output appears, returning that output's id. Kodi's sound returns to them
/// if they drop out (see [`crate::bluetooth::Bluetooth::switch_back`]).
pub async fn connect_headphones(app: &AppState, address: &Address) -> Result<String> {
    let name = app.bluetooth.connect(address).await?;
    if browser::is_open().await {
        let Some(output) = wait_for_system_output(address, Duration::from_secs(10)).await? else {
            return Err(BluetoothError::NoOutput(name).into());
        };
        sound::set_output(&output).await?;
        return Ok(output);
    }
    let Some(output) = wait_for_output(&app.kodi, address, Duration::from_secs(10)).await? else {
        return Err(BluetoothError::NotInKodi(name).into());
    };
    app.kodi.set_audio_output(&output).await?;
    Ok(output)
}

/// [`wait_for_output`] for the system's outputs, which browser mode uses.
async fn wait_for_system_output(address: &Address, timeout: Duration) -> Result<Option<String>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let outputs = sound::outputs().await?;
        let found = outputs.options.iter().filter_map(|o| o.value.as_str()).find(|v| address.is_output(v));
        if let Some(device) = found {
            return Ok(Some(device.to_owned()));
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Polls Kodi's output list until the headphones' sink shows up (PipeWire adds it a moment
/// after the Bluetooth connection), returning its Kodi device id, or `None` after `timeout`.
async fn wait_for_output(kodi: &Kodi, address: &Address, timeout: Duration) -> Result<Option<String>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let outputs = kodi.audio_outputs().await?;
        let found = outputs.options.iter().filter_map(|o| o.value.as_str()).find(|v| address.is_output(v));
        if let Some(device) = found {
            return Ok(Some(device.to_owned()));
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Starts Kodi fullscreen on the TV as a transient systemd user unit, then waits for its API.
///
/// Refuses when a Kodi process already exists: a second instance can't get the screen or
/// the API port, and would only leave a hidden copy for the remote to talk to. Runs `kodi`
/// rather than `kodi-standalone` (see [`kodi::LAUNCH`]).
pub async fn turn_on(kodi: &Kodi) -> Result<()> {
    if kodi.is_online().await {
        return Ok(());
    }
    if kodi::process_running().await {
        return Err(AppError::Launch(
            "Kodi is already running but its remote control isn't reachable. Restart Kodi on the TV.".into(),
        ));
    }
    let out = Command::new("systemd-run")
        .args(["--user", "--unit=kodi", "--collect", "--quiet"])
        .args(kodi::LAUNCH)
        .output()
        .await
        .map_err(|e| AppError::Launch(format!("couldn't start Kodi: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(AppError::Launch(format!("couldn't start Kodi: {}", stderr.trim())));
    }
    if !wait_until(kodi, true, Duration::from_secs(20)).await {
        return Err(AppError::Launch("Kodi didn't come up within 20 seconds".into()));
    }
    Ok(())
}

/// Turns the TV app off: Kodi, or the browser without bringing Kodi back.
pub async fn turn_off(kodi: &Kodi) -> Result<()> {
    if browser::is_open().await {
        return Ok(browser::close(true).await?);
    }
    kodi.quit().await?;
    wait_until(kodi, false, Duration::from_secs(8)).await;
    Ok(())
}

/// Closes Kodi and opens `site` full screen on the TV in its place. Does nothing while the
/// browser is already open.
pub async fn open_site(kodi: &Kodi, site: Site) -> Result<()> {
    if !browser::is_open().await {
        close_kodi(kodi).await?;
        browser::open(site, None).await?;
    }
    Ok(())
}

/// Opens one of the open site's pages in the browser (a search, with `term`). A page the site
/// doesn't have, like F1 TV's search, leaves the TV where it is; so does a closed browser.
pub async fn go(input: &Input, page: Page, term: Option<&str>) -> Result<()> {
    let Some(site) = browser::open_site().await else { return Ok(()) };
    if let Some(url) = page.url(site, term) {
        input.navigate(&url)?;
    }
    Ok(())
}

/// Closes the browser; its unit starts Kodi again, which this waits for like [`turn_on`].
pub async fn back_to_kodi(kodi: &Kodi) -> Result<()> {
    browser::close(false).await?;
    if !wait_until(kodi, true, Duration::from_secs(25)).await {
        return Err(AppError::Launch("Kodi didn't come back within 25 seconds".into()));
    }
    Ok(())
}

/// What a search finds on each service, all searched at once. A service that fails, or has
/// nothing, gives an empty list.
pub struct Found {
    /// Kodi was on, so Netflix could be searched.
    pub kodi_online: bool,
    /// Netflix's titles (the first page); they play in Kodi.
    pub netflix: Vec<AddonItem>,
    pub apple_tv: Vec<SiteTitle>,
    /// The F1 TV weekend `query` names, with its videos (see `F1::search`).
    pub f1_tv: Vec<SiteTitle>,
}

/// Searches Netflix (through its Kodi add-on, so only while Kodi is on), Apple TV and F1 TV.
pub async fn search(app: &AppState, query: &str) -> Found {
    let netflix = async {
        let path = netflix_search_path(query);
        match app.kodi.directory(&path).await {
            Ok(found) => (true, AddonPage::new(Service::Netflix, &path, String::new(), false, found).titles),
            Err(KodiError::Offline) => (false, vec![]),
            // The add-on fails the listing when Netflix has no match.
            Err(e) => {
                tracing::debug!("Netflix search for {query:?}: {e}");
                (true, vec![])
            }
        }
    };
    let found_or_none = |what: &str, result: reqwest::Result<Vec<SiteTitle>>| {
        result.unwrap_or_else(|e| {
            tracing::warn!("couldn't search {what} for {query:?}: {e}");
            vec![]
        })
    };
    let ((kodi_online, netflix), apple_tv, f1_tv) =
        tokio::join!(netflix, app.apple_tv.search(query), app.f1.search(query, jiff::Timestamp::now()));
    Found {
        kodi_online,
        netflix,
        apple_tv: found_or_none("Apple TV", apple_tv),
        f1_tv: found_or_none("F1 TV", f1_tv),
    }
}

/// Opens a page of `site` on the TV, such as a title found by [`search`] (see [`show_site`]).
pub async fn open_page(app: &AppState, site: Site, path: &str) -> Result<()> {
    let Some(url) = site.page_url(path) else {
        return Err(AppError::Launch(format!("that isn't a page of {}", site.name())));
    };
    show_site(app, site, Some(&url)).await
}

/// Opens an F1 TV stream on the TV (see [`show_site`]).
pub async fn watch_f1(app: &AppState, id: u64) -> Result<()> {
    let Some(url) = app.f1.player_url(id).await else {
        return Err(AppError::Launch("F1 TV doesn't list that stream any more".into()));
    };
    show_site(app, Site::F1Tv, Some(&url)).await
}

/// Puts `site` on the TV at `url` (its home page when `None`): the open browser goes straight
/// there if it has `site`; otherwise Kodi, or the other site, closes and `site` opens. With no
/// `url`, a browser already on `site` stays where it is.
pub async fn show_site(app: &AppState, site: Site, url: Option<&str>) -> Result<()> {
    match browser::open_site().await {
        Some(open) if open == site => {
            if let Some(url) = url {
                app.input.navigate(url)?;
            }
        }
        Some(_) => {
            browser::close(true).await?;
            if !browser::closed_within(Duration::from_secs(8)).await {
                return Err(AppError::Launch(format!("the browser didn't close, so {} can't open", site.name())));
            }
            browser::open(site, url).await?;
        }
        None => {
            close_kodi(&app.kodi).await?;
            browser::open(site, url).await?;
        }
    }
    Ok(())
}

/// Quits Kodi and waits for its process to go, since the browser needs the screen. Kodi can
/// hang at "Stopping all" on add-on threads after it has saved its settings; then its unit is
/// killed. (Stopping it would wait out systemd's 90 s stop timeout, since the hung process
/// ignores SIGTERM.)
async fn close_kodi(kodi: &Kodi) -> Result<()> {
    if kodi.is_online().await {
        kodi.quit().await?;
    }
    let gone = || async {
        while kodi::process_running().await {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    };
    if tokio::time::timeout(Duration::from_secs(12), gone()).await.is_err() {
        tracing::warn!("Kodi didn't exit; killing its unit");
        let _ = Command::new("systemctl").args(["--user", "kill", "--signal=SIGKILL", "kodi"]).status().await;
        if tokio::time::timeout(Duration::from_secs(5), gone()).await.is_err() {
            return Err(AppError::Launch("Kodi is still running on the TV, so the browser can't open".into()));
        }
    }
    Ok(())
}

/// Polls until Kodi's online state matches `online`; returns whether it did before `timeout`.
async fn wait_until(kodi: &Kodi, online: bool, timeout: Duration) -> bool {
    let poll = async {
        while kodi.is_online().await != online {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    };
    tokio::time::timeout(timeout, poll).await.is_ok()
}
