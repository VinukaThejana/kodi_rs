# Kodi Remote

A self-hosted web remote for [Kodi](https://kodi.tv), styled after the Apple TV remote.
It runs on the same Linux machine as Kodi and works in any browser on your network, so
your phone or laptop becomes the remote. On an iPhone you can add it to the home screen
and it behaves like an app.

- **Remote**: a touch surface you can tap or swipe (like the Siri Remote's clickpad),
  plus Back, Home, Play/Pause, Mute and volume. Keyboard works too on a laptop.
- **Now Playing**: artwork, a progress bar you can drag to seek, skip back 10s or
  forward 30s, and stop.
- **Library**: browse movies and TV shows with posters and resume points. Shows have
  seasons, episodes and a "next episode" button. Tap anything to play it on the TV.
  **Home** has the rows of Kodi's home screen: Netflix's Continue Watching, My List,
  Trending Now and Recently Added, plus the library's in-progress and new movies and shows.
  A Netflix row appears only while that list is on the profile's Netflix home page.
- **Search**: one search across Netflix, Apple TV and F1 TV. Netflix titles play in Kodi;
  Apple TV titles and F1 TV sessions open in the browser on the TV (see
  [Search](#search)).
- **Audio menu**: switch audio track, subtitles and sound output (TV, speakers, …).
  Paired Bluetooth headphones are listed even when they aren't connected (say your
  phone has the AirPods); tapping one connects it and moves Kodi's sound there. Pair
  them once with `bluetoothctl` first.
- **System media controls**: what's playing shows up on the iPhone lock screen, in
  Control Center and in macOS Now Playing, and play/pause/skip from there control Kodi.
- **Listen on this device** (optional): stream Kodi's sound to the browser you're
  using, for example to listen on a laptop while watching the TV, with a **Sync**
  control to line the sound up with the picture.
- **Turn Kodi on and off** from the remote (see [Turn On / Turn Off](#turn-on--turn-off)).
- **Apple TV and F1 TV in the browser** (optional): neither plays in Kodi here, so the
  Apple TV and F1 TV tabs open tv.apple.com or f1tv.formula1.com full screen on the TV in
  Kodi's place, and the remote's pad becomes a trackpad (see
  [Apple TV in the browser](#apple-tv-in-the-browser)).
- **An MCP endpoint for AI agents**: Claude Code or Claude Desktop on the same machine can
  search, play, pause, switch audio and subtitles, move the sound to headphones, and put
  F1 TV or Apple TV on screen (see [AI agents (MCP)](#ai-agents-mcp)).

It's a small Rust server ([Axum](https://github.com/tokio-rs/axum)) that renders HTML
for [htmx](https://htmx.org) and talks to Kodi over its JSON-RPC API. Everything it
serves, including CSS, JavaScript and icons, is compiled into one binary.

## Contents

1. [Requirements](#requirements)
2. [Enable Kodi's remote control API](#1-enable-kodis-remote-control-api)
3. [Build and install the remote](#2-build-and-install-the-remote)
4. [Open it on your phone or laptop](#3-open-it-on-your-phone-or-laptop)
5. [Optional: serve it under a path with nginx](#4-optional-serve-it-under-a-path-with-nginx)
6. [Optional: Listen on this device](#5-optional-listen-on-this-device)
7. [Turn On / Turn Off](#turn-on--turn-off)
8. [Apple TV in the browser](#apple-tv-in-the-browser)
9. [AI agents (MCP)](#ai-agents-mcp)
10. [Using it](#using-it)
10. [Configuration](#configuration)
11. [Troubleshooting](#troubleshooting)
12. [Security](#security)
13. [Development](#development)

## Requirements

- **Linux with systemd**, on the machine that runs Kodi. The remote talks to Kodi on
  `127.0.0.1`, so it has to run on the same machine.
- **Kodi 21 (Omega) or newer.** Older versions may work, but the remote was built
  against Kodi 21's JSON-RPC API (version 13).
- **Rust 1.85 or newer** to build it ([rustup.rs](https://rustup.rs)).
- For **Listen on this device** only:
  - PipeWire, with `pipewire-pulse`
  - `ffmpeg` built with PulseAudio input and the `libopus` encoder (most distro
    packages are)
  - [go2rtc](https://github.com/AlexxIT/go2rtc), a single self-contained binary

## 1. Enable Kodi's remote control API

In Kodi, go to **Settings → Services → Control** and set:

| Setting | Value |
|---|---|
| Allow remote control via HTTP | **On** |
| Port | `8080` (the default; change `KODI_URL` if you use another) |
| Username | `kodi` (or anything; set `KODI_USER` to match) |
| Password | **set one**. Kodi refuses HTTP control without a password |

"Allow remote control from applications on other systems" can stay **off**. Only the
remote server talks to Kodi, and it does so locally.

Check it works (replace the password):

```sh
curl -u kodi:YOUR_PASSWORD -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"JSONRPC.Ping"}' http://127.0.0.1:8080/jsonrpc
# {"id":1,"jsonrpc":"2.0","result":"pong"}
```

## 2. Build and install the remote

```sh
git clone https://github.com/VinukaThejana/kodi_rs.git
cd kodi_rs
cargo build --release
install -Dm755 target/release/kodi-remote ~/.local/bin/kodi-remote
```

Store Kodi's password in a file only you can read:

```sh
install -d -m700 ~/.config/kodi-remote
( umask 077; echo 'KODI_PASSWORD=YOUR_PASSWORD' > ~/.config/kodi-remote/env )
```

Add `KODI_USER=…`, `KODI_URL=…` or `BIND=…` to the same file if you changed them (see
[Configuration](#configuration)).

Run it as a systemd **user** service, so it starts with your user session and restarts
if it crashes:

```sh
install -Dm644 deploy/kodi-remote.service ~/.config/systemd/user/kodi-remote.service
systemctl --user daemon-reload
systemctl --user enable --now kodi-remote
```

To have it start **at boot**, even when nobody is logged in, turn on lingering for your
user (a one-time setting):

```sh
sudo loginctl enable-linger "$USER"
```

Check it's up:

```sh
systemctl --user status kodi-remote
journalctl --user -u kodi-remote -f    # logs
```

## 3. Open it on your phone or laptop

Browse to `http://<kodi-machine-ip>:8090`, for example `http://192.168.1.13:8090`.
Find the machine's address with `ip -4 addr`.

- **iPhone**: in Safari, tap Share → **Add to Home Screen**. It then opens full-screen
  with its own icon, like an app.
- **Laptop**: the remote shows in a sidebar with your library beside it.

If the page doesn't load from another device but works on the Kodi machine itself, a
firewall is probably blocking port 8090.

## 4. Optional: serve it under a path with nginx

The remote uses only relative URLs, so it works under a sub-path such as
`http://<ip>/kodi/` behind a reverse proxy. For nginx, add this inside your `server { … }`
block:

```nginx
location = /kodi {
    return 301 /kodi/;
}

location /kodi/ {
    proxy_pass http://127.0.0.1:8090/;   # the trailing slash strips /kodi
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_read_timeout 60s;              # "Turn On" waits up to 20s for Kodi
}
```

Then `sudo nginx -t && sudo systemctl reload nginx`. The trailing slash matters:
`/kodi/` works, and the first block redirects plain `/kodi` there.

## 5. Optional: Listen on this device

This sends Kodi's sound to the browser instead of the TV, with roughly a quarter of a
second of delay. That's useful for listening on a laptop while watching the TV, for
example late at night. It works like this:

```
Kodi ──▶ "Kodi Remote stream" (virtual PipeWire output)
              │ monitor
              ▼
   ffmpeg (Opus) ──▶ go2rtc ──WebRTC──▶ browser
```

Kodi plays into a virtual sound output. go2rtc records it and streams it to the browser
over WebRTC. go2rtc only runs ffmpeg while someone is listening.

### a. Create the virtual output

```sh
install -Dm644 deploy/pipewire-kodi-remote-sink.conf \
  ~/.config/pipewire/pipewire.conf.d/60-kodi-remote-sink.conf
```

That makes it permanent from the next login or reboot. To create it right now without
restarting PipeWire, which would interrupt anything playing:

```sh
pactl load-module module-null-sink sink_name=kodi_remote \
  'sink_properties=device.description="Kodi Remote stream"' rate=48000 channels=2
```

The output must be named `kodi_remote`; the remote looks for that name.

### b. Install go2rtc

Download `go2rtc_linux_amd64` (or the build for your CPU) from the
[go2rtc releases](https://github.com/AlexxIT/go2rtc/releases). GitHub shows a SHA-256
digest for each file; compare it with `sha256sum` before installing. Built and tested
with **v1.9.14**.

```sh
install -Dm755 go2rtc_linux_amd64 ~/.local/bin/go2rtc
install -Dm644 deploy/go2rtc.yaml ~/.config/go2rtc/go2rtc.yaml
install -Dm644 deploy/go2rtc.service ~/.config/systemd/user/go2rtc.service
systemctl --user daemon-reload
systemctl --user enable --now go2rtc
```

go2rtc's API (port 1984) and RTSP (port 8554) only listen on `127.0.0.1`. Browsers need
to reach **port 8555 (UDP and TCP)** on the Kodi machine for the audio itself, so open
it in your firewall if you run one.

### c. Use it

In the remote, open **Audio → Sound Output → This device**. The TV goes quiet and the
sound plays in that browser, at that device's volume. A **Sync** row appears with
**Earlier** / **Later** buttons that move the sound 25 ms at a time to line it up
with lips on screen. The setting is saved in `~/.local/state/kodi-remote/sync-ms`
and re-applied to each new video.

Pick another output (for example the TV) to switch back. If you just close the tab,
the remote notices nobody is listening and moves the sound back after about 30 seconds,
so the TV is never left silent. The page reconnects by itself after Wi-Fi drops or the
laptop waking from sleep, and if you reload it, your first tap resumes the sound.

## Turn On / Turn Off

**Turn Off** closes Kodi through its API and works with any setup.

**Turn On** starts Kodi as a transient systemd user unit:

```sh
systemd-run --user --unit=kodi --collect kodi --standalone --windowing=gbm
```

That fits a **dedicated TV box without a desktop**: Kodi draws directly to the screen
(GBM). Your user needs to be in the `video` and `input` groups. If Kodi runs inside a
desktop session (X11 or Wayland) instead, start Kodi the way you normally do and just
don't use Turn On. Everything else works the same. The command is in `launch()` in
`src/routes.rs` if you want to adapt it.

Turn On refuses to start a second Kodi if one is already running but its API isn't
answering (see "Not Responding" under [Troubleshooting](#troubleshooting)).

## Apple TV in the browser

Apple's licence server refuses the Widevine module as Kodi loads it (status `-1002`), so the
Apple TV add-on can't play Apple TV+ on a Linux box. The same module inside Chrome plays. So
the **Apple TV** tab offers **Open Apple TV**, which closes Kodi and starts Chrome in kiosk
mode on tv.apple.com, as the transient user unit `tv-browser`:

```sh
systemd-run --user --unit=tv-browser --description="tv-browser: apple-tv" --collect \
  -E LIBSEAT_BACKEND=noop \
  cage -- google-chrome-stable --kiosk --ozone-platform=wayland https://tv.apple.com/
```

The **F1 TV** tab does the same with f1tv.formula1.com, since F1 TV has no working Kodi
add-on. The unit's description names the open site, and the remote follows it: the status
card, the Library tab and the TV key all go to that site. While a site is open, the Search
tab types into that site's own search on the TV (F1 TV's isn't a page the remote can open, so
there it says to use the site's menu with the pad). The remote's [Search](#search) finds titles
on both sites and opens them here. An F1 TV subscription is needed to watch, and F1 TV decides
by country what it streams.

The F1 TV tab also carries the race weekend and a live board (`src/f1.rs`):

- **The weekend**: round, circuit, and every session in local time, with the one that's
  live or next, from [Jolpica](https://api.jolpi.ca), the free continuation of the Ergast
  API (read at most every six hours).
- **Quick actions**: Open F1 TV, or once it's open, F1 TV home, Play / Pause and Back to Kodi.
- **The live board**: the session's order with gaps (or best laps and gaps in qualifying and
  practice), intervals, tyres and their age, pit stops, the flag on track, the clock or lap
  count, weather, the fastest lap and race control's messages. It comes from F1's own live
  timing feed (SignalR Core at livetiming.formula1.com), whose timing topics need no login,
  so the remote never uses your F1 TV sign-in. The remote connects only while the board is
  on screen, and disconnects 90 seconds after. Between sessions the feed keeps the last one,
  so the board shows its final order.
- **On Home**: an **On F1 TV** row lists what's live, or starts within half an hour (the
  race, qualifying, the pre-race show, F2…), with F1 TV's artwork and a Live badge or a
  countdown, from F1 TV's public home page API (read at most every minute). A card opens
  that stream's player on the TV: Kodi (or Apple TV) closes and F1 TV opens on it, or an open
  F1 TV goes there. Chrome is started with autoplay allowed, so the stream starts by itself.
  The row shows with Kodi off too, and hides when nothing is on.
- **On the remote view**: while F1 TV plays during a live session, a strip under the
  now-playing card shows the flag, the lap or clock, and the top three; tapping it opens
  the full board. A live stream's card says **Live** instead of times (Chrome gives a stream
  without an end an endless length), with no scrub bar or skip buttons.

While it's open:

- the pad is a **trackpad**: drag to move the pointer, tap to click, two fingers to scroll,
  a two-finger tap to right-click;
- the arrow keys, Select (Enter) and Play/Pause (Space) go to the page; **Back** is the
  browser's Back, and the **TV** key loads the open site's home page;
- the keyboard sheet types into the page and presses Enter;
- volume and mute change the system volume (PipeWire), since Kodi isn't running.

**Back to Kodi** on the remote closes the browser and Kodi starts again, as it does when
Chrome closes any other way (Ctrl+Shift+Q on a keyboard). **Turn Off** closes the browser
without starting Kodi. Chrome keeps its own profile in `~/.config/chrome-tv`, so you sign in
to Apple and F1 TV once.

It needs [cage](https://github.com/cage-kiosk/cage) and Google Chrome, and for the remote's
keys and trackpad, write access to `/dev/uinput`:

```sh
sudo install -m644 deploy/99-uinput.rules /etc/udev/rules.d/
sudo udevadm control --reload && sudo udevadm trigger --name-match=uinput
```

The rule gives `/dev/uinput` to the `input` group, which your user is in for Turn On.

## AI agents (MCP)

`/mcp` is an [MCP](https://modelcontextprotocol.io) server (Streamable HTTP) with the
remote's controls as tools, so an agent can run the TV. Add it to Claude Code with:

```sh
claude mcp add --transport http kodi http://127.0.0.1:8090/mcp
```

The tools: `now_playing`; `search`, `home_row` and `list` to find titles; `play`,
`pause_resume`, `stop`, `skip`, `seek`, `volume` and `press` (Kodi's arrow and OK keys);
`audio_options`, `set_audio_track`, `set_subtitles`, `set_audio_output` and
`connect_headphones`; `f1_schedule` and `watch_f1`; `open_apple_tv`, `back_to_kodi` and
`tv` (on/off). `search` covers the library, Netflix, Apple TV and F1 TV (see
[Search](#search)). Titles are addressed by ids the tools hand out, which only lead into the
library, the Netflix add-on, or pages of Apple TV and F1 TV.

Deliberately missing: the browser's pointer, clicks and typing; signing in, profiles,
purchases; Kodi's settings and files. So an agent can open an Apple TV title's page, but
starting it there is left to you; an F1 TV session starts on its own.

`/mcp` only answers this machine (see [Security](#security)). Every call is logged:
`journalctl --user -u kodi-remote | grep mcp`. When Netflix has no match for a search,
the Netflix add-on shows a brief "No results" notification on the TV.

## Using it

**Touch surface**: tap the centre to select, tap an edge to move, or swipe. A long
swipe keeps stepping, which is handy for scrolling lists.

**Keyboard** (laptop, while the page is focused):

| Key | Action |
|---|---|
| Arrow keys | Move |
| Return | Select |
| Delete, Esc | Back |
| H | Home |
| Space | Play / pause |
| `+` / `−` (or fn + F12 / F11) | Volume up / down |
| M (or fn + F10) | Mute |

macOS keeps the plain volume keys for itself; with fn held they arrive as F10–F12.

**Lock screen and media keys**: tap anything on the page once (browsers only allow
media controls after a tap), then play something. It shows up in iOS Control Center,
on the lock screen and in macOS Now Playing.

**Library links**: `…/#library` opens straight to the library and `…/#remote` to the
remote. Handy for bookmarks.

<a id="search"></a>**Search** looks in three places at once:

- **Netflix**, through the Netflix add-on's own search, so every result is on Netflix and
  plays in Kodi. It needs Kodi on. Netflix answers loosely, so a title it doesn't have
  brings back related ones, and when it finds nothing the add-on shows a brief "No
  results" on the TV.
- **Apple TV**, through the catalogue API tv.apple.com's pages use (signed out, US
  storefront). A title opens on its page in the browser, in Kodi's place; start it there
  with the pad.
- **F1 TV**, by race weekend: a weekend's name, country or circuit ("Qatar", "Abu Dhabi",
  "Monza") finds it in F1 TV's public catalogue, and lists the weekend's page, then its
  sessions (live, then replays), shows and highlights. Other words narrow the list
  ("Qatar qualifying", "China sprint", "Abu Dhabi F2"). Only the current season. A session
  opens in the browser and starts playing.

**Play a link**: paste a YouTube link (video, Short, live stream or playlist) into the
search bar and press Go; it plays on the TV through Kodi's YouTube add-on. A `t=` start
time is kept. Direct links to media files (`.mp4`, `.m3u8`, …) play too.

**Share from the iPhone**: make a Shortcut so "Play on Kodi" shows in the Share menu
of the YouTube app and Safari:

1. In Shortcuts, tap **+**, then open the shortcut's settings (ⓘ) and turn on
   **Show in Share Sheet**. Set it to receive **URLs** and **Text**.
2. Add **Get Contents of URL**. Set the URL to the remote plus `/link`, e.g.
   `http://192.168.1.13:8090/link`. Set **Method** to `POST`, **Request Body** to
   `Form`, and add a text field named `url` whose value is **Shortcut Input**.
3. Name it "Play on Kodi".

Sharing the same link again starts it over. Links the remote can't play get a `400`
with the reason.

## Configuration

Environment variables, set in `~/.config/kodi-remote/env` when running as a service:

| Variable | Default | Meaning |
|---|---|---|
| `KODI_PASSWORD` | *(required)* | Kodi's web server password |
| `KODI_USER` | `kodi` | Kodi's web server username |
| `KODI_URL` | `http://127.0.0.1:8080` | Where Kodi's web server listens |
| `BIND` | `0.0.0.0:8090` | Address and port the remote listens on |
| `GO2RTC_URL` | `http://127.0.0.1:1984` | go2rtc's API, for Listen on this device |

After changing it: `systemctl --user restart kodi-remote`.

## Troubleshooting

**The remote says "Off" but Kodi is running.** The remote can't reach Kodi's API.
Check step 1, and that `KODI_URL`, `KODI_USER` and `KODI_PASSWORD` match. Test with
the `curl` command in step 1.

**The remote says "Not Responding".** Kodi is running, but its API isn't reachable. The
usual cause is a second Kodi that took port 8080, so the one on screen couldn't start
its web server. Kodi only claims the port at startup. Fix it in Kodi under Settings →
Services → Control by switching "Allow remote control via HTTP" off and on, or quit
Kodi and start it once.

**Buttons do nothing / the TV doesn't react.** Make sure only one Kodi is running
(`pgrep -a kodi.bin`). If there are two, the remote may be controlling one you can't see.

**"Audio streaming isn't running on the PC".** go2rtc isn't running or reachable. Check
`systemctl --user status go2rtc`. The remote refuses to switch to This device in that
case, so the TV keeps its sound.

**"This device" isn't in the Audio menu.** The `kodi_remote` virtual output doesn't
exist (step 5a), or Kodi hasn't noticed it yet. It appears within a few seconds of
being created.

**Listening is silent or choppy.** Check `journalctl --user -u go2rtc`, and that port
8555 is reachable from the listening device. The stream is Opus at 48 kHz in 10 ms
frames, and ffmpeg re-stamps the audio by sample count (`asetpts`). Without that,
Safari conceals audio at every timestamp wobble and the sound gets choppy.

**The Audio menu hangs or says Kodi is off while Kodi is clearly running.** Kodi's
audio engine is stuck. This happened here after a failed attempt to use an AirPlay
output. Restart Kodi.

**Logs**:

```sh
journalctl --user -u kodi-remote -f   # every action and every failed request
journalctl --user -u go2rtc -f
less ~/.kodi/temp/kodi.log
```

## Security

The remote has **no login**. Anyone who can reach port 8090, or port 8555 for the audio
stream, can control Kodi and listen to it. That's the same exposure as Kodi's own web
remote, and fine on a home network, but **don't expose these ports to the internet**.
If you need remote access, put it behind a VPN (WireGuard, Tailscale) or an
authenticating reverse proxy.

`/mcp` is stricter: it refuses callers other than this machine, requests whose `Host`
isn't loopback, and any request with an `Origin` header, so neither the network nor a
web page in a browser can drive the TV through it.

Kodi's password stays on the server in `~/.config/kodi-remote/env`; browsers never see
it, because artwork is proxied through the remote.

## Development

```
src/
  main.rs     configuration and startup
  kodi.rs     typed client for Kodi's JSON-RPC API and image endpoint
  views.rs    Askama templates' view models (Kodi data → what the page shows)
  routes.rs   HTTP routes: pages, htmx fragments, actions
  control.rs  actions on the TV (Kodi or the browser), shared by routes and mcp
  mcp.rs      the MCP endpoint's tools
  target.rs   typed ids for what an item plays or lists
  appletv.rs  Apple TV's catalogue search
  f1.rs       F1 TV: the weekend, what's on, search, live timing
  listen.rs   "Listen on this device": go2rtc signalling, watchdog, Sync
templates/    Askama HTML templates (htmx attributes live here)
assets/       CSS, JS, vendored htmx 2.0.4 + idiomorph 0.7.3, icon
deploy/       systemd user units, go2rtc config, PipeWire sink
```

Run it locally against a Kodi instance:

```sh
KODI_PASSWORD=… cargo run
```

Templates and assets are compiled into the binary, so rebuild after editing them. To
deploy a change to the installed service:

```sh
cargo build --release && install -m755 target/release/kodi-remote ~/.local/bin/ \
  && systemctl --user restart kodi-remote
```
