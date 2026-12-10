//! Windows media controls (System Media Transport Controls): keyboard media keys and headset
//! buttons work while JAMP is in the background, and the media card in Windows' volume / quick
//! settings flyout shows the current track with its cover.

use std::path::Path;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use souvlaki::{MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig};

pub use souvlaki::{MediaControlEvent as Event, SeekDirection};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Stopped,
    Playing,
    Paused,
}

/// What's playing, as Windows should show it.
pub struct NowInfo<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    pub duration: f64,
    /// A cover image file on disk (Windows loads the picture from a path).
    pub art: Option<&'a Path>,
    pub state: State,
    pub position: f64,
}

pub struct Media {
    controls: MediaControls,
    events: Receiver<MediaControlEvent>,
    /// Last metadata sent, to avoid re-sending (and reloading the cover) every frame.
    shown_meta: Option<(String, String, String, Option<String>, u64)>,
    shown_state: Option<State>,
    /// Position last reported and when, to notice seeks.
    shown_pos: (f64, Instant),
}

impl Media {
    pub fn install(hwnd: isize, ctx: &egui::Context) -> Option<Media> {
        let config = PlatformConfig { display_name: "JAMP", dbus_name: "jamp", hwnd: Some(hwnd as *mut _) };
        let mut controls = MediaControls::new(config).ok()?;
        let (tx, events) = channel();
        let ctx = ctx.clone();
        controls
            .attach(move |event| {
                let _ = tx.send(event);
                ctx.request_repaint(); // wake the UI even when it's idle in the background
            })
            .ok()?;
        Some(Media { controls, events, shown_meta: None, shown_state: None, shown_pos: (0.0, Instant::now()) })
    }

    pub fn take_events(&self) -> Vec<MediaControlEvent> {
        self.events.try_iter().collect()
    }

    pub fn update(&mut self, now: Option<NowInfo>) {
        let Some(now) = now else {
            if self.shown_state != Some(State::Stopped) {
                let _ = self.controls.set_playback(MediaPlayback::Stopped);
                self.shown_state = Some(State::Stopped);
                self.shown_meta = None;
            }
            return;
        };

        let art = now.art.map(|p| p.display().to_string());
        let key = (now.title.to_string(), now.artist.to_string(), now.album.to_string(), art.clone(), (now.duration * 1000.0) as u64);
        if self.shown_meta.as_ref() != Some(&key) {
            let cover_url = art.as_ref().map(|a| format!("file://{a}"));
            let _ = self.controls.set_metadata(MediaMetadata {
                title: Some(now.title),
                artist: (!now.artist.is_empty()).then_some(now.artist),
                album: (!now.album.is_empty()).then_some(now.album),
                cover_url: cover_url.as_deref(),
                duration: (now.duration > 0.0).then(|| Duration::from_secs_f64(now.duration)),
            });
            self.shown_meta = Some(key);
            self.shown_state = None; // resend state + position for the new track
        }

        // Re-send playback only when the state changes or the position jumps (a seek).
        let (pos, at) = self.shown_pos;
        let expected = if self.shown_state == Some(State::Playing) { pos + at.elapsed().as_secs_f64() } else { pos };
        if self.shown_state != Some(now.state) || (now.position - expected).abs() > 1.5 {
            let progress = Some(MediaPosition(Duration::from_secs_f64(now.position.max(0.0))));
            let playback = match now.state {
                State::Playing => MediaPlayback::Playing { progress },
                State::Paused => MediaPlayback::Paused { progress },
                State::Stopped => MediaPlayback::Stopped,
            };
            let _ = self.controls.set_playback(playback);
            self.shown_state = Some(now.state);
            self.shown_pos = (now.position, Instant::now());
        }
    }
}
