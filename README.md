# JAMP — Just Another Music Player

JAMP is a lightweight desktop music player written in Rust. It pairs a foobar2000-style
playlist with a set of skins that turn the player into a piece of animated hardware: a CD
that spins, a turntable whose tonearm moves across the record as the song plays, a cassette
whose tape winds from one reel to the other, and more.

It plays nearly every audio format, shows time-synced lyrics, and fetches missing lyrics and
cover art from free online sources, but only when a file doesn't already have them.

![JAMP's Modern skin: cover art, synced lyrics and a playlist](docs/screenshots/modern.png)

## Highlights

- **Six skins**: Modern, Amp, CD, MP3, Vinyl and Tape. Each is drawn live with moving parts.
- **Plays almost anything**: MP3, FLAC, WAV, OGG, AAC/M4A, ALAC, AIFF and more built in, plus
  Opus, WMA, APE, WavPack, DSD and others when [ffmpeg](https://ffmpeg.org/) is installed.
- **Synced lyrics and cover art**: read from the file first, fetched online only when missing.
  Lyrics can also float over your desktop, karaoke style.
- **Any language**: Japanese, Chinese, Korean, Cyrillic, Greek, Thai, Arabic, Hebrew and more,
  with right-to-left text laid out correctly.
- **Media keys**: keyboard and headset play/pause/next work in the background, and the Windows
  media card shows the current track with its cover.
- **Discord Rich Presence**: optional "Listening to …" status with a progress bar.
- **Portable**: a single executable that can keep all of its data in a folder next to itself.
- **Small**: one ~11 MB executable; no installer, no runtime to install.

## Skins

Switch skins with the icons along the top of the window. JAMP remembers the last one used.

| | |
|---|---|
| **Modern**: a foobar-style playlist with cover art, track details, synced lyrics and a spectrum analyser. | **Amp**: a late-90s desktop amp with a seven-segment time display, a spectrum/oscilloscope (click to switch), a scrolling title and a playlist editor you can show or hide with **PLAYLIST**. |
| ![Modern skin](docs/screenshots/modern.png) | ![Amp skin](docs/screenshots/amp.png) |
| **CD**: a portable CD player. The album cover is printed on the disc, which spins while playing; the lid opens when nothing is loaded. | **MP3**: a pocket player with a screen and a click wheel. Drag around the wheel to change the volume. |
| ![CD skin](docs/screenshots/cd.png) | ![MP3 skin](docs/screenshots/mp3.png) |
| **Vinyl**: a turntable. The platter speeds up and slows down gradually, the cover is the record label, and the tonearm follows the song. Click anywhere on the record to jump there. | **Tape**: a cassette deck. Tape winds from the left reel to the right as the song plays, the emptier reel spins faster (as on a real cassette), with VU meters, a tape counter and piano-key controls. |
| ![Vinyl skin](docs/screenshots/vinyl.png) | ![Tape skin](docs/screenshots/tape.png) |

## Features

### Playback

- Built-in pure-Rust decoders ([Symphonia](https://github.com/pdeljanov/Symphonia)) handle
  MP3, MP2, FLAC, WAV, OGG Vorbis, AAC/M4A, ALAC, AIFF, CAF, MKA/WebM and ADPCM.
- If [ffmpeg](https://ffmpeg.org/) is on your `PATH` or sitting next to the JAMP executable,
  JAMP uses it for everything else: Opus, WMA, APE, WavPack, TTA, AC3, DSD and more.
- **Gapless playback**: the next track is queued shortly before the current one ends and
  starts the instant it finishes, so live albums and DJ mixes play without breaks. (Applies
  between tracks with the same sample rate and channel count; others change over normally.)
- **Audio CDs** (Windows): play CDs straight from the drive, with track names from MusicBrainz.
- **Full-screen visualizer**: big spectrum bars, an oscilloscope, or the cover art with the
  spectrum radiating around it.
- **Mini player**: a small always-on-top strip with cover, title, seek bar and controls.
- **ReplayGain**: tracks play at a consistent loudness using the gain stored in their tags
  (track or album mode, with clipping protection). Files without tags are measured (EBU R128)
  in the background. See [ReplayGain](#replaygain).
- **10-band equalizer** with presets, a live response curve and clipping protection (see
  [Equalizer](#equalizer)).
- **Headphone correction**: search [AutoEq](https://github.com/jaakkopasanen/AutoEq)'s
  thousands of headphone and IEM profiles, or import your own, to flatten your headphones'
  sound. Also imports EQ presets from Equalizer APO, Peace, Wavelet and EasyEffects, and has
  **crossfeed** for a more speaker-like stereo image. See [Headphone correction](#headphone-correction).
- **Shuffle without repeats**: every track plays once before any repeats, a new round never
  starts with the song that just ended, and Previous / Next step back and forth through what
  you've heard.
- Playlist with search, sorting by any column, drag-to-reorder, a play-next queue, drag and drop
  of files and folders, saving and loading `.m3u8` playlists, repeat all / repeat one, and the
  playlist restored on the next launch.
- Spectrum analyser and oscilloscope driven by the audio actually playing.
- **Waveform seek bar**: the bottom bar (and the mini player) shows the song's waveform, lit up to
  the current position; click or drag it to seek. It's worked out in the background the first
  time a song plays and cached after that. (CD tracks keep the plain bar.)
- JAMP always starts at 5% volume, so it never blasts at launch.
- **Sleep timer**: the **Zz** button in the bottom bar stops playback after 15–120 minutes
  (fading out over the last 10 seconds) or at the end of the current track.
- Pick the output device (speakers, headphones, DAC) in Settings; switching keeps your place.
- On Windows, keyboard media keys (play/pause, next, previous) and headset buttons control JAMP
  even when it's in the background, and the media card in Windows' volume / quick settings
  flyout shows the current track, its cover art and a seek bar.
- Hovering over JAMP's taskbar icon shows **Previous / Play-Pause / Next** buttons under the
  window preview, like other music players.
- Tracks that can't be played (corrupt files, or formats that need ffmpeg when it isn't
  installed) are skipped automatically instead of stopping the playlist.
- Large folders are scanned in the background, so tracks appear and playback can start while
  the rest of a library is still being added.

### Lyrics and cover art

JAMP looks for lyrics and cover art in this order and stops at the first hit:

1. **Inside the file**: embedded lyrics and pictures in the tags.
2. **Next to the file**: `song.lrc` / `song.txt` for lyrics; `cover.jpg`, `folder.png`,
   `front.jpg` and similar for art.
3. **Local cache**: results from earlier online lookups.
4. **Online**, only if steps 1–3 found nothing:
   - lyrics from [LRCLIB](https://lrclib.net/). When they're time-synced, the current line is
     highlighted and the lyrics scroll along with the song.
   - cover art from the iTunes Search API, then [MusicBrainz](https://musicbrainz.org/) and the
     [Cover Art Archive](https://coverartarchive.org/).

Online lookups send only the artist, title, album and track length; audio files never leave
your computer. Each song is looked up once and the result, including "not found", is cached.
If a service can't be reached (offline, timed out, busy), nothing is cached and the lookup is
retried the next time the song plays. Online lookups can be turned off entirely, and
**Re-fetch current track** in Settings retries just the playing song.

**Lyrics timing.** If synced lyrics run ahead of or behind the singing, use **◀ Earlier** and
**Later ▶** at the top of the Lyrics panel (0.25 s steps). The shift is remembered for that track
and applies everywhere the current line is shown; **Reset** puts it back in sync.

**Desktop lyrics.** Click **Desktop** in the Lyrics panel (or press **Ctrl+L**, or use **Settings ›
Lyrics & covers**) to float the current line above your other windows, karaoke style: the part
already sung turns neon yellow, and the next line waits underneath. The text has a dark outline,
so it reads over any wallpaper or app.

![Desktop lyrics](docs/screenshots/desktop-lyrics.png)

- **Unlocked**, the lyrics sit on a dark panel: drag them anywhere, and use **A+** / **A-** for the
  text size and **✕** to close.
- **Lock** (or double-click) makes them click-through, so clicks go to the windows underneath. To
  move them again, click **Unlock** in the Lyrics panel or untick **Locked** in Settings.
- Without synced lyrics, the window shows the playing track's title instead.
- The position, size and lock are remembered.

### Languages

- Japanese (kana and about 6,000 kanji) is drawn in the same pixel font as the rest of the UI.
- Chinese, Korean, Thai, Cyrillic, Greek, Arabic, Hebrew, Devanagari and other scripts use
  fonts already installed on your system. They're memory-mapped, so they add almost nothing to
  memory use.
- Arabic, Persian and Hebrew are joined and laid out right-to-left.
- Known limitation: scripts that combine letters into complex clusters (such as some Indic
  conjuncts) are only approximated, because the UI toolkit has no full text shaper.

### Look

- Pixel-art styling based on the design of [The1Azreen's personal site](https://the1azreen.neocities.org/):
  the PixelMplus12 font, a slowly scrolling starry night-sky background, yellow-bordered
  windows that light up teal on hover, and a magenta taskbar.
- Optional **neon glow**: a soft bloom around borders, the logo, LCD digits, spectrum bars and
  the spinning media.

## Getting started

### Download (Windows)

Grab the latest `JAMP-vX.Y.Z-portable.exe` from the
[Releases page](https://github.com/The1Azreen/Just-Another-Music-Player/releases/latest) and run
it. There's no installer and nothing else to install. It keeps its settings in a `jamp-data`
folder next to itself (see [Portable mode](#portable-mode)). The zip has the same exe plus a short
README, and `SHA256SUMS.txt` lets you verify the download.

### Build from source

JAMP is built with a recent stable [Rust toolchain](https://rustup.rs/):

```sh
git clone https://github.com/The1Azreen/Just-Another-Music-Player.git
cd Just-Another-Music-Player
cargo build --release
```

The player is then at `target/release/jamp.exe` (`target/release/jamp` on Linux/macOS). Run
it, then drop music files or folders onto the window, or use **Open files** / **Add folder**.

JAMP is developed and tested on Windows 11. The code is cross-platform and should also build
on Linux and macOS, but those builds haven't been tested. On Linux you'll need the usual audio
and windowing development packages, e.g. `libasound2-dev`, `libxkbcommon-dev` and
`libgtk-3-dev` (for the file dialogs).

On Windows, the release build links the C runtime statically, so the `.exe` runs on any machine
without installing anything. The app icon is embedded when the Windows SDK's `rc.exe` is
available.

### Portable mode

By default JAMP stores its settings, playlist and lyrics/cover cache in your user profile.
To keep everything next to the executable instead (for example on a USB stick), either:

- rename the executable so its name contains `portable` (e.g. `portable.exe`), or
- create an empty folder named `jamp-data` next to the executable.

JAMP will then use that `jamp-data` folder for all of its data.

## Using JAMP

### Playlist

- Double-click a track to play it; right-click for **Play**, **Play next**, **Add to queue**,
  **Remove** and **Show in folder**.
- **Queue:** queued tracks play before the normal order (shuffle included), and the **#** column
  shows their place in line as **+1**, **+2**, …. Right-click to remove one or clear the queue.
- **Sort:** click a column header; click it again to reverse. Artist and Album keep albums in
  track order, and **#** returns to file and folder order.
- **Reorder:** drag a track up or down; a line shows where it will land. (Clear the search box
  first, since dragging works on the whole list.)
- Type in the search box to filter by title, artist or album.
- Adding a folder again skips tracks that are already in the playlist.
- **CUE sheets:** an album ripped as one big file with a `.cue` sheet (`Album.flac` +
  `Album.cue`) shows up as its separate tracks, with the titles and artists from the sheet. Add
  the folder, the `.cue`, or the audio file itself. Tracks are cut at the exact sample, so they
  play back to back without a gap or a click. Seeking, the waveform, ReplayGain (including
  `REM REPLAYGAIN_*` lines in the sheet) and loudness scans all work per track. Sheets in
  Shift-JIS or other legacy encodings are read correctly, and a sheet that still names
  `Album.wav` after the rip was converted to FLAC finds `Album.flac`.
- **Save and load playlists:** the **File** menu in the playlist header has **Save playlist as…**
  (an `.m3u8` other players can open too) and **Load playlist…** (replaces the playlist; **+ Add**
  appends one instead). Tracks inside the playlist's own folder are saved with relative paths, so a
  music folder can move to another drive or PC together with its playlist. Older `.m3u` files,
  `file:///` links and missing tracks are handled, and missing ones are reported.
- **Clear** empties the playlist. Click it once to arm it, then again within 3 seconds to confirm.

### Keyboard shortcuts

| Key | Action |
|---|---|
| Space | Play / pause |
| ← / → | Seek back / forward 5 seconds |
| ↑ / ↓ | Volume up / down |
| N / B | Next / previous track |
| Enter | Play the selected track |
| Delete | Remove the selected track |
| Ctrl+O | Open files |
| Ctrl+M | Mini player on / off |
| Ctrl+L | Desktop lyrics on / off |
| F11 | Full-screen visualizer on / off (Esc also leaves it) |

### Settings

![The Settings window](docs/screenshots/settings.png)

Open **Settings** from the top-right of the window.

- **Look**: turn the neon glow and the waveform seek bar on or off.
- **Output**: choose where sound plays: speakers, headphones, a USB DAC, HDMI and so on.
  Switching happens mid-song without losing your place. **System default** follows Windows'
  default device when it changes (for example when you plug in headphones). If your chosen
  device is unplugged, JAMP falls back to the default and switches back when it returns.
- **Lyrics & covers**: turn online lookups on or off, clear the cache, or re-fetch the current
  track's lyrics and cover.
- **Discord**: show what you're listening to on your Discord profile (see below).
- **Playlist**: clear the playlist, and check whether ffmpeg was found.

### Audio CDs

On Windows, JAMP plays audio CDs directly from the drive. Windows shows a CD's tracks as
`Track01.cda`, `Track02.cda`, …: add them with **Add folder** (pick the CD drive),
**Open files**, or by dragging them from Explorer.

- Audio is read straight off the disc (it's uncompressed, so nothing is lost), with a few seconds
  of read-ahead so a slow drive doesn't cause skips. A badly scratched spot becomes a moment of
  silence instead of stopping the track.
- Seeking is exact, and CD tracks play gaplessly into each other.
- CDs carry no track names, so JAMP identifies the disc by its MusicBrainz disc ID (a fingerprint
  of its track layout) and fetches the album, artist and track titles when online lookups are on.
  The names are cached per disc; lyrics and cover art then follow as for any other track.
- While the drive spins up, playback waits on silence without freezing the window, and the clock
  and synced lyrics stay exact.

### Full-screen visualizer

![The full-screen visualizer in Radial view](docs/screenshots/visualizer.png)

Click **Visualizer** at the top of the window (or press **F11**) for a full-screen light show
driven by the music:

- **Bars**: 96 frequency bars with falling peaks and a reflection.
- **Scope**: a glowing oscilloscope line, steadied so it doesn't jitter.
- **Radial**: the album cover spinning in the middle with the spectrum radiating around it.

Switch views with **Tab**, the **1** / **2** / **3** keys or the buttons in the corner. The
title, time and buttons fade away after a few seconds without mouse movement (the current synced
lyric stays). Space, the arrow keys, N and B still control playback. **Esc**, **F11** or a
double-click returns to the normal window.

### Mini player

![The mini player](docs/screenshots/mini.png)

Click **Mini** at the top of the window (or press **Ctrl+M**) to shrink JAMP into a small
always-on-top player with the cover, title and artist, a seek bar, previous / play / next,
shuffle, repeat, volume and a live spectrum.

- Drag the strip at the top to move it.
- The pin button turns always-on-top on or off; the square button (or double-clicking the strip,
  or Ctrl+M) returns to the full player at its previous size.
- If you close JAMP in mini mode, it opens that way next time.

### ReplayGain

Many taggers and rippers store a loudness correction in each file so every song plays at about
the same volume. JAMP reads these tags (`REPLAYGAIN_*` in FLAC, Ogg, MP3, M4A and APE files,
and `R128_*` in Opus files) and applies them. Configure it under **Settings › ReplayGain**:

- **Track** (default): every song at the same loudness. **Album**: whole albums are adjusted
  together, so quiet tracks stay quieter than loud ones. **Off**: play files as they are.
- **Preamp**: raises or lowers all tagged files.
- **Files without tags**: the gain for files that have no ReplayGain data (and haven't been
  scanned yet).
- **Prevent clipping**: uses the stored peak so a boost never pushes the audio past full scale.
- **Scan files without tags** (on by default): JAMP measures their loudness itself, the way a
  ReplayGain tagger would (EBU R128 integrated loudness, against ReplayGain 2.0's -18 LUFS
  reference). The playing track and the next one are scanned in the background as they come
  up; **Scan the playlist** does them all at once. A track takes well under a second. In
  Album mode, an album's gain is worked out once all of its tracks (same folder and album tag)
  are scanned. Results are cached; your files are never modified.

The Settings window shows the gain used for the playing track (and its measured loudness, if
it was scanned), and the Modern skin lists it next to the format details. To store the values
in the files themselves, use a tagger such as foobar2000, MusicBrainz Picard or `loudgain`.

### Equalizer

![The equalizer with HD 560S headphone correction and the Rock preset](docs/screenshots/equalizer.png)

Open it with **EQ** at the top of the window (or the **EQ** button on the Amp skin).

- Ten bands from 31 Hz to 16 kHz, each ±12 dB, plus a preamp.
- Presets: Flat, Bass Boost, Treble Boost, Rock, Pop, Jazz, Classical, Electronic, Vocal and
  Acoustic. Moving any slider switches to "Custom".
- The curve shows the EQ's combined effect across the audible range.
- **Prevent clipping** (on by default) lowers the overall level by the largest boost, so boosted
  bands don't distort.
- Double-click a slider to reset it to 0 dB. Changes apply while the music plays, and the EQ is
  remembered between sessions.
- When the EQ is off or flat, the audio passes through untouched.

### Headphone correction

Every headphone and IEM colours the sound a little. A correction profile undoes that, aiming
for a neutral target (Harman for most AutoEq results). It sits at the top of the
**EQ** window, and it's applied *before* the 10-band EQ, so the graphic EQ stays free for taste.

- **Search AutoEq**: type your model (e.g. `HD 560S`, `hd560s` or `moondrop aria`) and click
  **Use** next to a result. The list comes from the
  [AutoEq](https://github.com/jaakkopasanen/AutoEq) project and is cached for a week.
  Where a model has several measurements, oratory1990's is listed first.
- **Import file…**: load an EQ made for your headphones somewhere else:

  | Format | Files |
  |---|---|
  | AutoEq / Equalizer APO parametric | `ParametricEQ.txt`, `FixedBandEQ.txt`, APO and Peace `config.txt`, REW filter exports |
  | GraphicEQ | AutoEq `GraphicEQ.txt`, Wavelet, `GraphicEQ:` lines in APO configs |
  | EasyEffects | output presets (`.json`) |
  | Frequency response table | `frequency,gain` CSV / TSV, AutoEq's `.csv` (uses its `equalization` column) |

  Peak, low-shelf and high-shelf filters are used as they are. Curves (GraphicEQ and tables)
  are fitted with a bank of filters on a 1/6-octave grid; JAMP reports how closely the fit
  follows the curve (typically within 1 dB). Filters JAMP can't apply (low/high-pass, notch,
  right-channel-only lines) are skipped and counted.
- Keep as many profiles as you like and switch between them in the dropdown; **Correct my
  headphones** turns correction on or off.
- **Only on** *(device name)* ties a profile to the current output device, so it switches on
  automatically when you pick those headphones under Settings and off for your speakers.
- The curve shows the correction in magenta and the total (correction + EQ) in teal. The
  profile's own preamp keeps the corrected sound from clipping.
- **Crossfeed** (Off / Light / Medium / Strong): on headphones each ear hears only one channel,
  so hard-panned instruments can sound stuck inside your head. Crossfeed lets each ear hear a
  little of the other channel's bass, as it would from speakers. It uses the
  [bs2b](https://bs2b.sourceforge.net/) filters: Light is bs2b's default (700 Hz, 4.5 dB), Medium is
  the Chu Moy setting (700 Hz, 6 dB), and Strong is the Jan Meier setting (650 Hz, 9.5 dB). It only
  affects stereo tracks, and it works with or without a correction profile.

### Discord Rich Presence

JAMP can show "Listening to" on your Discord profile with the track title, artist, album and a
progress bar. When the cover art came from the internet it's shown too; otherwise the JAMP icon
is used. It's off by default and needs a one-time setup:

1. Open the [Discord Developer Portal](https://discord.com/developers/applications) and click
   **New Application**. The name you choose (e.g. "JAMP") is what Discord displays.
2. Copy the **Application ID** from the application's *General Information* page.
3. In JAMP, open **Settings**, paste the ID into **Application ID**, and tick
   **Show what I'm playing on Discord**.

The Discord desktop app has to be running. JAMP connects in the background, reconnects if
Discord restarts, and shows the connection status under the ID field.

### Tip: Windows Auto HDR

JAMP renders in standard dynamic range. On an HDR display, Windows **Auto HDR** can upgrade it
so the neon colours appear brighter. Windows only applies Auto HDR to apps it treats as games,
and decides that per executable, so it may need enabling once: while JAMP is running, press
**Win+G** and tick **Remember this is a game** in the Game Bar settings, or turn on Auto HDR
for the JAMP executable under *Settings › System › Display › Graphics*. Because the setting
is tied to the file's location, it has to be done again if the executable is moved.

### Command line

```
jamp [FILES/FOLDERS/PLAYLISTS...] [options]

  --skin <modern|amp|cd|mp3|vinyl|tape>   start with this skin
  --seek <seconds>                         start the first track at this position
  --fresh                                  ignore and don't save the previous session
  --settings                               open the settings window at start
  --eq                                     open the equalizer at start
  --mini                                   start as the mini player
  --visualizer                             start in the full-screen visualizer
  --desktop-lyrics                         show desktop lyrics (with --screenshot-dir: capture them too)
  --sleep <minutes|end>                    start a sleep timer (or stop after this track)
  --size <width>x<height>                  window size, e.g. 1280x800
  --screenshot-dir <dir>                   screenshot every skin into <dir> and quit
```

## Development

### Releasing

Releases are built automatically by GitHub Actions ([`.github/workflows/release.yml`](.github/workflows/release.yml)).
Bump `version` in `Cargo.toml`, commit, then push a matching tag:

```sh
git tag v0.2.0
git push origin v0.2.0
```

The workflow runs the tests, builds the Windows exe and publishes a GitHub Release with the
portable exe, a zip and SHA-256 checksums, plus notes generated from the commits. It refuses to
publish if the tag doesn't match `Cargo.toml`. To check the pipeline without publishing, use
**Actions › Release › Run workflow**; the files are attached to that run.

### Tests

Run the tests with `cargo test`. The tests that use the network or need sample audio are
opt-in:

```sh
JAMP_TEST_MUSIC=/path/to/music cargo test -- --ignored
```

The screenshots in this README were generated with `--screenshot-dir`, using demo tracks
synthesized for the purpose; their artists, songs, lyrics and cover art are made up.

```
src/
  main.rs       command line, window setup, portable mode
  app.rs        app state, playlist, panels, settings, animation physics
  audio.rs      Symphonia / ffmpeg decoding, audio output, visualiser feed, FFT
  meta.rs       tag reading (lofty), embedded and local covers/lyrics
  online.rs     LRCLIB / iTunes / MusicBrainz lookups and the disk cache
  eq.rs         10-band EQ, headphone correction, crossfeed, curve fitting
  eqimport.rs   reading EQ presets (APO, GraphicEQ, EasyEffects, CSV)
  autoeq.rs     AutoEq index search and profile download
  loudness.rs   EBU R128 loudness scanning for untagged files
  discord.rs    Discord Rich Presence over Discord's local IPC pipe
  lyrics.rs     plain and LRC (time-synced) lyrics parsing
  desklyrics.rs the floating desktop lyrics window
  cue.rs        CUE sheet parsing and virtual tracks
  theme.rs      palette, fonts and system font fallbacks, RTL text, background, glow
  skins/        modern, amp, cd, mp3, vinyl, cassette
```

## Credits

- Visual design based on [The1Azreen's personal site](https://the1azreen.neocities.org/).
- Font: PixelMplus12 by itouhiro, under the [M+ FONT LICENSE](assets/fonts/LICENSE-MPLUS.txt).
- Headphone correction profiles from [AutoEq](https://github.com/jaakkopasanen/AutoEq) by
  Jaakko Pasanen and the measurers it credits (oratory1990, crinacle and others).
- Crossfeed after [bs2b](https://bs2b.sourceforge.net/) by Boris Mikhaylov.
- Lyrics from [LRCLIB](https://lrclib.net/); cover art from the iTunes Search API,
  [MusicBrainz](https://musicbrainz.org/) and the [Cover Art Archive](https://coverartarchive.org/).
- Built with [egui/eframe](https://github.com/emilk/egui),
  [Symphonia](https://github.com/pdeljanov/Symphonia), [rodio](https://github.com/RustAudio/rodio)
  and [lofty](https://github.com/Serial-ATA/lofty-rs).
