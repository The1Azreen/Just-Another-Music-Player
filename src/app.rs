use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use egui::{Align2, Color32, Key, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, TextureHandle, Ui, Vec2};

use crate::audio::{self, Player};
use crate::discord;
use crate::eq::{self, Correction, EqSettings};
use crate::replaygain::{self, Mode as RgMode};
use crate::lyrics::Lyrics;
use crate::meta::{self, TrackMeta};
use crate::online::{self, Extras, Origin};
use crate::skins::{self, Action, Anim, Icon, NowPlaying, Repeat, Skin};
use crate::theme::*;

const BANDS: usize = 32;
const ROW_H: f32 = 20.0;
const STARTUP_VOLUME: f32 = 0.05;
/// The sleep timer fades out over this many seconds before pausing.
const SLEEP_FADE: f64 = 10.0;
/// Step for the lyrics timing buttons, in seconds.
const LYRICS_STEP: f64 = 0.25;
const MINI_SIZE: Vec2 = Vec2::new(440.0, 160.0);
/// Queue the next track this long before the current one ends, for gapless playback.
const PRELOAD_SECS: f64 = 12.0;

#[derive(Default)]
pub struct Options {
    pub files: Vec<PathBuf>,
    pub skin: Option<Skin>,
    /// Screenshot each skin into this directory, then quit.
    pub screenshot_dir: Option<PathBuf>,
    /// Start position in seconds (handy for screenshots: tonearm mid-record, tape half-wound).
    pub seek: Option<f64>,
    pub fresh: bool,
    pub open_settings: bool,
    pub open_eq: bool,
    pub mini: bool,
    pub visualizer: bool,
    /// Show desktop lyrics (--desktop-lyrics); with --screenshot-dir they're captured too.
    pub desktop_lyrics: bool,
    /// Start a sleep timer (--sleep).
    pub sleep: Option<SleepStart>,
    /// Window size from --size; wins over the saved / first-run size.
    pub size: Option<[f32; 2]>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Saved {
    playlist: Vec<PathBuf>,
    current: Option<usize>,
    /// The track that was playing, by path (the index alone breaks if earlier files vanish).
    current_path: Option<PathBuf>,
    skin: Skin,
    volume: f32,
    shuffle: bool,
    repeat: Repeat,
    online: bool,
    glow: bool,
    /// Draw the seek bar as the track's waveform.
    waveform: bool,
    discord: bool,
    discord_client_id: String,
    /// Last un-maximized window size, in points.
    window_size: Option<[f32; 2]>,
    eq: EqSettings,
    /// Headphone correction profiles, the chosen one (by name + source), and on/off.
    hp_profiles: Vec<Correction>,
    hp_selected: Option<(String, String)>,
    hp_enabled: bool,
    crossfeed: eq::Crossfeed,
    desktop_lyrics: crate::desklyrics::Settings,
    replaygain: replaygain::Settings,
    mini: bool,
    mini_on_top: bool,
    viz_mode: crate::visualizer::Mode,
    /// Per-track lyrics timing shifts in seconds, keyed by file path (only non-zero ones).
    lyrics_shifts: HashMap<String, f64>,
    /// Preferred playback device by name; None follows the system default.
    output_device: Option<String>,
    maximized: bool,
}

impl Default for Saved {
    fn default() -> Self {
        Saved {
            playlist: Vec::new(),
            current: None,
            current_path: None,
            skin: Skin::Modern,
            volume: STARTUP_VOLUME,
            shuffle: false,
            repeat: Repeat::All,
            online: true,
            glow: true,
            waveform: true,
            discord: false,
            discord_client_id: String::new(),
            window_size: None,
            eq: EqSettings::default(),
            hp_profiles: Vec::new(),
            hp_selected: None,
            hp_enabled: true,
            crossfeed: eq::Crossfeed::Off,
            desktop_lyrics: Default::default(),
            replaygain: replaygain::Settings::default(),
            mini: false,
            mini_on_top: true,
            viz_mode: Default::default(),
            lyrics_shifts: HashMap::new(),
            output_device: None,
            maximized: false,
        }
    }
}

struct ScreenshotPlan {
    dir: PathBuf,
    queue: Vec<Skin>,
    next_at: f64,
    waiting: bool,
}

struct Viz {
    bars: Vec<f32>,
    peaks: Vec<f32>,
    wave: Vec<f32>,
    /// Finer spectrum and longer waveform for the full-screen visualizer (only while it's open).
    big_bars: Vec<f32>,
    big_peaks: Vec<f32>,
    big_wave: Vec<f32>,
}

pub struct App {
    player: Player,
    playlist: Vec<PathBuf>,
    library: HashMap<PathBuf, TrackMeta>,
    current: Option<usize>,
    selected: Option<usize>,
    skin: Skin,
    shuffle: bool,
    repeat: Repeat,
    online: bool,
    glow: bool,
    show_waveform: bool,
    /// The current track's waveform (once computed), its worker's results, and a cancel flag.
    wave: Option<(PathBuf, Vec<f32>)>,
    wave_tx: Sender<(PathBuf, Option<Vec<f32>>)>,
    wave_rx: Receiver<(PathBuf, Option<Vec<f32>>)>,
    wave_cancel: Arc<std::sync::atomic::AtomicBool>,
    discord: bool,
    discord_client_id: String,
    presence: discord::Presence,
    last_presence: Option<discord::Activity>,
    cover_url: Option<String>,
    show_settings: bool,
    desk: crate::desklyrics::Settings,
    desk_win: crate::desklyrics::Window,
    /// Screenshot mode: still to capture the desktop lyrics (drawn alone, see-through).
    desk_shot: bool,
    show_eq: bool,
    eq: EqSettings,
    hp_profiles: Vec<Correction>,
    hp_selected: Option<(String, String)>,
    hp_enabled: bool,
    /// The correction last handed to the player (to re-apply only when it changes).
    hp_applied: Option<Correction>,
    hp_query: String,
    /// AutoEq's headphone list once loaded; None until the first search.
    hp_index: Option<Vec<crate::autoeq::Entry>>,
    hp_busy: Option<String>,
    hp_error: Option<String>,
    /// What the last import turned into (format, fit, skipped lines).
    hp_note: Option<String>,
    crossfeed: eq::Crossfeed,
    hp_tx: Sender<HpMsg>,
    hp_rx: Receiver<HpMsg>,
    /// Loudness scans for files without ReplayGain tags (None inside: nothing to measure).
    loudness: crate::loudness::Scanner,
    scanned: HashMap<PathBuf, Option<Arc<crate::loudness::Loudness>>>,
    /// The current track's lyrics shift (seconds earlier; negative = later).
    lyrics_shift: f64,
    /// Full-screen visualizer on, starting it at launch (--visualizer), last mouse movement.
    visualizer: bool,
    start_visualizer: bool,
    viz_last_move: f64,
    /// Open in mini mode once the window exists (last session ended in it, or --mini).
    start_mini: bool,
    replaygain: replaygain::Settings,
    mini: bool,
    mini_on_top: bool,
    viz_mode: crate::visualizer::Mode,
    /// Per-track lyrics timing shifts in seconds, keyed by file path (only non-zero ones).
    lyrics_shifts: HashMap<String, f64>,
    /// Preferred playback device by name; None follows the system default.
    output_device: Option<String>,
    window_size: Option<Vec2>,
    maximized: bool,
    /// Applied on the first frame, once the window exists on the right monitor.
    restore_window: Option<(Option<[f32; 2]>, bool)>,
    restore_wait: u32,
    #[cfg(windows)]
    thumbbar: Option<crate::taskbar::Thumbbar>,
    #[cfg(windows)]
    thumbbar_tried: bool,
    #[cfg(windows)]
    media: Option<crate::media::Media>,
    /// The current cover as a PNG on disk, for the Windows media card.
    art_file: Option<PathBuf>,
    /// Amp skin: playlist editor shown under the amp.
    amp_playlist: bool,
    egui_ctx: egui::Context,
    scan_tx: Sender<Scan>,
    scan_rx: Receiver<Scan>,
    /// Bumped by Clear: older folder scans stop, and anything they still send is ignored.
    scan_gen: Arc<AtomicU64>,
    /// Playback devices and the system default, as last reported by the device watcher.
    output_devices: Vec<String>,
    default_device: Option<String>,
    device_rx: Receiver<(Option<String>, Vec<String>)>,
    /// Playing on the default because the preferred device is unplugged.
    output_fallback: bool,
    /// Drive letters whose CD has been looked up this session.
    discs_looked_up: std::collections::HashSet<char>,
    disc_tx: Sender<char>,
    disc_rx: Receiver<char>,
    /// Folder scans running in the background, and tracks they've found so far.
    scanning: usize,
    scan_found: usize,
    /// Playlist entries that pointed at files which don't exist (reported when a scan ends).
    scan_missing: usize,
    /// Folder the playlist load / save dialogs last used.
    playlist_dir: Option<PathBuf>,
    /// Start playing the first track the next scan batch delivers.
    autoplay_pending: bool,
    history: Vec<usize>,
    sleep: Sleep,
    /// Volume before the sleep fade started, restored once it pauses.
    sleep_fade_base: Option<f32>,
    /// "Play next" / "Add to queue": these play before the normal order, front first.
    queue: Vec<usize>,
    /// Column the playlist was last sorted by, and whether ascending.
    sort: Option<(SortKey, bool)>,
    /// Row being dragged to a new position, and the gap it would drop into.
    drag_row: Option<usize>,
    drop_slot: Option<usize>,
    /// Shuffle: tracks not yet played this round, in the order they'll play.
    shuffle_queue: Vec<usize>,
    /// Shuffle: tracks stepped back over with Previous; Next returns to them first.
    shuffle_forward: Vec<usize>,
    /// Shuffle was just turned on (or the playlist reset): build a new order when needed.
    shuffle_fresh: bool,
    /// Playlist index queued behind the current track for a gapless hand-over.
    preloaded: Option<usize>,
    /// Player generation a preload was already attempted for (one try per playback).
    preload_gen: Option<u64>,
    rng: u64,

    filter: String,
    filtered: Vec<usize>,
    filter_dirty: bool,
    scroll_to_current: bool,

    meta_tx: Sender<PathBuf>,
    meta_rx: Receiver<(PathBuf, TrackMeta)>,
    extras_tx: Sender<Extras>,
    extras_rx: Receiver<Extras>,

    cover: Option<(TextureHandle, Origin)>,
    lyrics: Option<(Lyrics, Origin)>,
    extras_loading: bool,
    last_lyric_line: Option<usize>,
    right_tab_lyrics: bool,

    viz: Viz,
    anim: Anim,
    started: Instant,
    last_frame: f64,
    status: Option<(String, f64)>,
    pending_seek: Option<f64>,
    screenshot: Option<ScreenshotPlan>,
    persist: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, opts: Options) -> Self {
        install(&cc.egui_ctx);

        let saved: Saved = if opts.fresh {
            Saved::default()
        } else {
            cc.storage.and_then(|s| eframe::get_value(s, "jamp")).unwrap_or_default()
        };

        // Tag reading happens on one background thread so big folders don't stall the UI.
        let (meta_tx, meta_jobs) = channel::<PathBuf>();
        let (meta_done, meta_rx) = channel();
        let ctx = cc.egui_ctx.clone();
        std::thread::spawn(move || {
            for path in meta_jobs {
                let m = meta::read_meta(&path);
                if meta_done.send((path, m)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        let (extras_tx, extras_rx) = channel();
        let (scan_tx, scan_rx) = channel();
        let (hp_tx, hp_rx) = channel();
        let (wave_tx, wave_rx) = channel();
        let (disc_tx, disc_rx) = channel();

        let mut player = Player::new(saved.output_device.as_deref());

        // Device watcher: reports the device list and the system default whenever they change
        // (headphones plugged in, default switched in Windows, a USB DAC unplugged).
        let (device_tx, device_rx) = channel();
        let watch_ctx = cc.egui_ctx.clone();
        std::thread::spawn(move || {
            let mut last = None;
            loop {
                let now = (audio::default_output_name(), audio::output_devices());
                if last.as_ref() != Some(&now) {
                    if device_tx.send(now.clone()).is_err() {
                        break;
                    }
                    watch_ctx.request_repaint();
                    last = Some(now);
                }
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        });
        // Always start quiet rather than restoring whatever the last session ended at.
        player.set_volume(STARTUP_VOLUME);

        let mut app = App {
            player,
            playlist: Vec::new(),
            library: HashMap::new(),
            current: None,
            selected: None,
            skin: opts.skin.unwrap_or(saved.skin),
            shuffle: saved.shuffle,
            repeat: saved.repeat,
            online: saved.online,
            glow: saved.glow,
            show_waveform: saved.waveform,
            wave: None,
            wave_tx,
            wave_rx,
            wave_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            discord: saved.discord,
            discord_client_id: saved.discord_client_id,
            presence: discord::Presence::new(),
            last_presence: None,
            cover_url: None,
            show_settings: opts.open_settings,
            desk: crate::desklyrics::Settings { on: saved.desktop_lyrics.on || opts.desktop_lyrics, ..saved.desktop_lyrics },
            desk_win: crate::desklyrics::Window::new(),
            desk_shot: opts.desktop_lyrics && opts.screenshot_dir.is_some(),
            show_eq: opts.open_eq,
            eq: saved.eq,
            hp_profiles: saved.hp_profiles,
            hp_selected: saved.hp_selected,
            hp_enabled: saved.hp_enabled,
            hp_applied: None,
            hp_query: String::new(),
            hp_index: None,
            hp_busy: None,
            hp_error: None,
            hp_note: None,
            crossfeed: saved.crossfeed,
            loudness: crate::loudness::Scanner::new(),
            scanned: HashMap::new(),
            hp_tx,
            hp_rx,
            replaygain: saved.replaygain,
            mini: false,
            mini_on_top: saved.mini_on_top,
            viz_mode: saved.viz_mode,
            visualizer: false,
            start_visualizer: opts.visualizer,
            viz_last_move: 0.0,
            lyrics_shifts: saved.lyrics_shifts,
            output_device: saved.output_device.clone(),
            output_devices: Vec::new(),
            default_device: None,
            device_rx,
            output_fallback: false,
            lyrics_shift: 0.0,
            start_mini: saved.mini || opts.mini,
            window_size: saved.window_size.map(Vec2::from),
            maximized: saved.maximized,
            restore_window: Some((opts.size.or(saved.window_size), saved.maximized && opts.size.is_none())),
            restore_wait: 0,
            #[cfg(windows)]
            thumbbar: None,
            #[cfg(windows)]
            thumbbar_tried: false,
            #[cfg(windows)]
            media: None,
            art_file: None,
            amp_playlist: true,
            egui_ctx: cc.egui_ctx.clone(),
            scan_tx,
            scan_rx,
            scan_gen: Arc::new(AtomicU64::new(0)),
            discs_looked_up: Default::default(),
            disc_tx,
            disc_rx,
            scanning: 0,
            scan_found: 0,
            scan_missing: 0,
            playlist_dir: None,
            autoplay_pending: false,
            history: Vec::new(),
            sleep: Sleep::Off,
            sleep_fade_base: None,
            queue: Vec::new(),
            sort: None,
            drag_row: None,
            drop_slot: None,
            shuffle_queue: Vec::new(),
            shuffle_forward: Vec::new(),
            shuffle_fresh: true,
            preloaded: None,
            preload_gen: None,
            rng: 0x9E37_79B9_7F4A_7C15 ^ std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1),
            filter: String::new(),
            filtered: Vec::new(),
            filter_dirty: true,
            scroll_to_current: false,
            meta_tx,
            meta_rx,
            extras_tx,
            extras_rx,
            cover: None,
            lyrics: None,
            extras_loading: false,
            last_lyric_line: None,
            right_tab_lyrics: false,
            viz: Viz {
                bars: vec![0.0; BANDS],
                peaks: vec![0.0; BANDS],
                wave: Vec::new(),
                big_bars: vec![0.0; crate::visualizer::BANDS],
                big_peaks: vec![0.0; crate::visualizer::BANDS],
                big_wave: Vec::new(),
            },
            anim: Anim { cd_lid: 1.0, arm_lift: 1.0, ..Default::default() },
            started: Instant::now(),
            last_frame: 0.0,
            status: None,
            pending_seek: opts.seek,
            screenshot: opts.screenshot_dir.map(|dir| ScreenshotPlan { dir, queue: Skin::ALL.to_vec(), next_at: 4.0, waiting: false }),
            persist: !opts.fresh,
        };
        if app.screenshot.is_some() {
            app.persist = false;
        }
        set_glow(app.glow);
        match opts.sleep {
            Some(SleepStart::Minutes(m)) => app.sleep = Sleep::At(m * 60.0),
            Some(SleepStart::EndOfTrack) => app.sleep = Sleep::EndOfTrack,
            None => {}
        }
        app.player.set_eq(&app.eq);
        app.apply_correction();
        app.player.set_crossfeed(app.crossfeed);
        app.presence.configure(app.discord, &app.discord_client_id);

        let saved_len = saved.playlist.len();
        let restored: Vec<PathBuf> = saved.playlist.into_iter().filter(|p| crate::cue::exists(p)).collect();
        let nothing_missing = restored.len() == saved_len;
        let had_restored = !restored.is_empty();
        app.add_paths(restored, false, &cc.egui_ctx);
        if !opts.files.is_empty() {
            app.add_paths(opts.files, true, &cc.egui_ctx);
        } else if had_restored {
            // Find the track by path; older settings only have the index, which is only
            // trustworthy if no earlier file went missing.
            let by_path = saved.current_path.as_ref().and_then(|p| app.playlist.iter().position(|x| x == p));
            let by_index = saved.current.filter(|i| saved.current_path.is_none() && nothing_missing && *i < app.playlist.len());
            if let Some(i) = by_path.or(by_index) {
                app.load_index(i, true, &cc.egui_ctx);
            }
        }
        app
    }

    fn ctx_clone(&self) -> egui::Context {
        self.egui_ctx.clone()
    }

    fn time(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    fn set_status(&mut self, s: impl Into<String>) {
        self.status = Some((s.into(), self.time() + 6.0));
    }

    fn rand(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    // ----------------------------------------------------------------------------- playlist

    /// Adds files right away; folders and .m3u playlists are scanned on a background thread
    /// (a big library would otherwise freeze the window) and arrive in batches via `pump`.
    /// With `autoplay`, the first added track starts playing.
    fn add_paths(&mut self, paths: Vec<PathBuf>, autoplay: bool, ctx: &egui::Context) {
        let (files, to_scan): (Vec<PathBuf>, Vec<PathBuf>) =
            paths.into_iter().partition(|p| audio::is_audio_file(p) && p.is_file());
        let files = split_by_cue_sheets(files);
        let start = self.playlist.len();
        self.append(files);
        if autoplay && self.playlist.len() > start {
            self.advance_from(start, ctx);
        } else if autoplay {
            self.autoplay_pending = true;
        }
        if !to_scan.is_empty() {
            self.scanning += 1;
            let tx = self.scan_tx.clone();
            let ctx = ctx.clone();
            let live = self.scan_gen.clone();
            let gen = live.load(Ordering::Relaxed);
            std::thread::spawn(move || {
                let mut batch = Batcher { buf: Vec::new(), tx: &tx, ctx: &ctx, gen, live: &live };
                for p in to_scan {
                    collect(&p, &mut batch);
                }
                batch.flush();
                let _ = tx.send(Scan::Done(gen));
                ctx.request_repaint();
            });
        }
    }

    fn append(&mut self, files: Vec<PathBuf>) {
        let mut seen: std::collections::HashSet<PathBuf> = self.playlist.iter().cloned().collect();
        let before = files.len();
        let files: Vec<PathBuf> = files.into_iter().filter(|f| seen.insert(f.clone())).collect();
        if files.len() < before {
            let n = before - files.len();
            self.set_status(format!("Skipped {n} track{} already in the playlist", if n == 1 { "" } else { "s" }));
        }
        for f in files {
            if is_cd_track(&f) {
                self.lookup_disc_of(&f);
            }
            if !self.library.contains_key(&f) {
                // placeholder from the file name until the tag reader gets to it
                let mut m = TrackMeta::default();
                m.title = f.file_stem().and_then(|s| s.to_str()).unwrap_or("?").to_string();
                self.library.insert(f.clone(), m);
                let _ = self.meta_tx.send(f.clone());
            }
            self.playlist.push(f);
            // New tracks join the current shuffle round at random spots.
            if self.shuffle && !self.shuffle_fresh {
                let at = (self.rand() % (self.shuffle_queue.len() as u64 + 1)) as usize;
                self.shuffle_queue.insert(at, self.playlist.len() - 1);
            }
        }
        self.filter_dirty = true;
        self.replan();
    }

    fn remove(&mut self, idx: usize) {
        if idx >= self.playlist.len() {
            return;
        }
        self.playlist.remove(idx);
        self.current = match self.current {
            Some(c) if c == idx => {
                self.player.stop();
                None
            }
            Some(c) if c > idx => Some(c - 1),
            c => c,
        };
        self.selected = self.selected.filter(|s| *s < self.playlist.len());
        self.history.clear();
        for list in [&mut self.shuffle_queue, &mut self.shuffle_forward, &mut self.queue] {
            list.retain(|&i| i != idx);
            for i in list.iter_mut() {
                if *i > idx {
                    *i -= 1;
                }
            }
        }
        self.filter_dirty = true;
        self.replan();
    }

    fn clear(&mut self) {
        self.player.stop();
        self.playlist.clear();
        self.current = None;
        self.selected = None;
        self.cover = None;
        self.lyrics = None;
        self.history.clear();
        self.shuffle_queue.clear();
        self.shuffle_forward.clear();
        self.shuffle_fresh = true;
        self.queue.clear();
        // Stop folder scans still running, or the playlist would refill (and maybe start playing).
        self.scan_gen.fetch_add(1, Ordering::Relaxed);
        self.loudness.clear();
        self.scanning = 0;
        self.scan_found = 0;
        self.scan_missing = 0;
        self.autoplay_pending = false;
        self.filter_dirty = true;
        self.replan();
    }

    fn meta_of(&self, idx: usize) -> Option<&TrackMeta> {
        self.playlist.get(idx).and_then(|p| self.library.get(p))
    }

    /// Loads a track; false (with the reason in the status line) if it can't be played.
    fn load_index(&mut self, idx: usize, paused: bool, ctx: &egui::Context) -> bool {
        let Some(path) = self.playlist.get(idx).cloned() else { return false };
        if let Err(e) = self.player.load(&path, 0.0, paused, self.rg_gain(idx)) {
            self.set_status(e);
            return false;
        }
        self.track_started(idx, ctx);
        true
    }

    /// Works out the track's waveform for the seek bar on a worker thread (cached per file).
    fn start_waveform(&mut self, path: PathBuf, ctx: &egui::Context) {
        self.wave_cancel.store(true, Ordering::Relaxed); // the previous track's, if still running
        if self.wave.as_ref().is_some_and(|(p, _)| *p == path) {
            return; // same track again (repeat-one): already have it
        }
        self.wave = None;
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.wave_cancel = cancel.clone();
        let (tx, ctx) = (self.wave_tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let wave = crate::waveform::load(&path, &cancel);
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send((path, wave));
                ctx.request_repaint();
            }
        });
    }

    /// The waveform to draw for the playing track, if it's ready and switched on.
    fn current_wave(&self) -> Option<&[f32]> {
        let current = self.current.and_then(|i| self.playlist.get(i))?;
        self.wave.as_ref().filter(|(p, _)| self.show_waveform && p == current).map(|(_, w)| w.as_slice())
    }

    /// Finds lyrics and cover art for a track on a worker thread (`meta` None = read it fresh).
    fn spawn_extras(&mut self, path: PathBuf, meta: Option<TrackMeta>, ctx: &egui::Context) {
        let online = self.online;
        let tx = self.extras_tx.clone();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let meta = meta.unwrap_or_else(|| meta::read_meta(&path));
            let mut extras = online::resolve(&path, &meta, online);
            extras.art_file = extras.cover.as_ref().and_then(|(img, _)| write_art(&path, img));
            let _ = tx.send(extras);
            ctx2.request_repaint();
        });
    }

    /// Looks up a CD's names on MusicBrainz once per session (cached per disc afterwards).
    fn lookup_disc_of(&mut self, path: &Path) {
        let Some(letter) = crate::cdda::drive_letter(path) else { return };
        if !self.discs_looked_up.insert(letter) {
            return;
        }
        let (online, tx, ctx) = (self.online, self.disc_tx.clone(), self.ctx_clone());
        std::thread::spawn(move || {
            if let Ok(toc) = crate::cdda::read_toc(letter) {
                if online::lookup_disc(&toc, online) {
                    let _ = tx.send(letter);
                    ctx.request_repaint();
                }
            }
        });
    }

    /// Everything that follows a track starting, whether it was loaded or handed over gaplessly.
    fn track_started(&mut self, idx: usize, ctx: &egui::Context) {
        let Some(path) = self.playlist.get(idx).cloned() else { return };
        self.preloaded = None;
        self.preload_gen = None;
        self.consume(idx);
        self.lyrics_shift = self.lyrics_shifts.get(&path.to_string_lossy().into_owned()).copied().unwrap_or(0.0);
        if let Some(prev) = self.current.filter(|c| *c != idx) {
            self.history.push(prev);
        }
        self.current = Some(idx);
        self.selected = Some(idx);
        self.scroll_to_current = true;
        self.cover = None;
        self.cover_url = None;
        self.lyrics = None;
        self.last_lyric_line = None;
        self.extras_loading = true;

        let meta = self.library.get(&path).cloned().filter(|m| m.tagged || m.duration.is_some());
        self.start_waveform(path.clone(), ctx);
        self.request_scans(idx, ctx);
        self.spawn_extras(path, meta, ctx);

        let title = self.meta_of(idx).map(|m| m.display_title()).unwrap_or_default();
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("{title} — JAMP")));
    }

    fn play_index(&mut self, idx: usize, ctx: &egui::Context) {
        self.load_index(idx, false, ctx);
    }

    /// Plays the next track, skipping any that can't be opened (corrupt, or a format that needs
    /// ffmpeg). Gives up after one lap of the playlist so a folder of bad files can't spin.
    fn advance(&mut self, manual: bool, ctx: &egui::Context) {
        // every pass that doesn't return is one more unplayable track
        for skipped in 0..self.playlist.len().max(1) {
            let Some(i) = self.upcoming(manual) else { break };
            if self.load_index(i, false, ctx) {
                if skipped > 0 {
                    let s = if skipped == 1 { "" } else { "s" };
                    self.set_status(format!("Skipped {skipped} track{s} that couldn't be played"));
                }
                return;
            }
            // Treat the broken track as played so the next pick moves past it.
            self.consume(i);
            self.current = Some(i);
            if !manual && self.repeat == Repeat::One {
                break;
            }
        }
        self.player.stop();
    }

    /// Plays `idx`, or the first playable track after it.
    fn advance_from(&mut self, idx: usize, ctx: &egui::Context) {
        if !self.load_index(idx, false, ctx) {
            self.current = Some(idx);
            self.advance(true, ctx);
        }
    }

    /// The track that should play next, without using it up: gapless playback looks ahead,
    /// and the plan may still change before the current track ends.
    fn upcoming(&mut self, manual: bool) -> Option<usize> {
        let n = self.playlist.len();
        if n == 0 {
            return None;
        }
        // Anything queued with "Play next" / "Add to queue" comes first, even over repeat-one.
        if let Some(&i) = self.queue.first() {
            return Some(i);
        }
        if !manual && self.repeat == Repeat::One {
            return self.current.or(Some(0));
        }
        let wrap = manual || self.repeat == Repeat::All;
        if self.shuffle {
            if let Some(&i) = self.shuffle_forward.last() {
                return Some(i);
            }
            if self.shuffle_fresh {
                self.reshuffle(true); // the playing track already counts as played
            } else if self.shuffle_queue.is_empty() && wrap {
                self.reshuffle(false);
            }
            // a one-track playlist has nothing else to shuffle to
            return self.shuffle_queue.first().copied().or((n == 1 && wrap).then_some(0));
        }
        match self.current {
            None => Some(0),
            Some(c) if c + 1 < n => Some(c + 1),
            Some(_) if wrap => Some(0),
            Some(_) => None,
        }
    }

    /// Changes and remembers the current track's lyrics timing.
    fn set_lyrics_shift(&mut self, shift: f64) {
        let shift = (shift / LYRICS_STEP).round() * LYRICS_STEP; // no float drift from repeated steps
        self.lyrics_shift = shift;
        if let Some(path) = self.current.and_then(|i| self.playlist.get(i)) {
            let key = path.to_string_lossy().into_owned();
            if shift == 0.0 {
                self.lyrics_shifts.remove(&key);
            } else {
                self.lyrics_shifts.insert(key, shift);
            }
        }
    }

    /// Plays on the preferred device when it's connected, otherwise the system default (and
    /// follows the default when it changes).
    fn sync_output(&mut self) {
        let preferred = self.output_device.clone().filter(|n| self.output_devices.contains(n));
        let wanted = preferred.clone().or_else(|| self.default_device.clone());
        if wanted.is_none() || wanted.as_deref() == self.player.device_name() {
            return;
        }
        match self.player.set_output(preferred.as_deref()) {
            Ok(()) => {
                let fallback = self.output_device.is_some() && preferred.is_none();
                if fallback && !self.output_fallback {
                    let name = self.output_device.clone().unwrap_or_default();
                    self.set_status(format!("{name} isn't connected; playing on the system default"));
                } else if !fallback && self.output_fallback {
                    self.set_status(format!("Back on {}", self.player.device_name().unwrap_or("your device")));
                }
                self.output_fallback = fallback;
            }
            Err(e) => self.set_status(format!("Couldn't switch output: {e}")),
        }
    }

    /// Sets the sleep timer. Cancelling during the fade puts the volume back.
    fn set_sleep(&mut self, sleep: Sleep) {
        if let Some(v) = self.sleep_fade_base.take() {
            self.player.set_volume(v);
        }
        self.sleep = sleep;
        self.replan(); // "end of this track" must not roll gaplessly into the next song
    }

    /// Fades out over the last SLEEP_FADE seconds, then pauses and restores the volume.
    fn tick_sleep(&mut self) {
        let Sleep::At(deadline) = self.sleep else { return };
        let left = deadline - self.time();
        if left <= 0.0 {
            if self.player.is_playing() {
                self.player.set_paused(true);
            }
            if let Some(v) = self.sleep_fade_base.take() {
                self.player.set_volume(v);
            }
            self.sleep = Sleep::Off;
            self.set_status("Sleep timer: playback paused");
        } else if left <= SLEEP_FADE && self.player.is_playing() {
            let base = *self.sleep_fade_base.get_or_insert(self.player.volume());
            self.player.set_volume(base * (left / SLEEP_FADE) as f32);
        }
    }

    fn selected_profile(&self) -> Option<&Correction> {
        let (name, source) = self.hp_selected.as_ref()?;
        self.hp_profiles.iter().find(|c| &c.name == name && &c.source == source)
    }

    /// The correction for the current output: the chosen profile unless it's tied to another
    /// output; otherwise any profile tied to this one; otherwise none.
    fn effective_correction(&self) -> Option<&Correction> {
        if !self.hp_enabled {
            return None;
        }
        let device = self.player.device_name();
        let here = |c: &&Correction| c.device.is_none() || c.device.as_deref() == device;
        self.selected_profile()
            .filter(here)
            .or_else(|| self.hp_profiles.iter().find(|c| c.device.is_some() && c.device.as_deref() == device))
    }

    /// Hands the right correction to the player when it changed.
    fn apply_correction(&mut self) {
        let wanted = self.effective_correction().cloned();
        if wanted != self.hp_applied {
            self.player.set_correction(wanted.as_ref());
            self.hp_applied = wanted;
        }
    }

    /// Adds (or replaces) a profile and makes it the chosen one.
    fn add_profile(&mut self, c: Correction) {
        self.hp_error = None;
        self.hp_note = None;
        self.hp_selected = Some((c.name.clone(), c.source.clone()));
        match self.hp_profiles.iter_mut().find(|p| p.name == c.name && p.source == c.source) {
            Some(existing) => {
                let device = existing.device.clone();
                *existing = Correction { device, ..c };
            }
            None => self.hp_profiles.push(c),
        }
        self.hp_enabled = true;
        self.apply_correction();
    }

    fn import_profile(&mut self) {
        let Some(file) = rfd::FileDialog::new()
            .add_filter("EQ presets", &["txt", "json", "csv", "tsv", "cfg"])
            .add_filter("All files", &["*"])
            .pick_file()
        else {
            return;
        };
        let file_name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let text = match std::fs::read(&file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => {
                self.hp_error = Some(format!("{file_name}: {e}"));
                return;
            }
        };
        match crate::eqimport::parse(&text) {
            Ok(p) => {
                let stem = file.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                let name = ["ParametricEQ", "FixedBandEQ", "GraphicEQ"]
                    .iter()
                    .fold(stem.clone(), |n, suffix| n.trim_end_matches(suffix).trim_end().to_string());
                let name = if name.is_empty() { stem } else { name };
                let mut note = format!("Imported {file_name} ({}): {} filters", p.format, p.filters.len());
                if let Some(err) = p.fit_error_db {
                    note += &format!(", matches the curve within {err:.1} dB");
                }
                if p.skipped > 0 {
                    note += &format!(" · {} unsupported line(s) skipped", p.skipped);
                }
                self.add_profile(Correction { name, source: "imported file".into(), preamp_db: p.preamp_db, filters: p.filters, device: None });
                self.hp_note = Some(note);
            }
            Err(e) => self.hp_error = Some(format!("{file_name}: {e}")),
        }
    }

    /// The "Headphone correction" part of the EQ window.
    fn headphone_section(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Headphone correction").font(bold(16.0)).color(TEAL));
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.hp_enabled, "Correct my headphones")
                .on_hover_text("Applies a measured correction profile (AutoEq) that flattens your headphone or IEM. Your EQ above still works on top.");
            let label = match self.selected_profile() {
                Some(c) => format!("{} ({})", c.name, c.source),
                None => "Choose a profile…".into(),
            };
            let mut pick = None;
            egui::ComboBox::from_id_salt("hp-profile").width(300.0).selected_text(label).show_ui(ui, |ui| {
                for c in &self.hp_profiles {
                    let key = (c.name.clone(), c.source.clone());
                    let text = format!("{} ({}){}", c.name, c.source, c.device.as_ref().map(|d| format!(" · {d}")).unwrap_or_default());
                    if ui.selectable_label(self.hp_selected.as_ref() == Some(&key), text).clicked() {
                        pick = Some(key);
                    }
                }
                if self.hp_profiles.is_empty() {
                    ui.label(RichText::new("No profiles yet: search below").small().color(DIM));
                }
            });
            if let Some(key) = pick {
                self.hp_selected = Some(key);
            }
            if self.selected_profile().is_some() && ui.small_button("Remove").clicked() {
                if let Some((name, source)) = self.hp_selected.take() {
                    self.hp_profiles.retain(|c| !(c.name == name && c.source == source));
                }
            }
        });

        // tie the chosen profile to this output device
        let device = self.player.device_name().map(str::to_string);
        if let (Some(dev), Some((name, source))) = (device.clone(), self.hp_selected.clone()) {
            if let Some(c) = self.hp_profiles.iter_mut().find(|c| c.name == name && c.source == source) {
                let mut tied = c.device.as_deref() == Some(dev.as_str());
                let shown = if self.screenshot.is_some() { "this output".to_string() } else { dev.clone() };
                if ui.checkbox(&mut tied, format!("Only on {shown}"))
                    .on_hover_text("Switch the correction off automatically when you play through another output (e.g. speakers).")
                    .changed()
                {
                    c.device = tied.then_some(dev);
                }
            }
        }
        let status = match (self.hp_enabled, self.effective_correction(), self.selected_profile()) {
            (false, ..) => "Off".to_string(),
            (true, Some(c), _) => format!("Active: {} · {} filters · preamp {:+.1} dB", c.name, c.filters.len(), c.preamp_db),
            (true, None, Some(c)) => format!("Not used on this output ({} is tied to {})", c.name, c.device.clone().unwrap_or_default()),
            (true, None, None) => "No profile chosen".to_string(),
        };
        ui.label(RichText::new(status).small().color(DIM));

        ui.horizontal(|ui| {
            ui.label("Crossfeed").on_hover_text(
                "Blends a little of each channel's bass into the other ear, as speakers would, so hard-panned \
                 stereo sounds less \"inside your head\". For headphones; stereo tracks only.",
            );
            let before = self.crossfeed;
            for c in eq::Crossfeed::ALL {
                ui.selectable_value(&mut self.crossfeed, c, c.label()).on_hover_text(c.describe());
            }
            if self.crossfeed != before {
                self.player.set_crossfeed(self.crossfeed);
            }
        });

        // find one in AutoEq
        ui.horizontal(|ui| {
            let r = ui.add(egui::TextEdit::singleline(&mut self.hp_query).hint_text("Find your headphones or IEMs (e.g. HD 560S)…").desired_width(330.0));
            if (r.changed() || r.gained_focus()) && self.hp_index.is_none() && self.hp_busy.is_none() {
                self.hp_busy = Some("Loading the AutoEq list…".into());
                let (tx, ctx) = (self.hp_tx.clone(), ui.ctx().clone());
                std::thread::spawn(move || {
                    let _ = tx.send(HpMsg::Index(crate::autoeq::load_index()));
                    ctx.request_repaint();
                });
            }
            if ui
                .button("Import file…")
                .on_hover_text("AutoEq ParametricEQ / GraphicEQ, Equalizer APO or Peace config, Wavelet, EasyEffects preset, or a frequency,gain CSV")
                .clicked()
            {
                self.import_profile();
            }
            ui.hyperlink_to("AutoEq", "https://autoeq.app");
        });
        if let Some(busy) = &self.hp_busy {
            ui.label(RichText::new(busy).small().color(TEAL));
        }
        if let Some(err) = &self.hp_error {
            ui.label(RichText::new(err).small().color(MAGENTA));
        }
        if let Some(note) = &self.hp_note {
            ui.label(RichText::new(note).small().color(TEAL));
        }
        let mut download = None;
        if let Some(index) = &self.hp_index {
            let hits = crate::autoeq::search(index, &self.hp_query, 12);
            if !self.hp_query.trim().is_empty() {
                if hits.is_empty() {
                    ui.label(RichText::new("No matches in AutoEq").small().color(DIM));
                }
                egui::ScrollArea::vertical().max_height(150.0).id_salt("hp-hits").show(ui, |ui| {
                    for e in hits {
                        ui.horizontal(|ui| {
                            if ui.small_button("Use").clicked() {
                                download = Some(e.clone());
                            }
                            ui.label(RichText::new(&e.name).color(YELLOW));
                            ui.label(RichText::new(format!("by {}", e.source)).small().color(DIM));
                        });
                    }
                });
            }
        }
        if let Some(entry) = download {
            self.hp_busy = Some(format!("Downloading {}…", entry.name));
            let (tx, ctx) = (self.hp_tx.clone(), ui.ctx().clone());
            std::thread::spawn(move || {
                let _ = tx.send(HpMsg::Profile(crate::autoeq::fetch_profile(&entry)));
                ctx.request_repaint();
            });
        }
        self.apply_correction();
        ui.separator();
    }

    /// ReplayGain to apply to a playlist entry, in dB.
    fn rg_gain(&self, idx: usize) -> f32 {
        let Some(path) = self.playlist.get(idx) else { return 0.0 };
        replaygain::gain_db(&self.rg_info(path, self.library.get(path)), &self.replaygain)
    }

    /// A file's ReplayGain values: from its tags, or else from JAMP's own loudness scan.
    fn rg_info(&self, path: &Path, meta: Option<&TrackMeta>) -> replaygain::Info {
        let tags = meta.map(|m| m.replaygain).unwrap_or_default();
        if tags.track_gain.is_some() || tags.album_gain.is_some() || !self.replaygain.scan {
            return tags;
        }
        let Some(Some(scan)) = self.scanned.get(path) else { return tags };
        let mut info = scan.info();
        if self.replaygain.mode == RgMode::Album {
            if let Some((gain, peak)) = self.scanned_album(path, meta) {
                info.album_gain = Some(gain);
                info.album_peak = Some(peak);
            }
        }
        info
    }

    /// The album's gain from its tracks' scans, once every track of it in the playlist (same
    /// folder and album tag) has been scanned.
    fn scanned_album(&self, path: &Path, meta: Option<&TrackMeta>) -> Option<(f32, f32)> {
        let album = meta.map(|m| m.album.as_str()).filter(|a| !a.is_empty())?;
        let mut scans = Vec::new();
        for p in self.album_tracks(path, album) {
            match self.scanned.get(p) {
                Some(Some(l)) => scans.push(l.as_ref()),
                Some(None) => {}       // silent / unreadable: doesn't count
                None => return None,   // not scanned yet
            }
        }
        crate::loudness::album(&scans)
    }

    fn album_tracks<'a>(&'a self, path: &'a Path, album: &'a str) -> impl Iterator<Item = &'a PathBuf> + 'a {
        let mut seen = HashSet::new();
        self.playlist
            .iter()
            .filter(move |p| p.parent() == path.parent() && self.library.get(*p).is_some_and(|m| m.album == album))
            .filter(move |p| seen.insert(*p))
    }

    /// Would this file be scanned (no tags of its own, not scanned yet)?
    fn needs_scan(&self, path: &Path) -> bool {
        !self.scanned.contains_key(path)
            && !self.library.get(path).is_some_and(|m| m.replaygain.track_gain.is_some() || m.replaygain.album_gain.is_some())
            && !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("cda"))
    }

    /// Scans the playing track (first), the next one, and in album mode the rest of its album.
    fn request_scans(&mut self, idx: usize, ctx: &egui::Context) {
        if !self.replaygain.scan || self.replaygain.mode == RgMode::Off {
            return;
        }
        let Some(path) = self.playlist.get(idx).cloned() else { return };
        let mut wanted = vec![(path.clone(), true)];
        if let Some(next) = self.upcoming(false).and_then(|i| self.playlist.get(i)) {
            wanted.push((next.clone(), false));
        }
        if self.replaygain.mode == RgMode::Album {
            if let Some(album) = self.library.get(&path).map(|m| m.album.clone()).filter(|a| !a.is_empty()) {
                wanted.extend(self.album_tracks(&path, &album).map(|p| (p.clone(), false)));
            }
        }
        for (p, urgent) in wanted {
            if self.needs_scan(&p) {
                self.loudness.request(p, urgent, ctx);
            }
        }
    }

    /// Re-applies ReplayGain after a scan finished. The playing track only changes in its first
    /// seconds, so the volume doesn't jump in the middle of a song.
    fn refresh_gains(&mut self) {
        if let Some(i) = self.current {
            if self.player.position() < 5.0 {
                let g = self.rg_gain(i);
                self.player.set_gain(g);
            }
        }
        if let Some(i) = self.preloaded {
            let g = self.rg_gain(i);
            self.player.set_preload_gain(g);
        }
    }

    /// Rearranges the playlist (`order[new] = old`) and re-maps every stored position.
    fn apply_order(&mut self, order: Vec<usize>) {
        debug_assert_eq!(order.len(), self.playlist.len());
        let new_of = inverse(&order);
        self.playlist = order.iter().map(|&old| self.playlist[old].clone()).collect();
        let remap = |i: &mut usize| *i = new_of[*i];
        self.current.iter_mut().for_each(remap);
        self.selected.iter_mut().for_each(remap);
        for list in [&mut self.history, &mut self.shuffle_queue, &mut self.shuffle_forward, &mut self.queue] {
            list.iter_mut().for_each(remap);
        }
        self.filter_dirty = true;
        self.replan(); // in normal order the next track may have changed
    }

    /// Moves a track so it lands before what's currently at `slot` (`slot == len` = the end).
    fn move_track(&mut self, from: usize, slot: usize) {
        let Some(order) = moved_order(self.playlist.len(), from, slot) else { return };
        self.sort = None; // a hand-made order
        self.apply_order(order);
    }

    /// Sorts the playlist by a column; sorting by the same column again reverses it.
    fn sort_by(&mut self, key: SortKey) {
        let ascending = !matches!(self.sort, Some((k, true)) if k == key);
        let empty = TrackMeta::default();
        let mut order: Vec<usize> = (0..self.playlist.len()).collect();
        order.sort_by(|&a, &b| {
            let (ma, mb) = (self.meta_of(a).unwrap_or(&empty), self.meta_of(b).unwrap_or(&empty));
            let path = |i: usize| self.playlist[i].to_string_lossy().to_lowercase();
            let track = |m: &TrackMeta| m.track_no.unwrap_or(0);
            let ord = match key {
                SortKey::Path => natural_cmp(&path(a), &path(b)),
                SortKey::Title => natural_cmp(&ma.title, &mb.title).then_with(|| natural_cmp(&ma.artist, &mb.artist)),
                SortKey::Artist => natural_cmp(&ma.artist, &mb.artist)
                    .then_with(|| natural_cmp(&ma.album, &mb.album))
                    .then_with(|| track(ma).cmp(&track(mb)))
                    .then_with(|| natural_cmp(&ma.title, &mb.title)),
                SortKey::Album => natural_cmp(&ma.album, &mb.album)
                    .then_with(|| track(ma).cmp(&track(mb)))
                    .then_with(|| natural_cmp(&ma.title, &mb.title)),
                SortKey::Duration => ma.duration.unwrap_or(0.0).total_cmp(&mb.duration.unwrap_or(0.0)),
            };
            if ascending { ord } else { ord.reverse() }
        });
        self.apply_order(order);
        self.sort = Some((key, ascending));
        self.scroll_to_current = true;
    }

    /// Marks a track as played for this shuffle round.
    fn consume(&mut self, idx: usize) {
        if let Some(pos) = self.queue.iter().position(|&q| q == idx) {
            self.queue.remove(pos);
        }
        if self.shuffle_forward.last() == Some(&idx) {
            self.shuffle_forward.pop();
        }
        self.shuffle_queue.retain(|&i| i != idx);
    }

    /// A new shuffle round in random order (Fisher-Yates): each track plays once before any
    /// repeats. The first round leaves out the track already playing (it's been heard); later
    /// rounds hold every track but never start with the song that just ended.
    fn reshuffle(&mut self, exclude_current: bool) {
        let mut order: Vec<usize> =
            (0..self.playlist.len()).filter(|i| !exclude_current || Some(*i) != self.current).collect();
        for i in (1..order.len()).rev() {
            let j = (self.rand() % (i as u64 + 1)) as usize;
            order.swap(i, j);
        }
        if order.len() > 1 && order.first() == self.current.as_ref() {
            let j = 1 + (self.rand() % (order.len() as u64 - 1)) as usize;
            order.swap(0, j);
        }
        self.shuffle_queue = order;
        self.shuffle_forward.clear();
        self.shuffle_fresh = false;
    }

    /// The next track changed (playlist edited, shuffle/repeat toggled): drop anything queued.
    fn replan(&mut self) {
        self.player.cancel_preload();
        self.preloaded = None;
        self.preload_gen = None;
    }

    /// Shortly before the end, queues the next track behind this one for a gapless hand-over.
    fn maybe_preload(&mut self) {
        if !self.player.is_loaded() || self.player.has_preload() || self.sleep == Sleep::EndOfTrack {
            return; // (stopping after this track: don't queue the next one)
        }
        let generation = self.player.generation();
        if self.preload_gen == Some(generation) {
            return; // already tried for this playback (e.g. formats didn't match)
        }
        let dur = self.duration();
        if dur <= 0.0 || dur - self.player.position() > PRELOAD_SECS {
            return;
        }
        self.preload_gen = Some(generation);
        let Some(i) = self.upcoming(false) else { return };
        let Some(path) = self.playlist.get(i).cloned() else { return };
        if let Ok(true) = self.player.preload(&path, self.rg_gain(i)) {
            self.preloaded = Some(i);
        }
    }

    fn act(&mut self, a: Action, ctx: &egui::Context) {
        match a {
            Action::Toggle => {
                if self.player.is_playing() {
                    self.player.set_paused(true);
                } else {
                    self.act(Action::Play, ctx);
                }
            }
            Action::Play => {
                if self.player.is_paused() {
                    self.player.set_paused(false);
                } else if !self.player.is_loaded() {
                    if let Some(i) = self.selected.or(self.current).or((!self.playlist.is_empty()).then_some(0)) {
                        self.play_index(i, ctx);
                    } else {
                        self.open_files();
                    }
                }
            }
            Action::Pause => {
                if self.player.is_loaded() {
                    self.player.set_paused(!self.player.is_paused());
                }
            }
            Action::Stop => {
                self.player.stop();
            }
            Action::Next => self.advance(true, ctx),
            Action::Prev => {
                if self.player.position() > 3.0 {
                    self.player.seek(0.0);
                } else if self.shuffle {
                    match self.history.pop() {
                        Some(i) => {
                            // Next should come back to the track we're leaving.
                            if let Some(c) = self.current {
                                self.shuffle_forward.push(c);
                            }
                            let hist = std::mem::take(&mut self.history);
                            self.play_index(i, ctx);
                            self.history = hist;
                        }
                        None => self.player.seek(0.0), // nothing earlier this session
                    }
                } else if let Some(i) = self.current.map(|c| if c == 0 { self.playlist.len().saturating_sub(1) } else { c - 1 }) {
                    self.play_index(i, ctx);
                }
            }
            Action::Seek(t) => {
                if self.player.is_loaded() {
                    let dur = self.duration();
                    self.player.seek(if dur > 0.0 { t.min(dur - 0.25) } else { t });
                }
            }
            Action::Volume(v) => self.player.set_volume(v),
            Action::Open => self.open_files(),
            Action::Shuffle => {
                self.shuffle = !self.shuffle;
                self.shuffle_queue.clear();
                self.shuffle_forward.clear();
                self.shuffle_fresh = true;
                self.replan();
            }
            Action::Repeat => {
                self.repeat = match self.repeat {
                    Repeat::Off => Repeat::All,
                    Repeat::All => Repeat::One,
                    Repeat::One => Repeat::Off,
                };
                self.replan();
            }
            Action::PlayIndex(i) => self.play_index(i, ctx),
            Action::TogglePlaylist => self.amp_playlist = !self.amp_playlist,
            Action::ToggleEq => self.show_eq = !self.show_eq,
        }
    }

    fn open_files(&mut self) {
        if let Some(files) = rfd::FileDialog::new()
            .add_filter("Audio", audio::AUDIO_EXTENSIONS)
            .add_filter("Playlists", &["m3u", "m3u8"])
            .add_filter("All files", &["*"])
            .pick_files()
        {
            self.add_paths(files, false, &self.ctx_clone());
        }
    }

    /// Replaces the playlist with a playlist file's tracks.
    fn load_playlist(&mut self) {
        let mut dialog = rfd::FileDialog::new().add_filter("Playlists", &["m3u8", "m3u"]);
        if let Some(dir) = &self.playlist_dir {
            dialog = dialog.set_directory(dir);
        }
        let Some(file) = dialog.pick_file() else { return };
        self.playlist_dir = file.parent().map(Path::to_path_buf);
        self.clear();
        self.add_paths(vec![file.clone()], false, &self.ctx_clone());
        self.set_status(format!("Loaded {}", file.file_name().unwrap_or_default().to_string_lossy()));
    }

    /// Saves the playlist as an extended .m3u8 (relative paths for tracks beside it).
    fn save_playlist(&mut self) {
        let mut dialog = rfd::FileDialog::new().add_filter("Playlist", &["m3u8"]).set_file_name("Playlist.m3u8");
        if let Some(dir) = &self.playlist_dir {
            dialog = dialog.set_directory(dir);
        }
        let Some(mut file) = dialog.save_file() else { return };
        if !file.extension().is_some_and(|e| e.eq_ignore_ascii_case("m3u8") || e.eq_ignore_ascii_case("m3u")) {
            file.set_extension("m3u8");
        }
        self.playlist_dir = file.parent().map(Path::to_path_buf);
        let tracks: Vec<(PathBuf, Option<&TrackMeta>)> =
            self.playlist.iter().map(|p| (p.clone(), self.library.get(p))).collect();
        let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        match crate::playlistfile::write(&file, &tracks) {
            Ok(()) => {
                let n = tracks.len();
                self.set_status(format!("Saved {n} track{} to {name}", if n == 1 { "" } else { "s" }));
            }
            Err(e) => self.set_status(format!("Couldn't save {name}: {e}")),
        }
    }

    fn open_folder(&mut self) {
        if let Some(dirs) = rfd::FileDialog::new().pick_folders() {
            self.add_paths(dirs, false, &self.ctx_clone());
        }
    }

    fn duration(&self) -> f64 {
        self.current.and_then(|i| self.meta_of(i)).and_then(|m| m.duration).unwrap_or(0.0)
    }

    // ----------------------------------------------------------------------------- per frame

    fn pump(&mut self, ctx: &egui::Context) {
        while let Ok((path, m)) = self.meta_rx.try_recv() {
            // Tags for a playing / queued track arrived after it started: fix its loudness.
            let gain = replaygain::gain_db(&self.rg_info(&path, Some(&m)), &self.replaygain);
            if self.current.and_then(|i| self.playlist.get(i)) == Some(&path) {
                self.player.set_gain(gain);
            }
            if self.preloaded.and_then(|i| self.playlist.get(i)) == Some(&path) {
                self.player.set_preload_gain(gain);
            }
            // The window title was set from the file name; give it the real tags once known.
            if self.current.and_then(|i| self.playlist.get(i)) == Some(&path) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("{} — JAMP", m.display_title())));
            }
            self.library.insert(path, m);
            self.filter_dirty = true;
        }
        let mut scans_arrived = false;
        while let Ok((path, result)) = self.loudness.rx.try_recv() {
            self.scanned.insert(path, result);
            scans_arrived = true;
        }
        if scans_arrived {
            self.refresh_gains();
        }
        while let Ok(ex) = self.extras_rx.try_recv() {
            if self.current.and_then(|i| self.playlist.get(i)) != Some(&ex.path) {
                continue; // stale: the user moved on
            }
            self.extras_loading = false;
            self.cover = ex.cover.map(|(img, o)| (ctx.load_texture("cover", img, egui::TextureOptions::LINEAR), o));
            self.lyrics = ex.lyrics.map(|(l, o)| (Lyrics::parse(&l), o));
            // Only the current track's art file is needed; drop the previous one.
            if let Some(old) = std::mem::replace(&mut self.art_file, ex.art_file) {
                if Some(&old) != self.art_file.as_ref() {
                    let _ = std::fs::remove_file(old);
                }
            }
            self.cover_url = ex.cover_url;
        }
        if let Some(t) = self.pending_seek {
            if self.player.is_loaded() && self.duration() > 0.0 {
                self.player.seek(t);
                self.pending_seek = None;
            }
        }
        while let Ok((path, wave)) = self.wave_rx.try_recv() {
            if self.current.and_then(|i| self.playlist.get(i)) == Some(&path) {
                self.wave = wave.map(|w| (path, w));
            }
        }
        let mut devices_changed = false;
        while let Ok((default, list)) = self.device_rx.try_recv() {
            self.default_device = default;
            self.output_devices = list;
            devices_changed = true;
        }
        if devices_changed {
            self.sync_output();
            self.apply_correction(); // a profile may be tied to the new output
        }
        while let Ok(msg) = self.hp_rx.try_recv() {
            self.hp_busy = None;
            match msg {
                HpMsg::Index(Ok(entries)) => {
                    self.hp_index = Some(entries);
                    self.hp_error = None;
                }
                HpMsg::Index(Err(e)) => self.hp_error = Some(format!("Couldn't load the AutoEq list: {e}")),
                HpMsg::Profile(Ok(c)) => self.add_profile(c),
                HpMsg::Profile(Err(e)) => self.hp_error = Some(format!("Couldn't download that profile: {e}")),
            }
        }
        while let Ok(letter) = self.disc_rx.try_recv() {
            let on_disc = |p: &PathBuf| is_cd_track(p) && crate::cdda::drive_letter(p) == Some(letter);
            for p in self.playlist.iter().filter(|p| on_disc(p)) {
                let _ = self.meta_tx.send(p.clone());
            }
            if let Some(path) = self.current.and_then(|i| self.playlist.get(i)).filter(|p| on_disc(p)).cloned() {
                self.extras_loading = true;
                self.spawn_extras(path, None, ctx); // now with real names: lyrics + cover
            }
        }
        while let Ok(msg) = self.scan_rx.try_recv() {
            match msg {
                Scan::Batch(gen, _) | Scan::Missing(gen, _) | Scan::Done(gen) if gen != self.scan_gen.load(Ordering::Relaxed) => {} // cancelled
                Scan::Missing(_, n) => self.scan_missing += n,
                Scan::Batch(_, files) => {
                    let start = self.playlist.len();
                    self.scan_found += files.len();
                    self.append(files);
                    if self.autoplay_pending && self.playlist.len() > start {
                        self.autoplay_pending = false;
                        if !self.player.is_loaded() {
                            self.advance_from(start, ctx);
                        }
                    }
                }
                Scan::Done(_) => {
                    self.scanning = self.scanning.saturating_sub(1);
                    if self.scanning == 0 {
                        self.scan_found = 0;
                        self.autoplay_pending = false;
                        if self.scan_missing > 0 {
                            let n = std::mem::take(&mut self.scan_missing);
                            self.set_status(format!(
                                "{n} track{} in the playlist {} found",
                                if n == 1 { "" } else { "s" },
                                if n == 1 { "wasn't" } else { "weren't" }
                            ));
                        }
                    }
                }
            }
        }
        // Gapless hand-over: the queued track has started playing on the same stream.
        if let Some(path) = self.player.poll_transition() {
            let idx = self
                .preloaded
                .take()
                .filter(|&i| self.playlist.get(i) == Some(&path))
                .or_else(|| self.playlist.iter().position(|p| *p == path));
            if let Some(i) = idx {
                self.track_started(i, ctx);
            }
        }
        if self.preloaded.is_some() && !self.player.has_preload() {
            self.preloaded = None; // a seek or reload dropped it
        }
        self.maybe_preload();
        if self.player.track_finished() {
            if self.sleep == Sleep::EndOfTrack {
                self.player.stop();
                self.sleep = Sleep::Off;
                self.set_status("Sleep timer: stopped at the end of the track");
            } else {
                self.advance(false, ctx);
            }
        }
        self.tick_sleep();
        if let Some(e) = self.player.last_error.take() {
            self.set_status(e);
        }
    }

    fn update_viz(&mut self, dt: f32) {
        let samples = self.player.recent_samples(2048);
        let rate = self.player.info.sample_rate.max(8000);
        let fresh = if self.player.is_playing() { audio::spectrum(&samples, BANDS, rate) } else { vec![0.0; BANDS] };
        for i in 0..BANDS {
            let b = &mut self.viz.bars[i];
            *b = if fresh[i] > *b { *b + (fresh[i] - *b) * 0.6 } else { (*b - dt * 1.6).max(fresh[i]) };
            let pk = &mut self.viz.peaks[i];
            *pk = if *b > *pk { *b } else { (*pk - dt * 0.45).max(0.0) };
        }
        let tail = &samples[samples.len().saturating_sub(512)..];
        self.viz.wave = if self.player.is_playing() { tail.iter().step_by(2).copied().collect() } else { Vec::new() };

        if self.visualizer {
            let playing = self.player.is_playing();
            let samples = self.player.recent_samples(4096);
            let n = crate::visualizer::BANDS;
            let fresh = if playing { audio::spectrum_n(&samples, n, rate, 2048) } else { vec![0.0; n] };
            for i in 0..n {
                let b = &mut self.viz.big_bars[i];
                *b = if fresh[i] > *b { *b + (fresh[i] - *b) * 0.6 } else { (*b - dt * 1.4).max(fresh[i]) };
                let pk = &mut self.viz.big_peaks[i];
                *pk = if *b > *pk { *b } else { (*pk - dt * 0.35).max(0.0) };
            }
            self.viz.big_wave = if playing { samples[samples.len().saturating_sub(2048)..].to_vec() } else { Vec::new() };
        }
    }

    fn update_anim(&mut self, dt: f32) {
        let loaded = self.player.is_loaded();
        let playing = self.player.is_playing();
        let a = &mut self.anim;
        let approach = |v: &mut f32, target: f32, rate: f32| *v += (target - *v) * (1.0 - (-dt * rate).exp());
        let toward = |v: &mut f32, target: f32, step: f32| {
            *v = if *v < target { (*v + step).min(target) } else { (*v - step).max(target) }
        };

        let spin = if playing { 1.0 } else { 0.0 };
        approach(&mut a.platter_speed, spin, 2.2); // a heavy platter takes a moment
        a.platter = (a.platter + a.platter_speed * 3.49 * dt) % std::f32::consts::TAU; // 33⅓ rpm
        toward(&mut a.arm, if loaded { 1.0 } else { 0.0 }, dt * 0.9);
        approach(&mut a.arm_lift, if playing && a.arm >= 1.0 { 0.0 } else { 1.0 }, 5.0);

        approach(&mut a.cd_speed, spin, 3.5);
        a.cd = (a.cd + a.cd_speed * 8.0 * dt) % std::f32::consts::TAU;
        approach(&mut a.cd_lid, if loaded { 0.0 } else { 1.0 }, 4.0);

        approach(&mut a.tape_speed, spin, 9.0);
        let dur = self.current.and_then(|i| self.playlist.get(i)).and_then(|p| self.library.get(p)).and_then(|m| m.duration).unwrap_or(0.0);
        let progress = if dur > 0.0 { (self.player.position() / dur).clamp(0.0, 1.0) as f32 } else { 0.0 };
        let (l, r) = skins::cassette::pack_radii(progress);
        a.reel_l += a.tape_speed * 1.6 / l * dt;
        a.reel_r += a.tape_speed * 1.6 / r * dt;
    }

    fn keyboard(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let mut acts = Vec::new();
        let mut toggle_mini = false;
        let mut toggle_viz = false;
        let mut toggle_desk = false;
        let mut viz_key: Option<Option<crate::visualizer::Mode>> = None; // Some(None) = next mode
        let in_viz = self.visualizer;
        ctx.input(|i| {
            if i.key_pressed(Key::F11) || (in_viz && i.key_pressed(Key::Escape)) {
                toggle_viz = true;
            }
            if in_viz {
                use crate::visualizer::Mode;
                if i.key_pressed(Key::Tab) {
                    viz_key = Some(None);
                }
                for (key, mode) in [(Key::Num1, Mode::Bars), (Key::Num2, Mode::Scope), (Key::Num3, Mode::Radial)] {
                    if i.key_pressed(key) {
                        viz_key = Some(Some(mode));
                    }
                }
            }
            if i.key_pressed(Key::Space) {
                acts.push(Action::Toggle);
            }
            if i.key_pressed(Key::ArrowRight) {
                acts.push(Action::Seek(self.player.position() + 5.0));
            }
            if i.key_pressed(Key::ArrowLeft) {
                acts.push(Action::Seek((self.player.position() - 5.0).max(0.0)));
            }
            if i.key_pressed(Key::ArrowUp) {
                acts.push(Action::Volume(self.player.volume() + 0.05));
            }
            if i.key_pressed(Key::ArrowDown) {
                acts.push(Action::Volume(self.player.volume() - 0.05));
            }
            if i.key_pressed(Key::N) {
                acts.push(Action::Next);
            }
            if i.key_pressed(Key::B) {
                acts.push(Action::Prev);
            }
            if i.modifiers.command && i.key_pressed(Key::M) {
                toggle_mini = true;
            }
            if i.modifiers.command && i.key_pressed(Key::O) {
                acts.push(Action::Open);
            }
            if i.modifiers.command && i.key_pressed(Key::L) {
                toggle_desk = true;
            }
        });
        for a in acts {
            self.act(a, ctx);
        }
        if toggle_mini {
            self.toggle_mini(ctx);
        }
        if toggle_viz {
            self.toggle_visualizer(ctx);
        }
        if toggle_desk {
            self.desk.on = !self.desk.on;
        }
        match viz_key {
            Some(Some(m)) => self.viz_mode = m,
            Some(None) => self.viz_mode = self.viz_mode.next(),
            None => {}
        }
        if ctx.input(|i| i.key_pressed(Key::Delete)) {
            if let Some(s) = self.selected {
                self.remove(s);
            }
        }
        if ctx.input(|i| i.key_pressed(Key::Enter)) {
            if let Some(s) = self.selected {
                self.play_index(s, ctx);
            }
        }
    }

    fn now_playing(&self) -> NowPlaying<'_> {
        NowPlaying {
            meta: self.current.and_then(|i| self.meta_of(i)),
            index: self.current,
            count: self.playlist.len(),
            pos: self.player.position(),
            dur: self.duration(),
            loaded: self.player.is_loaded(),
            playing: self.player.is_playing(),
            volume: self.player.volume(),
            shuffle: self.shuffle,
            repeat: self.repeat,
            cover: self.cover.as_ref().map(|(t, _)| t),
            lyrics: self.lyrics.as_ref().map(|(l, _)| l),
            bars: &self.viz.bars,
            peaks: &self.viz.peaks,
            wave: &self.viz.wave,
            info: self.player.info,
            time: self.time(),
            anim: &self.anim,
            playlist_visible: self.amp_playlist,
            eq_enabled: self.eq.enabled,
            lyrics_shift: self.lyrics_shift,
        }
    }

    // ----------------------------------------------------------------------------- panels

    fn header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            let (r, _) = ui.allocate_exact_size(Vec2::new(150.0, 52.0), Sense::hover());
            let p = ui.painter();
            p.text(r.left_center() + Vec2::new(3.0, 3.0), Align2::LEFT_CENTER, "JAMP", bold(48.0), MAGENTA);
            glow_text(p, r.left_center(), Align2::LEFT_CENTER, "JAMP", bold(48.0), MAGENTA);
            p.text(r.left_center(), Align2::LEFT_CENTER, "JAMP", bold(48.0), YELLOW);
            ui.vertical(|ui| {
                ui.add_space(10.0);
                ui.label(RichText::new("Just Another").color(TEAL));
                ui.label(RichText::new("Music Player").color(TEAL));
            });
            ui.add_space(18.0);

            // skins as desktop icons, like the site's header
            for skin in Skin::ALL {
                if desktop_icon(ui, skin, self.skin == skin).clicked() {
                    self.skin = skin;
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                let online = ui.selectable_label(self.online, if self.online { "Online: on" } else { "Online: off" })
                    .on_hover_text("Fetch missing lyrics (LRCLIB) and covers (iTunes / Cover Art Archive)\nonly when the file has none embedded.");
                if online.clicked() {
                    self.online = !self.online;
                }
                if ui.add(egui::Button::new("Settings").selected(self.show_settings)).clicked() {
                    self.show_settings = !self.show_settings;
                }
                if ui.button("Visualizer").on_hover_text("Full-screen visualizer (F11)").clicked() {
                    self.enter_visualizer(&ui.ctx().clone());
                }
                if ui.button("Mini").on_hover_text("Mini player (Ctrl+M)").clicked() {
                    self.toggle_mini(&ui.ctx().clone());
                }
                let eq_label = if self.eq.enabled { RichText::new("EQ").color(MAGENTA) } else { RichText::new("EQ") };
                if ui.add(egui::Button::new(eq_label).selected(self.show_eq)).on_hover_text("Equalizer").clicked() {
                    self.show_eq = !self.show_eq;
                }
                if ui.button("Add folder").clicked() {
                    self.open_folder();
                }
                if ui.button("Open files").clicked() {
                    self.open_files();
                }
            });
        });
    }

    /// Restores the saved window size/maximized state on the first frame, then keeps track of
    /// it. Minimized frames are ignored so a minimized close doesn't save a useless size.
    fn track_window(&mut self, ctx: &egui::Context) {
        if let Some((size, maximized)) = self.restore_window {
            let monitor = ctx.input(|i| i.viewport().monitor_size);
            // The monitor size can take a frame or two to arrive; it's needed for first-run sizing.
            if monitor.is_none() && self.restore_wait < 10 {
                self.restore_wait += 1;
                return;
            }
            self.restore_window = None;
            // Saved size, or on first run 80% of the monitor (a fixed default looks tiny on 4K).
            let size = size
                .map(|[w, h]| Vec2::new(w, h))
                .or_else(|| monitor.map(|m| m * 0.8))
                .map(|s| s.max(Vec2::new(860.0, 560.0)));
            if let Some(size) = size {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
                if let Some(monitor) = monitor {
                    let pos = ((monitor - size) * 0.5).max(Vec2::ZERO);
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos.to_pos2()));
                }
            }
            if std::mem::take(&mut self.start_mini) {
                self.enter_mini(ctx);
            } else if maximized {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
            }
            return;
        }
        if std::mem::take(&mut self.start_visualizer) {
            self.enter_visualizer(ctx);
        }
        if self.mini || self.visualizer {
            return; // keep the full player's size and maximized state for when we leave
        }
        let (maximized, minimized, inner) = ctx.input(|i| {
            let v = i.viewport();
            (v.maximized.unwrap_or(false), v.minimized.unwrap_or(false), v.inner_rect)
        });
        if minimized {
            return;
        }
        self.maximized = maximized;
        if let Some(r) = inner.filter(|r| !maximized && r.width() >= 400.0 && r.height() >= 300.0) {
            self.window_size = Some(r.size());
        }
    }

    /// Previous / Play-Pause / Next under the taskbar thumbnail.
    #[cfg(windows)]
    fn taskbar_buttons(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        use crate::taskbar::{Button, Thumbbar};
        if !self.thumbbar_tried {
            self.thumbbar_tried = true;
            if let Some(hwnd) = window_hwnd(frame) {
                self.thumbbar = Thumbbar::install(hwnd, ctx);
                // Media keys + the Windows media card need the same window handle.
                self.media = crate::media::Media::install(hwnd, ctx);
            }
        }
        let Some(bar) = &mut self.thumbbar else { return };
        bar.sync(self.player.is_playing());
        for click in Thumbbar::take_clicks() {
            let action = match click {
                Button::Prev => Action::Prev,
                Button::PlayPause => Action::Toggle,
                Button::Next => Action::Next,
            };
            self.act(action, ctx);
        }
    }

    /// Keyboard media keys, headset buttons and the media card in Windows' volume flyout.
    #[cfg(windows)]
    fn media_controls(&mut self, ctx: &egui::Context, _frame: &eframe::Frame) {
        use crate::media::{Event, NowInfo, SeekDirection, State};
        let Some(media) = &self.media else { return };
        let events = media.take_events();
        for event in events {
            let pos = self.player.position();
            let action = match event {
                Event::Play => Action::Play,
                Event::Pause if self.player.is_playing() => Action::Toggle,
                Event::Toggle => Action::Toggle,
                Event::Next => Action::Next,
                Event::Previous => Action::Prev,
                Event::Stop => Action::Stop,
                Event::Seek(SeekDirection::Forward) => Action::Seek(pos + 10.0),
                Event::Seek(SeekDirection::Backward) => Action::Seek((pos - 10.0).max(0.0)),
                Event::SeekBy(SeekDirection::Forward, d) => Action::Seek(pos + d.as_secs_f64()),
                Event::SeekBy(SeekDirection::Backward, d) => Action::Seek((pos - d.as_secs_f64()).max(0.0)),
                Event::SetPosition(p) => Action::Seek(p.0.as_secs_f64()),
                _ => continue,
            };
            self.act(action, ctx);
        }

        let state = if self.player.is_playing() {
            State::Playing
        } else if self.player.is_paused() {
            State::Paused
        } else {
            State::Stopped
        };
        let meta = self.current.filter(|_| state != State::Stopped).and_then(|i| self.meta_of(i)).cloned();
        let info = meta.as_ref().map(|m| NowInfo {
            title: &m.title,
            artist: &m.artist,
            album: &m.album,
            duration: m.duration.unwrap_or(0.0),
            art: self.art_file.as_deref(),
            state,
            position: self.player.position(),
        });
        if let Some(media) = &mut self.media {
            media.update(info);
        }
    }

    fn eq_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_eq;
        let mut eq = self.eq.clone();
        let rate = if self.player.info.sample_rate > 0 { self.player.info.sample_rate } else { 44_100 };
        egui::Window::new(RichText::new("Equalizer").font(bold(18.0)))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(560.0)
            .show(ctx, |ui| {
                self.headphone_section(ui);
                ui.label(RichText::new("Equalizer").font(bold(16.0)).color(TEAL));
                ui.horizontal(|ui| {
                    ui.checkbox(&mut eq.enabled, "Enabled");
                    egui::ComboBox::from_id_salt("eq-preset").selected_text(eq.preset.clone()).show_ui(ui, |ui| {
                        for (name, gains) in eq::PRESETS {
                            if ui.selectable_label(eq.preset == *name, *name).clicked() {
                                eq.gains_db = *gains;
                                eq.preset = name.to_string();
                                eq.enabled = true;
                            }
                        }
                    });
                    ui.checkbox(&mut eq.prevent_clipping, "Prevent clipping")
                        .on_hover_text("Lowers the overall level by the largest boost, so boosted bands can't distort.");
                    if ui.button("Reset").clicked() {
                        eq.gains_db = [0.0; 10];
                        eq.preamp_db = 0.0;
                        eq.preset = "Flat".into();
                    }
                });
                ui.add_space(6.0);
                eq_curve(ui, &eq, self.hp_applied.as_ref(), rate);
                ui.add_space(6.0);

                // vertical sliders: preamp, then the ten bands
                let before = eq.clone();
                ui.horizontal(|ui| {
                    ui.spacing_mut().slider_width = 150.0;
                    let column = |ui: &mut Ui, value: &mut f32, label: &str| {
                        ui.vertical(|ui| {
                            ui.set_width(40.0);
                            ui.label(RichText::new(format!("{:+.1}", value)).small().color(if *value == 0.0 { DIM } else { TEAL }));
                            let r = ui.add(
                                egui::Slider::new(value, -eq::MAX_DB..=eq::MAX_DB).vertical().step_by(0.5).show_value(false),
                            );
                            if r.double_clicked() {
                                *value = 0.0; // double-click a slider to centre it
                            }
                            ui.label(RichText::new(label).small());
                        });
                    };
                    column(ui, &mut eq.preamp_db, "Pre");
                    ui.separator();
                    for (gain, label) in eq.gains_db.iter_mut().zip(eq::BAND_LABELS) {
                        column(ui, gain, label);
                    }
                });
                if eq.gains_db != before.gains_db || eq.preamp_db != before.preamp_db {
                    eq.enabled = true; // moving a slider means you want to hear it
                    if let Some((name, _)) = eq::PRESETS.iter().find(|(_, g)| *g == eq.gains_db) {
                        eq.preset = name.to_string();
                    } else {
                        eq.preset = "Custom".into();
                    }
                }
                ui.label(RichText::new("Double-click a slider to reset it.").small().color(DIM));
            });
        if eq != self.eq {
            self.player.set_eq(&eq);
            self.eq = eq;
        }
        self.show_eq = open;
    }

    /// The normal layout: header, taskbar and the current skin's panels.
    fn full_view(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header").frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(8, 6))).show(ctx, |ui| self.header(ui));

        egui::TopBottomPanel::bottom("taskbar")
            .exact_height(40.0)
            .frame(egui::Frame::new().fill(MAGENTA).inner_margin(egui::Margin::symmetric(6, 4)))
            .show(ctx, |ui| {
                let r = ui.max_rect().expand2(Vec2::new(6.0, 4.0));
                ui.painter().line_segment([r.left_top(), r.right_top()], Stroke::new(2.0f32, WHITE));
                self.taskbar(ui, ctx);
            });

        let pad = egui::Frame::new().inner_margin(egui::Margin::same(10));
        let mut acts = Vec::new();
        match self.skin {
            Skin::Modern => {
                egui::SidePanel::left("np").resizable(true).default_width(300.0).width_range(220.0..=480.0).frame(pad).show(ctx, |ui| {
                    let src = self.cover.as_ref().map(|(_, o)| o.label());
                    window(ui, "Now Playing", |ui| skins::modern::now_playing(ui, &self.now_playing(), src));
                    ui.add_space(12.0);
                    window(ui, "Lyrics", |ui| self.lyrics_view(ui));
                });
                egui::CentralPanel::default().frame(pad).show(ctx, |ui| {
                    window(ui, "Playlist", |ui| self.playlist_view(ui, ctx, false));
                });
            }
            Skin::Amp => {
                egui::SidePanel::right("lyrics").resizable(true).default_width(320.0).frame(pad).show(ctx, |ui| {
                    window(ui, "Lyrics", |ui| self.lyrics_view(ui));
                });
                egui::CentralPanel::default().frame(pad).show(ctx, |ui| {
                    let avail = ui.available_rect_before_wrap();
                    let scale = (avail.width() / skins::amp::BASE.x).min(avail.height() * 0.45 / skins::amp::BASE.y).max(1.0);
                    let size = skins::amp::BASE * scale;
                    let rect = Rect::from_min_size(Pos2::new(avail.center().x - size.x / 2.0, avail.top()), size);
                    let np = self.now_playing();
                    acts = skins::amp::draw(ui, rect, &np);
                    ui.add_space(14.0);
                    let below = Rect::from_min_max(Pos2::new(rect.left(), rect.bottom() + 14.0), Pos2::new(rect.right(), avail.bottom()));
                    if self.amp_playlist {
                        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(below));
                        window(&mut child, "Playlist Editor", |ui| self.playlist_view(ui, ctx, true));
                    }
                });
            }
            device => {
                egui::SidePanel::right("side").resizable(true).default_width(360.0).width_range(260.0..=560.0).frame(pad).show(ctx, |ui| {
                    let title = if self.right_tab_lyrics { "Lyrics" } else { "Playlist" };
                    window(ui, title, |ui| {
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut self.right_tab_lyrics, false, "Playlist");
                            ui.selectable_value(&mut self.right_tab_lyrics, true, "Lyrics");
                        });
                        ui.separator();
                        if self.right_tab_lyrics {
                            self.lyrics_view(ui);
                        } else {
                            self.playlist_view(ui, ctx, true);
                        }
                    });
                });
                egui::CentralPanel::default().frame(pad).show(ctx, |ui| {
                    let name = match device {
                        Skin::Cd => "CD Player",
                        Skin::Mp3 => "MP3 Player",
                        Skin::Vinyl => "Turntable",
                        _ => "Cassette Deck",
                    };
                    window(ui, name, |ui| {
                        let np = self.now_playing();
                        let line = np.current_lyric().map(str::to_string);
                        let h = ui.available_height() - if line.is_some() { 30.0 } else { 0.0 };
                        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), h.max(200.0)), Sense::hover());
                        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                        acts = match device {
                            Skin::Cd => skins::cd::draw(&mut child, &np),
                            Skin::Mp3 => skins::mp3::draw(&mut child, &np),
                            Skin::Vinyl => skins::vinyl::draw(&mut child, &np),
                            _ => skins::cassette::draw(&mut child, &np),
                        };
                        if let Some(l) = line {
                            ui.vertical_centered(|ui| ui.label(RichText::new(l).font(bold(18.0)).color(TEAL)));
                        }
                    });
                });
            }
        }
        for a in acts {
            self.act(a, ctx);
        }
    }

    /// Compact always-on-top player: cover, title, seek bar and transport in one strip.
    fn mini_view(&mut self, ctx: &egui::Context) {
        let mut acts = Vec::new();
        let mut restore = false;
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(PURPLE).stroke(Stroke::new(2.0f32, YELLOW)).inner_margin(4))
            .show(ctx, |ui| {
                // Title strip: drag to move the window, double-click for the full player.
                let (bar, bar_resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::click_and_drag());
                if bar_resp.drag_started() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                restore |= bar_resp.double_clicked();
                {
                    let p = ui.painter();
                    p.rect_filled(bar, 0.0, PURPLE);
                    p.rect_stroke(bar, 0.0, Stroke::new(2.0f32, YELLOW), StrokeKind::Inside);
                    p.text(bar.left_center() + Vec2::new(8.0, 0.0), Align2::LEFT_CENTER, "JAMP", bold(16.0), YELLOW);
                    p.text(bar.left_center() + Vec2::new(58.0, 1.0), Align2::LEFT_CENTER, "mini", pixel(12.0), DIM);
                }
                // close, restore, pin (right to left)
                for (i, tip) in ["Close", "Full player (Ctrl+M)", "Keep on top"].into_iter().enumerate() {
                    let r = Rect::from_center_size(Pos2::new(bar.right() - 14.0 - i as f32 * 20.0, bar.center().y), Vec2::splat(16.0));
                    let resp = ui.interact(r, ui.id().with(("mini-btn", i)), Sense::click()).on_hover_text(tip);
                    let p = ui.painter();
                    let fg = if resp.hovered() { TEAL } else { YELLOW };
                    p.rect_filled(r, 1.0, if resp.hovered() { INDIGO } else { INK });
                    p.rect_stroke(r, 1.0, Stroke::new(1.0f32, fg), StrokeKind::Inside);
                    let c = r.center();
                    match i {
                        0 => {
                            for d in [Vec2::new(4.0, 4.0), Vec2::new(4.0, -4.0)] {
                                p.line_segment([c - d, c + d], Stroke::new(1.5f32, fg));
                            }
                        }
                        1 => {
                            p.rect_stroke(Rect::from_center_size(c, Vec2::new(9.0, 7.0)), 0.0, Stroke::new(1.5f32, fg), StrokeKind::Middle);
                        }
                        _ => {
                            p.circle_filled(c, 3.5, if self.mini_on_top { MAGENTA } else { Color32::from_gray(60) });
                        }
                    }
                    if resp.clicked() {
                        match i {
                            0 => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                            1 => restore = true,
                            _ => {
                                self.mini_on_top = !self.mini_on_top;
                                let level = if self.mini_on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
                                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
                            }
                        }
                    }
                }
                ui.add_space(3.0);

                egui::Frame::new().fill(INK).stroke(Stroke::new(2.0f32, YELLOW)).inner_margin(6).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    let np = self.now_playing();
                    ui.horizontal_top(|ui| {
                        let (art, _) = ui.allocate_exact_size(Vec2::splat(84.0), Sense::hover());
                        skins::cover_or_placeholder(ui.painter(), art, np.cover);
                        ui.painter().rect_stroke(art, 0.0, Stroke::new(1.0f32, YELLOW), StrokeKind::Outside);
                        glow_rect(ui.painter(), art, 0.0, TEAL, 4.0);
                        ui.add_space(4.0);
                        ui.vertical(|ui| {
                            let w = ui.available_width();
                            let (t, _) = ui.allocate_exact_size(Vec2::new(w, 20.0), Sense::hover());
                            skins::marquee(ui.painter(), t, &np.title(), bold(16.0), YELLOW, np.time);
                            let (a, _) = ui.allocate_exact_size(Vec2::new(w, 16.0), Sense::hover());
                            skins::marquee(ui.painter(), a, &np.artist(), pixel(14.0), TEAL, np.time);

                            // seek rail with the time beside it
                            let (row, _) = ui.allocate_exact_size(Vec2::new(w, 16.0), Sense::hover());
                            let time = format!("{} / {}", fmt_time(np.pos), fmt_time(np.dur));
                            let seek = match self.current_wave() {
                                Some(wave) => {
                                    let area = Rect::from_min_max(Pos2::new(row.left() + 2.0, row.top()), Pos2::new(row.right() - 86.0, row.bottom()));
                                    skins::waveform_rail(ui, area, wave, np.progress(), YELLOW, INDIGO, WHITE)
                                }
                                None => {
                                    let rail = Rect::from_min_max(
                                        Pos2::new(row.left() + 2.0, row.center().y - 3.0),
                                        Pos2::new(row.right() - 86.0, row.center().y + 3.0),
                                    );
                                    skins::seek_rail(ui, rail, np.progress(), INDIGO, YELLOW, WHITE)
                                }
                            };
                            if let Some(f) = seek {
                                acts.push(Action::Seek(f as f64 * np.dur));
                            }
                            ui.painter().text(row.right_center(), Align2::RIGHT_CENTER, time, pixel(12.0), TEAL);

                            ui.add_space(2.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                let size = Vec2::new(26.0, 22.0);
                                let play = if np.playing { Icon::Pause } else { Icon::Play };
                                for (icon, act, lit) in [
                                    (Icon::Prev, Action::Prev, false),
                                    (play, Action::Toggle, false),
                                    (Icon::Next, Action::Next, false),
                                    (Icon::Shuffle, Action::Shuffle, np.shuffle),
                                    (if np.repeat == Repeat::One { Icon::RepeatOne } else { Icon::Repeat }, Action::Repeat, np.repeat != Repeat::Off),
                                ] {
                                    if skins::icon_button(ui, size, icon, lit).clicked() {
                                        acts.push(act);
                                    }
                                }
                                let (vr, _) = ui.allocate_exact_size(Vec2::new(ui.available_width() - 2.0, 22.0), Sense::hover());
                                let vr = Rect::from_center_size(vr.center(), Vec2::new(vr.width() - 6.0, 5.0));
                                if let Some(v) = skins::seek_rail(ui, vr, np.volume, INDIGO, TEAL, WHITE) {
                                    acts.push(Action::Volume(v));
                                }
                            });
                        });
                    });
                    ui.add_space(4.0);
                    let (sp, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 10.0), Sense::hover());
                    skins::spectrum_bars(ui.painter(), sp, np.bars, np.peaks, 64, INDIGO, TEAL, MAGENTA);
                });
            });
        for a in acts {
            self.act(a, ctx);
        }
        if restore {
            self.exit_mini(ctx);
        }
    }

    /// Full-screen visualizer; the overlay fades after 3 s without mouse movement.
    fn visualizer_view(&mut self, ctx: &egui::Context) {
        use crate::visualizer::{self as viz, Click};
        let now = self.time();
        let (moved, double) = ctx.input(|i| {
            (i.pointer.delta() != Vec2::ZERO || i.pointer.any_down(), i.pointer.button_double_clicked(egui::PointerButton::Primary))
        });
        if moved || self.viz_last_move == 0.0 {
            self.viz_last_move = now;
        }
        // Screenshots keep the overlay (nobody moves the mouse during a capture).
        let overlay = if self.screenshot.is_some() { 1.0 } else { (1.0 - ((now - self.viz_last_move - 3.0) / 0.5) as f32).clamp(0.0, 1.0) };
        if overlay <= 0.0 {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }
        let mut clicks = Vec::new();
        egui::CentralPanel::default().frame(egui::Frame::new()).show(ctx, |ui| {
            let np = self.now_playing();
            let frame = viz::Frame {
                mode: self.viz_mode,
                bars: &self.viz.big_bars,
                peaks: &self.viz.big_peaks,
                wave: &self.viz.big_wave,
                np: &np,
                overlay,
            };
            clicks = viz::draw(ui, &frame);
        });
        let dur = self.duration();
        for c in clicks {
            match c {
                Click::Mode(m) => self.viz_mode = m,
                Click::Exit => self.exit_visualizer(ctx),
                Click::Seek(f) => self.act(Action::Seek(f as f64 * dur), ctx),
            }
        }
        if double {
            self.exit_visualizer(ctx);
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(100)); // keep fading when idle
    }

    fn toggle_visualizer(&mut self, ctx: &egui::Context) {
        if self.visualizer {
            self.exit_visualizer(ctx);
        } else {
            self.enter_visualizer(ctx);
        }
    }

    fn enter_visualizer(&mut self, ctx: &egui::Context) {
        if self.visualizer {
            return;
        }
        self.exit_mini(ctx);
        self.visualizer = true;
        self.viz_last_move = 0.0;
        // Screenshot runs stay in their window so the README images keep their size.
        if self.screenshot.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
        }
    }

    fn exit_visualizer(&mut self, ctx: &egui::Context) {
        if !self.visualizer {
            return;
        }
        self.visualizer = false;
        if self.screenshot.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
    }

    fn toggle_mini(&mut self, ctx: &egui::Context) {
        if self.mini {
            self.exit_mini(ctx);
        } else {
            self.enter_mini(ctx);
        }
    }

    fn enter_mini(&mut self, ctx: &egui::Context) {
        if self.mini {
            return;
        }
        use egui::ViewportCommand as V;
        self.mini = true;
        self.show_settings = false;
        self.show_eq = false;
        if self.maximized {
            ctx.send_viewport_cmd(V::Maximized(false));
        }
        ctx.send_viewport_cmd(V::Decorations(false));
        ctx.send_viewport_cmd(V::Resizable(false));
        ctx.send_viewport_cmd(V::MinInnerSize(MINI_SIZE));
        ctx.send_viewport_cmd(V::InnerSize(MINI_SIZE));
        if self.mini_on_top {
            ctx.send_viewport_cmd(V::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        }
    }

    /// Back to the full player at its previous size (or maximized, if it was).
    fn exit_mini(&mut self, ctx: &egui::Context) {
        if !self.mini {
            return;
        }
        use egui::ViewportCommand as V;
        self.mini = false;
        ctx.send_viewport_cmd(V::WindowLevel(egui::WindowLevel::Normal));
        ctx.send_viewport_cmd(V::Decorations(true));
        ctx.send_viewport_cmd(V::Resizable(true));
        ctx.send_viewport_cmd(V::MinInnerSize(Vec2::new(860.0, 560.0)));
        ctx.send_viewport_cmd(V::InnerSize(self.window_size.unwrap_or(Vec2::new(1200.0, 760.0))));
        if self.maximized {
            ctx.send_viewport_cmd(V::Maximized(true));
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        egui::Window::new(RichText::new("Settings").font(bold(18.0)))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(400.0)
            .pivot(Align2::CENTER_CENTER)
            .default_pos(ctx.screen_rect().center())
            .show(ctx, |ui| {
                let heading = |ui: &mut Ui, text: &str| {
                    ui.add_space(6.0);
                    ui.label(RichText::new(text).font(bold(16.0)).color(TEAL));
                    ui.separator();
                };

                heading(ui, "Look");
                if ui.checkbox(&mut self.glow, "Neon glow (HDR-style bloom)").changed() {
                    set_glow(self.glow);
                }
                ui.checkbox(&mut self.show_waveform, "Waveform seek bar");

                heading(ui, "Output");
                let mut choice = self.output_device.clone();
                // Screenshots are for the README: keep this machine's device names out of them.
                let private = self.screenshot.is_some();
                let default_label = match &self.default_device {
                    Some(d) if !private => format!("System default ({d})"),
                    _ => "System default".into(),
                };
                egui::ComboBox::from_id_salt("output-device")
                    .width(320.0)
                    .selected_text(match &choice {
                        Some(n) if !self.output_devices.contains(n) => format!("{n} (not connected)"),
                        Some(n) => n.clone(),
                        None => default_label.clone(),
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut choice, None, default_label.as_str());
                        for name in &self.output_devices {
                            ui.selectable_value(&mut choice, Some(name.clone()), name.as_str());
                        }
                        // a saved device that's unplugged stays selectable
                        if let Some(missing) = self.output_device.clone().filter(|n| !self.output_devices.contains(n)) {
                            ui.selectable_value(&mut choice, Some(missing.clone()), format!("{missing} (not connected)"));
                        }
                    });
                if choice != self.output_device {
                    self.output_device = choice;
                    self.output_fallback = false;
                    self.sync_output();
                }
                if !private {
                    ui.label(RichText::new(format!("Playing on: {}", self.player.device_name().unwrap_or("no device"))).small().color(DIM));
                }

                heading(ui, "ReplayGain");
                let before = self.replaygain.clone();
                let rg = &mut self.replaygain;
                ui.horizontal(|ui| {
                    ui.radio_value(&mut rg.mode, RgMode::Off, "Off");
                    ui.radio_value(&mut rg.mode, RgMode::Track, "Track")
                        .on_hover_text("Every song at the same loudness.");
                    ui.radio_value(&mut rg.mode, RgMode::Album, "Album")
                        .on_hover_text("Albums keep their own dynamics: quiet tracks stay quieter.");
                });
                ui.add_enabled_ui(rg.mode != RgMode::Off, |ui| {
                    ui.add(egui::Slider::new(&mut rg.preamp_db, -15.0..=15.0).step_by(0.5).suffix(" dB").text("Preamp"));
                    ui.add(egui::Slider::new(&mut rg.untagged_db, -15.0..=15.0).step_by(0.5).suffix(" dB").text("Files without tags"));
                    ui.checkbox(&mut rg.prevent_clipping, "Prevent clipping (uses the stored peak)");
                    ui.checkbox(&mut rg.scan, "Scan files without tags")
                        .on_hover_text("Measures their loudness (EBU R128) in the background, as a ReplayGain tagger would. Results are cached; your files aren't changed.");
                });
                let now = match self.current.and_then(|i| self.playlist.get(i).map(|p| (p, self.library.get(p)))) {
                    Some((path, meta)) => {
                        let info = self.rg_info(path, meta);
                        let tagged = meta.is_some_and(|m| m.replaygain.track_gain.is_some() || m.replaygain.album_gain.is_some());
                        let from = match self.scanned.get(path) {
                            _ if tagged => String::new(),
                            Some(Some(l)) if self.replaygain.scan => format!(" · scanned: {:.1} LUFS", l.lufs),
                            None if self.replaygain.scan && self.replaygain.mode != RgMode::Off => " · scanning…".into(),
                            _ => String::new(),
                        };
                        if self.replaygain.mode == RgMode::Off {
                            format!("Off · this track has {}", rg_summary(&info))
                        } else {
                            format!("This track: {:+.1} dB ({}){from}", replaygain::gain_db(&info, &self.replaygain), rg_summary(&info))
                        }
                    }
                    None => "Nothing playing".into(),
                };
                ui.label(RichText::new(now).small().color(DIM));
                if self.replaygain.scan && self.replaygain.mode != RgMode::Off {
                    ui.horizontal(|ui| {
                        let left = self.loudness.pending();
                        if left > 0 {
                            ui.label(RichText::new(format!("Scanning… {left} left")).small().color(TEAL));
                            if ui.small_button("Stop").clicked() {
                                self.loudness.clear();
                            }
                        } else {
                            let todo: Vec<PathBuf> = self.playlist.iter().filter(|p| self.needs_scan(p)).cloned().collect::<HashSet<_>>().into_iter().collect();
                            let label = if todo.is_empty() { "Every track has ReplayGain".to_string() } else { format!("Scan the playlist ({} without tags)", todo.len()) };
                            if ui.add_enabled(!todo.is_empty(), egui::Button::new(label).small()).clicked() {
                                let mut todo = todo;
                                todo.sort(); // folder by folder, so albums finish together
                                for p in todo {
                                    self.loudness.request(p, false, ui.ctx());
                                }
                            }
                        }
                    });
                }
                if self.replaygain != before {
                    if let Some(i) = self.current {
                        let g = self.rg_gain(i);
                        self.player.set_gain(g);
                        self.request_scans(i, ui.ctx());
                    }
                    self.replan();
                }

                heading(ui, "Lyrics & covers");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.desk.on, "Desktop lyrics")
                        .on_hover_text("The current line floats above your other windows, karaoke style (Ctrl+L).");
                    ui.add_enabled_ui(self.desk.on, |ui| {
                        ui.checkbox(&mut self.desk.locked, "Locked")
                            .on_hover_text("Clicks go through to the windows underneath. Unlock to move it.");
                        ui.add(egui::Slider::new(&mut self.desk.size, crate::desklyrics::MIN_SIZE..=crate::desklyrics::MAX_SIZE).step_by(2.0).text("size"));
                    });
                });
                ui.checkbox(&mut self.online, "Look up missing lyrics and covers online")
                    .on_hover_text("Only when the file has none embedded and there's no .lrc / cover.jpg beside it.");
                ui.horizontal(|ui| {
                    if ui.button("Clear cache").clicked() {
                        online::clear_cache();
                        self.set_status("Cache cleared");
                    }
                    if ui.button("Re-fetch current track").clicked() {
                        if let Some(m) = self.current.and_then(|i| self.meta_of(i)).cloned() {
                            online::forget(&m);
                        }
                        if let Some(c) = self.current {
                            let paused = self.player.is_paused();
                            let pos = self.player.position();
                            self.load_index(c, paused, ctx);
                            self.player.seek(pos);
                        }
                    }
                });

                heading(ui, "Discord");
                let mut changed = ui.checkbox(&mut self.discord, "Show what I'm playing on Discord").changed();
                ui.horizontal(|ui| {
                    ui.label("Application ID");
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.discord_client_id)
                            .hint_text("e.g. 1234567890123456789")
                            .desired_width(200.0),
                    );
                    if r.changed() {
                        self.discord_client_id.retain(|c| c.is_ascii_digit());
                        changed = true;
                    }
                });
                if changed {
                    self.last_presence = None;
                    self.presence.configure(self.discord, &self.discord_client_id);
                }
                ui.label(RichText::new(self.presence.status()).small().color(if self.discord { YELLOW } else { DIM }));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.label(RichText::new("Create an application at ").small().color(DIM));
                    ui.hyperlink_to(RichText::new("discord.com/developers").small(), "https://discord.com/developers/applications");
                    ui.label(RichText::new(" and paste its Application ID. The Discord desktop app must be running.").small().color(DIM));
                });

                heading(ui, "Playlist");
                if ui.button("Clear playlist").clicked() {
                    self.clear();
                }
                let ff = if audio::ffmpeg_available() { "ffmpeg: found (extra formats on)" } else { "ffmpeg: not found (native formats only)" };
                ui.label(RichText::new(ff).small().color(DIM));
            });
        self.show_settings = open;
    }

    /// Pushes "now playing" to Discord, but only when something visible changed: the start
    /// time is recomputed every frame and wobbles slightly, which must not count as an update.
    fn sync_presence(&mut self) {
        if !self.discord {
            return;
        }
        let activity = self.current.filter(|_| self.player.is_loaded()).and_then(|i| self.meta_of(i)).map(|m| {
            let paused = self.player.is_paused();
            let dur_ms = (m.duration.unwrap_or(0.0) * 1000.0) as u64;
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let start = now_ms.saturating_sub((self.player.position() * 1000.0) as u64);
            discord::Activity {
                title: m.title.clone(),
                artist: m.artist.clone(),
                album: m.album.clone(),
                cover_url: self.cover_url.clone(),
                span: (!paused && dur_ms > 0).then_some((start, start + dur_ms)),
                paused,
            }
        });
        let same = match (&activity, &self.last_presence) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                let spans_close = match (a.span, b.span) {
                    (Some((x, _)), Some((y, _))) => x.abs_diff(y) < 2000,
                    (None, None) => true,
                    _ => false,
                };
                spans_close
                    && a.title == b.title
                    && a.artist == b.artist
                    && a.album == b.album
                    && a.cover_url == b.cover_url
                    && a.paused == b.paused
            }
            _ => false,
        };
        if !same {
            self.presence.set(activity.clone());
            self.last_presence = activity;
        }
    }

    fn taskbar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let mut acts = Vec::new();
        let mut sleep_choice = None;
        let np = self.now_playing();
        ui.horizontal_centered(|ui| {
            let s = Vec2::new(30.0, 26.0);
            for (icon, a) in [(Icon::Prev, Action::Prev), (if np.playing { Icon::Pause } else { Icon::Play }, Action::Toggle), (Icon::Stop, Action::Stop), (Icon::Next, Action::Next)] {
                if skins::icon_button(ui, s, icon, false).clicked() {
                    acts.push(a);
                }
            }
            if skins::icon_button(ui, s, Icon::Shuffle, np.shuffle).on_hover_text("Shuffle").clicked() {
                acts.push(Action::Shuffle);
            }
            let rep = if np.repeat == Repeat::One { Icon::RepeatOne } else { Icon::Repeat };
            if skins::icon_button(ui, s, rep, np.repeat != Repeat::Off).on_hover_text(format!("Repeat: {:?}", np.repeat)).clicked() {
                acts.push(Action::Repeat);
            }
            // sleep timer
            let (label, lit) = match self.sleep {
                Sleep::Off => ("Zz".to_string(), false),
                Sleep::At(d) => (format!("Zz {}", fmt_time((d - np.time).max(0.0))), true),
                Sleep::EndOfTrack => ("Zz end".to_string(), true),
            };
            ui.menu_button(RichText::new(label).color(if lit { MAGENTA } else { YELLOW }), |ui| {
                ui.label(RichText::new("Sleep timer").small().color(DIM));
                for minutes in [15.0, 30.0, 45.0, 60.0, 90.0, 120.0] {
                    if ui.button(format!("{minutes} minutes")).clicked() {
                        sleep_choice = Some(Sleep::At(np.time + minutes * 60.0));
                        ui.close_menu();
                    }
                }
                if ui.button("End of this track").clicked() {
                    sleep_choice = Some(Sleep::EndOfTrack);
                    ui.close_menu();
                }
                if lit && ui.button("Turn off").clicked() {
                    sleep_choice = Some(Sleep::Off);
                    ui.close_menu();
                }
            })
            .response
            .on_hover_text("Sleep timer");
            vline(ui);

            let time = format!("{} / {}", fmt_time(np.pos), fmt_time(np.dur));
            let tg = ui.painter().layout_no_wrap(time.clone(), pixel(16.0), INK);
            let right_w = 140.0 + 120.0 + tg.size().x + 40.0;
            let w = (ui.available_width() - right_w).max(120.0);
            let (rail, _) = ui.allocate_exact_size(Vec2::new(w, 26.0), Sense::hover());
            let seek = match self.current_wave() {
                Some(wave) => {
                    let r = rail.shrink2(Vec2::new(0.0, 1.0));
                    ui.painter().rect_filled(r, 3.0, INK);
                    skins::waveform_rail(ui, r.shrink2(Vec2::new(4.0, 2.0)), wave, np.progress(), YELLOW, Color32::from_rgb(0x4a, 0x3c, 0x7a), WHITE)
                }
                None => {
                    let r = Rect::from_center_size(rail.center(), Vec2::new(rail.width(), 8.0));
                    ui.painter().rect_filled(r.expand(2.0), 2.0, INK);
                    skins::seek_rail(ui, r, np.progress(), INK, YELLOW, WHITE)
                }
            };
            if let Some(f) = seek {
                acts.push(Action::Seek(f as f64 * np.dur));
            }
            ui.label(RichText::new(time).color(INK));
            vline(ui);
            let (vr, _) = ui.allocate_exact_size(Vec2::new(90.0, 26.0), Sense::hover());
            let vr = Rect::from_center_size(vr.center(), Vec2::new(vr.width(), 6.0));
            ui.painter().rect_filled(vr.expand(2.0), 2.0, INK);
            if let Some(v) = skins::seek_rail(ui, vr, np.volume, INK, TEAL, WHITE) {
                acts.push(Action::Volume(v));
            }
            ui.label(RichText::new(format!("{:>3}%", (np.volume * 100.0).round())).color(INK));

            // "site-date" box on the far right
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let total: f64 = self.playlist.iter().filter_map(|p| self.library.get(p)?.duration).sum();
                let text = if self.scanning > 0 {
                    format!("Scanning… {} found", self.scan_found)
                } else {
                    format!("{} tracks · {}", self.playlist.len(), fmt_time(total))
                };
                egui::Frame::new().fill(INK).stroke(Stroke::new(2.0f32, YELLOW)).inner_margin(egui::Margin::symmetric(6, 2)).show(ui, |ui| {
                    ui.label(RichText::new(text).color(YELLOW));
                });
            });
        });
        if let Some(s) = sleep_choice {
            self.set_sleep(s);
        }
        // vol/seek use the live value while dragging; re-apply volume continuously
        for a in acts {
            self.act(a, ctx);
        }
    }

    fn playlist_view(&mut self, ui: &mut Ui, ctx: &egui::Context, compact: bool) {
        ui.horizontal(|ui| {
            let r = ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Search…").desired_width(ui.available_width() - 196.0));
            if r.changed() {
                self.filter_dirty = true;
            }
            let mut file_action = None;
            ui.menu_button("File", |ui| {
                if ui.button("Load playlist…").on_hover_text("Replace the playlist with a .m3u / .m3u8 file").clicked() {
                    file_action = Some(true);
                    ui.close_menu();
                }
                if ui.add_enabled(!self.playlist.is_empty(), egui::Button::new("Save playlist as…")).clicked() {
                    file_action = Some(false);
                    ui.close_menu();
                }
            });
            match file_action {
                Some(true) => self.load_playlist(),
                Some(false) => self.save_playlist(),
                None => {}
            }
            if ui.button("+ Add").clicked() {
                self.open_files();
            }
            // Two-step so a stray click can't wipe a big playlist: first click arms it for 3 s.
            let armed_key = ui.id().with("clear-armed-until");
            let now = self.time();
            let armed = ui.ctx().data(|d| d.get_temp::<f64>(armed_key)).is_some_and(|t| now < t);
            let label = if armed { RichText::new("Sure?").color(MAGENTA) } else { RichText::new("Clear") };
            let clear = ui
                .add_enabled(!self.playlist.is_empty(), egui::Button::new(label))
                .on_hover_text("Remove every track from the playlist");
            if clear.clicked() {
                if armed {
                    self.clear();
                    ui.ctx().data_mut(|d| d.remove::<f64>(armed_key));
                } else {
                    ui.ctx().data_mut(|d| d.insert_temp(armed_key, now + 3.0));
                }
            }
            if armed {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
            }
        });
        if self.filter_dirty {
            let q = self.filter.to_lowercase();
            self.filtered = (0..self.playlist.len())
                .filter(|&i| {
                    q.is_empty()
                        || self.meta_of(i).is_some_and(|m| {
                            m.title.to_lowercase().contains(&q) || m.artist.to_lowercase().contains(&q) || m.album.to_lowercase().contains(&q)
                        })
                })
                .collect();
            self.filter_dirty = false;
        }

        if self.playlist.is_empty() {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("Drop music files or folders here").color(TEAL));
                ui.label(RichText::new("or use Open files / Add folder").small().color(DIM));
            });
            return;
        }

        let width = ui.available_width();
        let cols: &[(&str, f32, SortKey)] = if compact {
            &[("#", 0.1, SortKey::Path), ("Title", 0.72, SortKey::Artist), ("Time", 0.18, SortKey::Duration)]
        } else {
            &[
                ("#", 0.06, SortKey::Path),
                ("Title", 0.34, SortKey::Title),
                ("Artist", 0.24, SortKey::Artist),
                ("Album", 0.26, SortKey::Album),
                ("Codec", 0.1, SortKey::Duration),
            ]
        };
        let (hdr, _) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::hover());
        ui.painter().rect_filled(hdr, 0.0, PURPLE);
        let mut x = hdr.left();
        let mut sort_click = None;
        for (name, frac, key) in cols {
            let cell = Rect::from_min_size(Pos2::new(x, hdr.top()), Vec2::new(frac * width, ROW_H));
            let r = ui.interact(cell, ui.id().with(("sort", *name)), Sense::click()).on_hover_text("Sort (click again to reverse)");
            let arrow = match self.sort {
                Some((k, asc)) if k == *key => if asc { " ▲" } else { " ▼" },
                _ => "",
            };
            let col = if r.hovered() { TEAL } else { YELLOW };
            ui.painter().text(Pos2::new(x + 4.0, hdr.center().y), Align2::LEFT_CENTER, format!("{name}{arrow}"), bold(14.0), col);
            if r.clicked() {
                sort_click = Some(*key);
            }
            x += frac * width;
        }
        if let Some(key) = sort_click {
            self.sort_by(key);
        }
        // Dragging rows only makes sense on the whole list, not a search result.
        let can_drag = self.filter.is_empty();

        let rows = self.filtered.clone();
        let mut sa = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if self.scroll_to_current {
            if let Some(pos) = self.current.and_then(|c| rows.iter().position(|r| *r == c)) {
                let spacing = ui.spacing().item_spacing.y;
                sa = sa.vertical_scroll_offset((pos as f32 * (ROW_H + spacing) - 80.0).max(0.0));
            }
            self.scroll_to_current = false;
        }
        let mut acts = Vec::new();
        let mut remove = None;
        let mut queue_edit: Option<QueueEdit> = None;
        let dragging = self.drag_row.is_some();
        let pointer = ui.input(|i| i.pointer.interact_pos());
        if dragging {
            self.drop_slot = None; // set again below only while the pointer is over a row
        }
        sa.show_rows(ui, ROW_H, rows.len(), |ui, range| {
            for vis in range {
                let idx = rows[vis];
                let sense = if can_drag { Sense::click_and_drag() } else { Sense::click() };
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), sense);
                if can_drag && resp.drag_started() {
                    self.drag_row = Some(idx);
                }
                // While dragging, the gap under the pointer is where the row will land.
                if dragging {
                    if let Some(pos) = pointer.filter(|p| rect.contains(*p)) {
                        let slot = if pos.y < rect.center().y { vis } else { vis + 1 };
                        self.drop_slot = Some(slot);
                    }
                }
                let p = ui.painter();
                let playing = self.current == Some(idx);
                let bg = if self.selected == Some(idx) {
                    INDIGO
                } else if resp.hovered() {
                    Color32::from_rgb(0x2a, 0x22, 0x50)
                } else if vis % 2 == 1 {
                    Color32::from_rgb(0x22, 0x20, 0x3a)
                } else {
                    Color32::TRANSPARENT
                };
                p.rect_filled(rect, 0.0, bg);
                if playing {
                    p.rect_stroke(rect.shrink(0.5), 0.0, Stroke::new(1.0f32, MAGENTA), StrokeKind::Inside);
                    glow_rect(p, rect, 0.0, MAGENTA, 4.0);
                }
                if self.drag_row == Some(idx) {
                    p.rect_filled(rect, 0.0, Color32::from_black_alpha(120)); // the row being moved
                }
                if dragging && self.drop_slot == Some(vis) {
                    p.line_segment([rect.left_top(), rect.right_top()], Stroke::new(3.0f32, MAGENTA));
                }
                if dragging && self.drop_slot == Some(vis + 1) && vis + 1 == rows.len() {
                    p.line_segment([rect.left_bottom(), rect.right_bottom()], Stroke::new(3.0f32, MAGENTA));
                }
                let fg = if playing { MAGENTA } else { YELLOW };
                let m = self.meta_of(idx).cloned().unwrap_or_default();
                let queued = self.queue.iter().position(|&q| q == idx);
                let num = match queued {
                    Some(k) => format!("+{}", k + 1),
                    None => (idx + 1).to_string(),
                };
                let time = m.duration.map(fmt_time).unwrap_or_default();
                let cells: Vec<String> = if compact {
                    vec![num, m.display_title(), time]
                } else {
                    vec![num, m.title.clone(), m.artist.clone(), m.album.clone(), format!("{} {}", m.codec, time)]
                };
                let mut x = rect.left();
                for (i, ((_, frac, _), text)) in cols.iter().zip(cells).enumerate() {
                    let cw = frac * width;
                    let cell = Rect::from_min_size(Pos2::new(x + 4.0, rect.top()), Vec2::new(cw - 8.0, ROW_H));
                    if i == 0 && playing {
                        skins::paint_icon(p, Rect::from_center_size(cell.left_center() + Vec2::new(6.0, 0.0), Vec2::splat(14.0)), if self.player.is_playing() { Icon::Play } else { Icon::Pause }, MAGENTA);
                    } else {
                        let col = if i == 0 && queued.is_some() {
                            MAGENTA
                        } else if i >= 2 && !playing {
                            TEAL.gamma_multiply(0.9)
                        } else {
                            fg
                        };
                        let align = if compact && i == 2 { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER };
                        let at = if align == Align2::RIGHT_CENTER { cell.right_center() } else { cell.left_center() };
                        p.with_clip_rect(cell).text(at, align, visual(&text), pixel(16.0), col);
                    }
                    x += cw;
                }
                if resp.clicked() {
                    self.selected = Some(idx);
                }
                if resp.double_clicked() {
                    acts.push(Action::PlayIndex(idx));
                }
                resp.context_menu(|ui| {
                    if ui.button("Play").clicked() {
                        acts.push(Action::PlayIndex(idx));
                        ui.close_menu();
                    }
                    if ui.button("Play next").clicked() {
                        queue_edit = Some(QueueEdit::Next(idx));
                        ui.close_menu();
                    }
                    if ui.button("Add to queue").clicked() {
                        queue_edit = Some(QueueEdit::Add(idx));
                        ui.close_menu();
                    }
                    if queued.is_some() && ui.button("Remove from queue").clicked() {
                        queue_edit = Some(QueueEdit::Remove(idx));
                        ui.close_menu();
                    }
                    if !self.queue.is_empty() && ui.button("Clear queue").clicked() {
                        queue_edit = Some(QueueEdit::Clear);
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("Remove").clicked() {
                        remove = Some(idx);
                        ui.close_menu();
                    }
                    if ui.button("Show in folder").clicked() {
                        if let Some(dir) = self.playlist[idx].parent() {
                            let _ = open_in_file_manager(dir);
                        }
                        ui.close_menu();
                    }
                });
            }
        });
        // Drop: released the dragged row over the list (anywhere else cancels the move).
        if let Some(from) = self.drag_row {
            if !ui.input(|i| i.pointer.primary_down()) {
                if let Some(slot) = self.drop_slot.take() {
                    self.move_track(from, slot);
                }
                self.drag_row = None;
            } else {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            }
        }
        if let Some(edit) = queue_edit {
            match edit {
                QueueEdit::Next(i) => {
                    self.queue.retain(|&q| q != i);
                    self.queue.insert(0, i);
                }
                QueueEdit::Add(i) => {
                    if !self.queue.contains(&i) {
                        self.queue.push(i);
                    }
                }
                QueueEdit::Remove(i) => self.queue.retain(|&q| q != i),
                QueueEdit::Clear => self.queue.clear(),
            }
            self.replan();
        }
        if let Some(r) = remove {
            self.remove(r);
        }
        for a in acts {
            self.act(a, ctx);
        }
    }

    fn lyrics_view(&mut self, ui: &mut Ui) {
        let pos = self.player.position() + self.lyrics_shift;
        let mut new_shift = None;
        match &self.lyrics {
            None => {
                ui.add_space(8.0);
                ui.vertical_centered(|ui| {
                    let msg = if self.extras_loading {
                        "Looking for lyrics…"
                    } else if self.current.is_none() {
                        "Nothing playing"
                    } else if self.online {
                        "No lyrics found"
                    } else {
                        "No embedded lyrics (online lookup is off)"
                    };
                    ui.label(RichText::new(msg).color(DIM));
                });
            }
            Some((lyr, origin)) => {
                let src = match origin {
                    Origin::Online => "LRCLIB",
                    o => o.label(),
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{} · {}", if lyr.synced { "synced" } else { "plain" }, src)).small().color(DIM));
                    desktop_toggle(ui, &mut self.desk);
                });
                if lyr.synced {
                    let mut shift = self.lyrics_shift;
                    ui.horizontal(|ui| {
                        if ui.small_button("◀ Earlier").on_hover_text("Lyrics are behind the singing").clicked() {
                            shift += LYRICS_STEP;
                        }
                        let label = if shift.abs() < 1e-9 {
                            "in sync".to_string()
                        } else if shift > 0.0 {
                            format!("{shift:.2} s earlier")
                        } else {
                            format!("{:.2} s later", -shift)
                        };
                        ui.label(RichText::new(label).small().color(if shift == 0.0 { DIM } else { TEAL }));
                        if ui.small_button("Later ▶").on_hover_text("Lyrics are ahead of the singing").clicked() {
                            shift -= LYRICS_STEP;
                        }
                        if shift != 0.0 && ui.small_button("Reset").clicked() {
                            shift = 0.0;
                        }
                    });
                    if shift != self.lyrics_shift {
                        new_shift = Some(shift);
                    }
                }
                ui.separator();
                let cur = lyr.current_line(pos);
                let changed = cur != self.last_lyric_line;
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        for (i, (_, line)) in lyr.lines.iter().enumerate() {
                            let text = if line.is_empty() { "~".to_string() } else { visual(line).into_owned() };
                            let rt = if Some(i) == cur {
                                RichText::new(text).font(bold(18.0)).color(TEAL)
                            } else if lyr.synced && cur.is_some_and(|c| i < c) {
                                RichText::new(text).color(DIM)
                            } else {
                                RichText::new(text).color(YELLOW)
                            };
                            let r = ui.add(egui::Label::new(rt).wrap());
                            if Some(i) == cur && changed {
                                r.scroll_to_me(Some(egui::Align::Center));
                            }
                        }
                        ui.add_space(40.0);
                    });
                });
                self.last_lyric_line = cur;
            }
        }
        if let Some(shift) = new_shift {
            self.set_lyrics_shift(shift);
        }
    }

    /// What the desktop lyrics window shows: the current line and the next.
    fn desktop_content(&self) -> crate::desklyrics::Content {
        use crate::desklyrics::Content;
        let title = self.current.and_then(|i| self.meta_of(i)).map(|m| format!("♪ {}", m.display_title()));
        let idle = Content {
            line: title.clone().or_else(|| (!self.desk.locked).then(|| "JAMP desktop lyrics".to_string())),
            next: None,
            progress: None,
            placeholder: true,
        };
        let Some((lyr, _)) = self.lyrics.as_ref().filter(|(l, _)| l.synced && self.current.is_some()) else { return idle };
        let pos = self.player.position() + self.lyrics_shift;
        let text = |i: usize| lyr.lines.get(i).map(|(_, l)| l.trim().to_string()).filter(|l| !l.is_empty());
        match lyr.current_line(pos) {
            None => Content { next: lyr.lines.iter().position(|(_, l)| !l.trim().is_empty()).and_then(text), ..idle },
            Some(i) => {
                let start = lyr.lines[i].0.unwrap_or(pos);
                let end = lyr.lines.get(i + 1).and_then(|(t, _)| *t).unwrap_or(start + 4.0);
                let progress = ((pos - start) / (end - start).max(0.1)).clamp(0.0, 1.0) as f32;
                Content {
                    line: Some(text(i).unwrap_or_else(|| "♪".into())),
                    next: (i + 1..lyr.lines.len()).find_map(text),
                    progress: Some(progress),
                    placeholder: false,
                }
            }
        }
    }

    fn desktop_lyrics(&mut self, ctx: &egui::Context) {
        if !self.desk.on {
            self.desk_win.closed();
            return;
        }
        if self.screenshot.is_some() {
            return; // captured separately, without popping a window up over the desktop
        }
        let content = self.desktop_content();
        let ev = self.desk_win.show(ctx, &self.desk, &content);
        if ev.close {
            self.desk.on = false;
            self.desk_win.closed();
        }
        if ev.lock {
            self.desk.locked = true;
            self.set_status("Desktop lyrics locked: unlock them from the Lyrics panel or Settings (Ctrl+L hides them)");
        }
        if let Some(size) = ev.size {
            self.desk.size = size;
        }
        if let Some(pos) = ev.pos {
            self.desk.pos = Some(pos);
        }
    }

    /// Screenshot mode's last shot: the desktop lyrics alone on a see-through background.
    fn paint_desk_shot(&mut self, ctx: &egui::Context) {
        let size = crate::desklyrics::window_size(self.desk.size);
        let content = self.desktop_content();
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, "desk-shot".into()));
        crate::desklyrics::draw_lines(&painter, Rect::from_min_size(Pos2::ZERO, size), self.desk.size, &content, true);
    }

    fn take_screenshots(&mut self, ctx: &egui::Context) {
        let now = self.time();
        let Some(plan) = &mut self.screenshot else { return };
        let mut done_one = None;
        ctx.input(|i| {
            for e in &i.raw.events {
                if let egui::Event::Screenshot { image, .. } = e {
                    done_one = Some(image.clone());
                }
            }
        });
        // egui may run a frame twice with the same input (multi-pass), so the same reply can show
        // up again: only take it while a capture is actually pending.
        if let (Some(img), true, true, true) = (&done_one, plan.waiting, plan.queue.is_empty(), self.desk_shot) {
            let ppp = ctx.pixels_per_point();
            let size = crate::desklyrics::window_size(self.desk.size) * ppp;
            let (w, h) = ((size.x as usize).min(img.width()), (size.y as usize).min(img.height()));
            let rgba: Vec<u8> = (0..h).flat_map(|y| img.as_raw()[y * img.width() * 4..(y * img.width() + w) * 4].to_vec()).collect();
            let path = plan.dir.join("desktop-lyrics.png");
            let _ = image::save_buffer(&path, &rgba, w as u32, h as u32, image::ColorType::Rgba8);
            eprintln!("saved {}", path.display());
            self.desk_shot = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if let (Some(img), true, false) = (done_one, plan.waiting, plan.queue.is_empty()) {
            let skin = plan.queue.remove(0);
            let path = plan.dir.join(format!("{}.png", skin.label().to_lowercase()));
            let _ = std::fs::create_dir_all(&plan.dir);
            let _ = image::save_buffer(&path, img.as_raw(), img.width() as u32, img.height() as u32, image::ColorType::Rgba8);
            eprintln!("saved {}", path.display());
            plan.waiting = false;
            plan.next_at = now + 1.5;
            if let Some(s) = plan.queue.first() {
                self.skin = *s;
            }
            return;
        }
        if plan.queue.is_empty() {
            if !self.desk_shot {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if !plan.waiting && now >= plan.next_at {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
                plan.waiting = true;
            }
            return;
        }
        if !plan.waiting {
            if let Some(s) = plan.queue.first() {
                self.skin = *s;
            }
            if now >= plan.next_at {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
                plan.waiting = true;
            }
        }
    }
}

impl eframe::App for App {
    /// See-through where nothing is drawn: only the desktop lyrics window leaves anything
    /// undrawn (the main window paints its night sky edge to edge).
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.track_window(ctx);
        #[cfg(windows)]
        self.taskbar_buttons(ctx, frame);
        #[cfg(windows)]
        self.media_controls(ctx, frame);
        #[cfg(not(windows))]
        let _ = frame;

        let now = self.time();
        let dt = ((now - self.last_frame) as f32).clamp(0.0, 0.1);
        self.last_frame = now;

        self.pump(ctx);
        self.update_viz(dt);
        self.update_anim(dt);
        self.keyboard(ctx);

        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() {
            let autoplay = self.playlist.is_empty() || !self.player.is_loaded();
            self.add_paths(dropped, autoplay, ctx);
        }

        if self.desk_shot && self.screenshot.as_ref().is_some_and(|p| p.queue.is_empty()) {
            self.paint_desk_shot(ctx);
            self.take_screenshots(ctx);
            ctx.request_repaint();
            return;
        }

        // the whole window is the night sky
        paint_night_sky(&ctx.layer_painter(egui::LayerId::background()), ctx.screen_rect(), now);

        if self.visualizer {
            self.visualizer_view(ctx);
        } else if self.mini {
            self.mini_view(ctx);
        } else {
            self.full_view(ctx);
        }

        if let Some((msg, until)) = &self.status {
            if now < *until {
                egui::Area::new("status".into()).anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -52.0)).show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(RichText::new(msg).color(YELLOW)));
                });
            } else {
                self.status = None;
            }
        }

        if !self.visualizer {
            self.settings_window(ctx);
            self.eq_window(ctx);
        }
        self.desktop_lyrics(ctx);
        self.sync_presence();
        self.take_screenshots(ctx);

        // Smooth animation while something moves; a slow tick for the drifting stars otherwise.
        let a = &self.anim;
        let moving = self.player.is_playing() || a.platter_speed > 0.01 || a.cd_speed > 0.01 || a.tape_speed > 0.01 || (a.arm > 0.0 && a.arm < 1.0) || (a.cd_lid > 0.01 && a.cd_lid < 0.99) || self.viz.peaks.iter().any(|p| *p > 0.0);
        if moving || self.screenshot.is_some() {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(66));
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        if !self.persist {
            return;
        }
        let saved = Saved {
            playlist: self.playlist.clone(),
            current: self.current,
            current_path: self.current.and_then(|i| self.playlist.get(i)).cloned(),
            skin: self.skin,
            volume: self.player.volume(),
            shuffle: self.shuffle,
            repeat: self.repeat,
            online: self.online,
            glow: self.glow,
            waveform: self.show_waveform,
            discord: self.discord,
            discord_client_id: self.discord_client_id.clone(),
            eq: self.eq.clone(),
            hp_profiles: self.hp_profiles.clone(),
            hp_selected: self.hp_selected.clone(),
            hp_enabled: self.hp_enabled,
            crossfeed: self.crossfeed,
            desktop_lyrics: self.desk.clone(),
            replaygain: self.replaygain.clone(),
            mini: self.mini,
            mini_on_top: self.mini_on_top,
            viz_mode: self.viz_mode,
            lyrics_shifts: self.lyrics_shifts.clone(),
            output_device: self.output_device.clone(),
            window_size: self.window_size.map(|s| [s.x, s.y]),
            maximized: self.maximized,
        };
        eframe::set_value(storage, "jamp", &saved);
    }
}

/// Messages from folder scans, tagged with the scan generation they belong to.
enum Scan {
    Batch(u64, Vec<PathBuf>),
    /// Entries in a playlist file whose tracks don't exist.
    Missing(u64, usize),
    Done(u64),
}

/// Collects scanned files and hands them to the UI in batches, so tracks show up while a big
/// folder is still being walked.
struct Batcher<'a> {
    buf: Vec<PathBuf>,
    tx: &'a Sender<Scan>,
    ctx: &'a egui::Context,
    gen: u64,
    live: &'a AtomicU64,
}

impl Batcher<'_> {
    /// The playlist was cleared since this scan started: stop walking the disk.
    fn cancelled(&self) -> bool {
        self.live.load(Ordering::Relaxed) != self.gen
    }

    fn push(&mut self, path: PathBuf) {
        self.buf.push(path);
        if self.buf.len() >= 256 {
            self.flush();
        }
    }

    fn missing(&mut self, n: usize) {
        if n > 0 {
            let _ = self.tx.send(Scan::Missing(self.gen, n));
        }
    }

    fn flush(&mut self) {
        if !self.buf.is_empty() {
            let _ = self.tx.send(Scan::Batch(self.gen, std::mem::take(&mut self.buf)));
            self.ctx.request_repaint();
        }
    }
}

/// Writes the cover as a PNG in the cache folder, named per track, for the Windows media card.
fn write_art(track: &Path, img: &egui::ColorImage) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    track.hash(&mut h);
    let dir = online::cache_dir().join("nowplaying");
    std::fs::create_dir_all(&dir).ok()?;
    let file = dir.join(format!("{:016x}.png", h.finish()));
    let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
    image::save_buffer(&file, &rgba, img.width() as u32, img.height() as u32, image::ColorType::Rgba8).ok()?;
    Some(file)
}

#[cfg(windows)]
fn window_hwnd(frame: &eframe::Frame) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match frame.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
        _ => None,
    }
}

/// Sleep timer state. `At` holds the app time (seconds) to pause at.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sleep {
    Off,
    At(f64),
    EndOfTrack,
}

/// --sleep on the command line.
#[derive(Clone, Copy, Debug)]
pub enum SleepStart {
    Minutes(f64),
    EndOfTrack,
}

/// Results of AutoEq lookups running in the background.
enum HpMsg {
    Index(Result<Vec<crate::autoeq::Entry>, String>),
    Profile(Result<Correction, String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortKey {
    /// File order (the "#" column): folder and file names, numbers compared as numbers.
    Path,
    Title,
    Artist,
    Album,
    Duration,
}

enum QueueEdit {
    Next(usize),
    Add(usize),
    Remove(usize),
    Clear,
}

/// `order[new] = old` turned around: where each old position ends up.
fn inverse(order: &[usize]) -> Vec<usize> {
    let mut new_of = vec![0; order.len()];
    for (new, &old) in order.iter().enumerate() {
        new_of[old] = new;
    }
    new_of
}

/// The order after moving the item at `from` into the gap before `slot` (`slot == len` = end).
/// None when it wouldn't move.
fn moved_order(len: usize, from: usize, slot: usize) -> Option<Vec<usize>> {
    if from >= len || slot > len {
        return None;
    }
    let to = if slot > from { slot - 1 } else { slot };
    if to == from {
        return None;
    }
    let mut order: Vec<usize> = (0..len).collect();
    let item = order.remove(from);
    order.insert(to, item);
    Some(order)
}

/// Case-insensitive comparison where digit runs compare as numbers ("Track 2" < "Track 10").
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut n = String::new();
                    while let Some(ch) = it.peek().copied().filter(char::is_ascii_digit) {
                        n.push(ch);
                        it.next();
                    }
                    n
                };
                let (na, nb) = (take(&mut x), take(&mut y));
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(c), Some(d)) => {
                if c != d {
                    return c.cmp(&d);
                }
                x.next();
                y.next();
            }
        }
    }
}

/// Opened files that a CUE sheet beside them splits into tracks become those tracks.
fn split_by_cue_sheets(files: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut sheets_of: HashMap<PathBuf, Vec<(PathBuf, HashSet<PathBuf>)>> = HashMap::new();
    let mut done = HashSet::new();
    let mut out = Vec::new();
    for f in files {
        let dir = f.parent().unwrap_or(Path::new(".")).to_path_buf();
        let sheets = sheets_of.entry(dir.clone()).or_insert_with(|| crate::cue::sheets_in(&dir));
        match sheets.iter().find(|(_, covered)| covered.contains(&f)) {
            Some((cue, _)) => {
                if done.insert(cue.clone()) {
                    out.extend(crate::cue::expand(cue));
                }
            }
            None => out.push(f),
        }
    }
    out
}

/// "Desktop" (on/off) and, when it's on, "Lock"/"Unlock" for the floating lyrics.
fn desktop_toggle(ui: &mut Ui, desk: &mut crate::desklyrics::Settings) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if desk.on {
            let label = if desk.locked { "Unlock" } else { "Lock" };
            if ui.small_button(label).on_hover_text("Locked, clicks go through to the windows underneath").clicked() {
                desk.locked = !desk.locked;
            }
        }
        ui.toggle_value(&mut desk.on, "Desktop").on_hover_text("Show the current line on your desktop, above other windows (Ctrl+L)");
    });
}

fn is_cd_track(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cda"))
}

/// Expands folders (recursively, sorted) and .m3u playlists into audio files.
fn collect(p: &Path, out: &mut Batcher) {
    if out.cancelled() {
        return;
    }
    if p.is_dir() {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort_by_key(|e| e.to_string_lossy().to_lowercase());
        // An album as one file + CUE sheet: list its tracks (where the sheet sorts) and not
        // the big file itself.
        let sheets = crate::cue::sheets_in(p);
        let split: HashSet<&PathBuf> = sheets.iter().flat_map(|(_, files)| files).collect();
        for e in entries {
            if split.contains(&e) {
                continue;
            }
            if e.extension().is_some_and(|x| x.eq_ignore_ascii_case("cue")) {
                if sheets.iter().any(|(cue, _)| *cue == e) {
                    crate::cue::expand(&e).into_iter().for_each(|t| out.push(t));
                }
                continue;
            }
            collect(&e, out);
        }
        return;
    }
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if ext == "cue" {
        crate::cue::expand(p).into_iter().for_each(|t| out.push(t));
        return;
    }
    if ext == "m3u" || ext == "m3u8" {
        let loaded = crate::playlistfile::read(p, audio::is_audio_file);
        for track in loaded.tracks {
            out.push(track);
        }
        out.missing(loaded.missing);
    } else if audio::is_audio_file(p) {
        out.push(p.to_path_buf());
    }
}

fn open_in_file_manager(dir: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    let prog = "explorer";
    #[cfg(target_os = "macos")]
    let prog = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let prog = "xdg-open";
    std::process::Command::new(prog).arg(dir).spawn().map(|_| ())
}

/// The EQ's combined frequency response, 20 Hz – 20 kHz, ±15 dB.
fn eq_curve(ui: &mut Ui, eq: &EqSettings, correction: Option<&Correction>, rate: u32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 110.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 2.0, Color32::BLACK);
    p.rect_stroke(rect, 2.0, Stroke::new(1.0f32, INDIGO), StrokeKind::Inside);
    let (lo, hi, range) = (20.0f32, 20_000.0f32, 15.0f32);
    let x_of = |f: f32| rect.left() + rect.width() * (f / lo).ln() / (hi / lo).ln();
    let y_of = |db: f32| rect.center().y - db.clamp(-range, range) / range * rect.height() * 0.45;
    for db in [-12.0f32, -6.0, 0.0, 6.0, 12.0] {
        let y = y_of(db);
        let col = if db == 0.0 { INDIGO } else { Color32::from_rgb(0x22, 0x1a, 0x3c) };
        p.line_segment([Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)], Stroke::new(1.0f32, col));
    }
    for (f, label) in eq::BANDS.iter().zip(eq::BAND_LABELS) {
        let x = x_of(*f);
        p.line_segment([Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())], Stroke::new(1.0f32, Color32::from_rgb(0x22, 0x1a, 0x3c)));
        p.text(Pos2::new(x, rect.bottom() - 2.0), Align2::CENTER_BOTTOM, label, pixel(11.0), DIM);
    }
    let curve = |db_at: &dyn Fn(f32) -> f32| -> Vec<Pos2> {
        (0..=160)
            .map(|i| {
                let f = lo * (hi / lo).powf(i as f32 / 160.0);
                Pos2::new(x_of(f), y_of(db_at(f.min(rate as f32 * 0.49))))
            })
            .collect()
    };
    let graphic = |f: f32| if eq.enabled { eq::response_db(eq, f, rate) } else { 0.0 };
    if let Some(c) = correction {
        // the headphone correction alone (magenta), then everything together (teal)
        p.add(egui::Shape::line(curve(&|f| eq::correction_db(c, f, rate, true)), Stroke::new(1.5f32, MAGENTA.gamma_multiply(0.8))));
        p.add(egui::Shape::line(curve(&|f| eq::correction_db(c, f, rate, true) + graphic(f)), Stroke::new(2.0f32, TEAL)));
    } else {
        let color = if eq.enabled { TEAL } else { DIM };
        p.add(egui::Shape::line(curve(&graphic), Stroke::new(2.0f32, color)));
    }
    p.text(rect.left_top() + Vec2::new(4.0, 2.0), Align2::LEFT_TOP, "+15 dB", pixel(11.0), DIM);
    p.text(rect.left_bottom() + Vec2::new(4.0, -14.0), Align2::LEFT_BOTTOM, "-15 dB", pixel(11.0), DIM);
}

fn rg_summary(info: &replaygain::Info) -> String {
    match (info.track_gain, info.album_gain) {
        (None, None) => "no ReplayGain tags".into(),
        (Some(t), None) => format!("track {t:+.2} dB"),
        (None, Some(a)) => format!("album {a:+.2} dB"),
        (Some(t), Some(a)) => format!("track {t:+.2} dB, album {a:+.2} dB"),
    }
}

fn vline(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(4.0, 28.0), Sense::hover());
    ui.painter().rect_filled(Rect::from_center_size(r.center(), Vec2::new(2.0, 26.0)), 0.0, YELLOW);
    ui.painter().rect_filled(Rect::from_center_size(r.center() + Vec2::new(2.0, 0.0), Vec2::new(1.0, 26.0)), 0.0, WHITE);
}

/// A pixel icon with a label under it, like the site's desktop shortcuts.
fn desktop_icon(ui: &mut Ui, skin: Skin, active: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(58.0, 56.0), Sense::click());
    let p = ui.painter();
    if active || resp.hovered() {
        p.rect_filled(rect, 3.0, if active { INDIGO } else { white_a(10) });
        p.rect_stroke(rect, 3.0, Stroke::new(1.0f32, if active { YELLOW } else { TEAL }), StrokeKind::Inside);
    }
    let ic = Rect::from_center_size(rect.center_top() + Vec2::new(0.0, 19.0), Vec2::splat(30.0));
    let c = ic.center();
    let st = Stroke::new(1.5f32, INK);
    match skin {
        Skin::Modern => {
            p.rect_filled(ic, 2.0, WHITE);
            p.rect_filled(Rect::from_min_size(ic.min, Vec2::new(30.0, 7.0)), 2.0, TEAL);
            for i in 0..3 {
                let y = ic.top() + 12.0 + i as f32 * 6.0;
                p.line_segment([Pos2::new(ic.left() + 4.0, y), Pos2::new(ic.right() - 4.0, y)], Stroke::new(2.0f32, if i == 1 { MAGENTA } else { INK }));
            }
        }
        Skin::Amp => {
            let r = Rect::from_center_size(c, Vec2::new(30.0, 18.0));
            p.rect_filled(r, 1.0, Color32::from_rgb(0x52, 0x40, 0x92));
            p.rect_filled(Rect::from_min_size(r.min + Vec2::new(3.0, 3.0), Vec2::new(12.0, 8.0)), 0.0, Color32::BLACK);
            for (i, h) in [4.0, 7.0, 5.0, 8.0].iter().enumerate() {
                p.rect_filled(Rect::from_min_size(Pos2::new(r.left() + 4.0 + i as f32 * 2.7, r.top() + 11.0 - h), Vec2::new(2.0, *h)), 0.0, TEAL);
            }
            p.rect_filled(Rect::from_min_size(r.min + Vec2::new(17.0, 4.0), Vec2::new(10.0, 3.0)), 0.0, YELLOW);
            p.rect_stroke(r, 1.0, Stroke::new(1.0f32, YELLOW), StrokeKind::Inside);
        }
        Skin::Cd => {
            p.circle_filled(c, 14.0, Color32::from_gray(210));
            p.circle_filled(c, 11.0, TEAL.gamma_multiply(0.7));
            p.circle_filled(c, 7.0, MAGENTA.gamma_multiply(0.6));
            p.circle_filled(c, 3.5, Color32::from_gray(240));
            p.circle_stroke(c, 14.0, st);
        }
        Skin::Mp3 => {
            let r = Rect::from_center_size(c, Vec2::new(19.0, 29.0));
            p.rect_filled(r, 3.0, WHITE);
            p.rect_filled(Rect::from_min_size(r.min + Vec2::new(3.0, 3.0), Vec2::new(13.0, 10.0)), 1.0, TEAL);
            p.circle_stroke(r.center() + Vec2::new(0.0, 6.5), 5.0, st);
            p.circle_filled(r.center() + Vec2::new(0.0, 6.5), 1.8, INK);
        }
        Skin::Vinyl => {
            p.circle_filled(c, 14.0, Color32::from_gray(20));
            for k in [11.0, 8.5] {
                p.circle_stroke(c, k, Stroke::new(0.8f32, Color32::from_gray(80)));
            }
            p.circle_filled(c, 5.0, MAGENTA);
            p.circle_filled(c, 1.2, WHITE);
            p.line_segment([c + Vec2::new(13.0, -13.0), c + Vec2::new(4.0, 6.0)], Stroke::new(2.0f32, Color32::from_gray(200)));
        }
        Skin::Cassette => {
            let r = Rect::from_center_size(c, Vec2::new(30.0, 19.0));
            p.rect_filled(r, 2.0, WHITE);
            p.rect_filled(Rect::from_min_size(r.min + Vec2::new(3.0, 3.0), Vec2::new(24.0, 9.0)), 1.0, INK);
            for dx in [-6.0, 6.0] {
                p.circle_filled(Pos2::new(c.x + dx, r.top() + 7.5), 3.0, WHITE);
            }
            p.line_segment([Pos2::new(r.left() + 7.0, r.bottom() - 2.0), Pos2::new(r.right() - 7.0, r.bottom() - 2.0)], st);
        }
    }
    let fg = if active { YELLOW } else if resp.hovered() { TEAL } else { WHITE };
    p.text(rect.center_bottom() - Vec2::new(0.0, 3.0), Align2::CENTER_BOTTOM, skin.label(), pixel(14.0), fg);
    resp.on_hover_text(format!("{} skin", skin.label()))
}

#[cfg(test)]
mod tests {
    use super::{inverse, moved_order, natural_cmp};
    use std::cmp::Ordering::*;

    /// Reorders a model playlist the way the app does and follows a few stored positions.
    fn reorder(list: &[&str], order: &[usize], tracked: &[usize]) -> (Vec<String>, Vec<usize>) {
        let new_of = inverse(order);
        let list = order.iter().map(|&o| list[o].to_string()).collect();
        (list, tracked.iter().map(|&i| new_of[i]).collect())
    }

    #[test]
    fn dragging_moves_a_track_into_the_gap() {
        let songs = ["a", "b", "c", "d", "e"];
        // drag "b" (1) into the gap before "e" (slot 4) -> a c d b e
        let (list, _) = reorder(&songs, &moved_order(5, 1, 4).unwrap(), &[]);
        assert_eq!(list, ["a", "c", "d", "b", "e"]);
        // drag "e" to the very top
        let (list, _) = reorder(&songs, &moved_order(5, 4, 0).unwrap(), &[]);
        assert_eq!(list, ["e", "a", "b", "c", "d"]);
        // drop at the end of the list
        let (list, _) = reorder(&songs, &moved_order(5, 0, 5).unwrap(), &[]);
        assert_eq!(list, ["b", "c", "d", "e", "a"]);
        // dropping right where it already is does nothing
        assert!(moved_order(5, 2, 2).is_none() && moved_order(5, 2, 3).is_none());
    }

    #[test]
    fn stored_positions_follow_their_songs() {
        let songs = ["a", "b", "c", "d", "e"];
        // playing "c" (2), selected "e" (4), queue ["a", "d"] (0, 3); then move "e" to the top
        let order = moved_order(5, 4, 0).unwrap();
        let (list, tracked) = reorder(&songs, &order, &[2, 4, 0, 3]);
        let names: Vec<&str> = tracked.iter().map(|&i| list[i].as_str()).collect();
        assert_eq!(names, ["c", "e", "a", "d"], "every position still names the same song");
        // a full reversal (like sorting descending) too
        let order: Vec<usize> = (0..5).rev().collect();
        let (list, tracked) = reorder(&songs, &order, &[2, 4, 0, 3]);
        let names: Vec<&str> = tracked.iter().map(|&i| list[i].as_str()).collect();
        assert_eq!(names, ["c", "e", "a", "d"]);
    }

    #[test]
    fn natural_sort_compares_numbers_as_numbers() {
        assert_eq!(natural_cmp("Track 2", "Track 10"), Less);
        assert_eq!(natural_cmp("track 10", "Track 9"), Greater);
        assert_eq!(natural_cmp("01 Intro", "1 Intro"), Equal);
        assert_eq!(natural_cmp("abc", "ABD"), Less);
        assert_eq!(natural_cmp("disc2/01", "disc10/01"), Less);
    }
}
