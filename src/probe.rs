//! Reads the duration and tags of local files for the playlist, the way
//! IINA prefetches them, without playing anything.
//!
//! One headless mpv core on a thread of its own opens each requested file
//! just far enough to know its length, then moves on. Results are sent back
//! as they come; callers cache them.

use crate::mpv::{Event, Mpv, Node};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Probe {
    pub duration: f64,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// No video, or only cover art: the playlist may show its tags.
    pub audio_only: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Done(Option<Probe>),
    /// Skipped because a newer playlist generation superseded the request.
    Skipped,
}

pub struct Prober {
    requests: async_channel::Sender<(u64, String)>,
    generation: Arc<AtomicU64>,
}

impl Prober {
    /// Starts the prober; results arrive on the returned receiver as
    /// `(path, outcome)`.
    pub fn start() -> (Self, async_channel::Receiver<(String, Outcome)>) {
        let (requests, queue) = async_channel::unbounded::<(u64, String)>();
        let (results, receiver) = async_channel::unbounded();
        let generation = Arc::new(AtomicU64::new(0));
        let worker_gen = Arc::clone(&generation);
        let spawned = std::thread::Builder::new()
            .name("probe".into())
            .spawn(move || {
                let mpv = match headless() {
                    Ok(mpv) => mpv,
                    Err(error) => {
                        log::warn!("no playlist durations: {error}");
                        return;
                    }
                };
                while let Ok((req_gen, path)) = queue.recv_blocking() {
                    let outcome = if req_gen < worker_gen.load(Ordering::Relaxed) {
                        Outcome::Skipped
                    } else {
                        probe(&mpv, &path, req_gen, &worker_gen)
                    };
                    if results.send_blocking((path, outcome)).is_err() {
                        break;
                    }
                }
                let _ = mpv.command(&["quit"]);
            });
        if let Err(error) = spawned {
            log::warn!("could not start the prober: {error}");
        }
        (
            Self {
                requests,
                generation,
            },
            receiver,
        )
    }

    /// Bumps the generation counter so any queued requests from earlier
    /// playlists are skipped immediately.
    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn request(&self, path: &str) {
        let req_gen = self.generation.load(Ordering::Relaxed);
        let _ = self.requests.try_send((req_gen, path.to_owned()));
    }
}

fn headless() -> Result<Mpv, String> {
    let builder = Mpv::builder()?;
    for (name, value) in [
        // Tracks stay selected (mpv won't open a file with none), but
        // nothing is shown or heard, and playback starts paused.
        ("vo", "null"),
        ("ao", "null"),
        ("sid", "no"),
        ("pause", "yes"),
        ("idle", "yes"),
        ("cache", "no"),
        ("config", "no"),
        ("load-scripts", "no"),
        ("ytdl", "no"),
        ("osc", "no"),
        ("terminal", "no"),
        ("resume-playback", "no"),
        ("save-position-on-quit", "no"),
        ("sub-auto", "no"),
        ("audio-file-auto", "no"),
        ("cover-art-auto", "no"),
        ("autocreate-playlist", "no"),
    ] {
        builder
            .set_option(name, value)
            .map_err(|error| error.to_string())?;
    }
    builder.initialize().map_err(|error| error.to_string())
}

fn stop_and_drain(mpv: &Mpv) {
    let _ = mpv.command(&["stop"]);
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        match mpv.wait_event(0.02) {
            None | Some(Event::EndFile { .. } | Event::Shutdown) => break,
            _ => {}
        }
    }
    while mpv.wait_event(0.0).is_some() {}
}

fn probe(mpv: &Mpv, path: &str, req_gen: u64, current: &AtomicU64) -> Outcome {
    if path == "-" {
        return Outcome::Done(None);
    }
    while mpv.wait_event(0.0).is_some() {}
    if mpv.command(&["loadfile", path, "replace"]).is_err() {
        return Outcome::Done(None);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if req_gen < current.load(Ordering::Relaxed) {
            stop_and_drain(mpv);
            return Outcome::Skipped;
        }
        if Instant::now() > deadline {
            log::debug!("timed out reading {path}");
            stop_and_drain(mpv);
            return Outcome::Done(None);
        }
        match mpv.wait_event(0.2) {
            Some(Event::FileLoaded) => break,
            Some(Event::EndFile { .. } | Event::Shutdown) => return Outcome::Done(None),
            _ => {}
        }
    }
    let Ok(duration) = mpv.get_property("duration") else {
        stop_and_drain(mpv);
        return Outcome::Done(None);
    };
    let duration = duration.as_f64().unwrap_or(0.0);
    let metadata = mpv.get_property("metadata").unwrap_or_default();
    let tag = |keys: &[&str]| match &metadata {
        Node::Map(entries) => entries
            .iter()
            .find(|(key, _)| keys.iter().any(|wanted| key.eq_ignore_ascii_case(wanted)))
            .and_then(|(_, value)| value.as_str())
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    };
    let tracks = mpv.get_property("track-list").unwrap_or_default();
    let audio_only = !tracks.as_array().iter().any(|track| {
        track.get("type").and_then(Node::as_str) == Some("video")
            && !track.bool_or("albumart", false)
    });
    let probe = Probe {
        duration,
        title: tag(&["title"]),
        artist: tag(&["artist", "album_artist"]),
        album: tag(&["album"]),
        audio_only,
    };
    let _ = mpv.command(&["stop"]);
    Outcome::Done(Some(probe))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_tags_are_read_without_playing() {
        if crate::mpv::testing::headless().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("patina-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tone.mka");
        let made = std::process::Command::new("ffmpeg")
            .stdin(std::process::Stdio::null())
            .args([
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=3",
            ])
            .args(["-metadata", "title=Tone", "-metadata", "artist=Patina"])
            .arg(&path)
            .status()
            .is_ok_and(|status| status.success());
        if !made {
            crate::mpv::testing::skip("PATINA_TEST_REQUIRE_FFMPEG", "needs ffmpeg");
            return;
        }
        let (prober, results) = Prober::start();
        prober.request(&path.to_string_lossy());
        prober.request(&dir.join("missing.mkv").to_string_lossy());
        let (_, first) = results.recv_blocking().unwrap();
        let Outcome::Done(Some(first)) = first else {
            panic!("expected probe result, got {first:?}");
        };
        assert!(
            (first.duration - 3.0).abs() < 0.1,
            "duration {}",
            first.duration
        );
        assert_eq!(
            (first.title.as_str(), first.artist.as_str()),
            ("Tone", "Patina")
        );
        assert!(first.audio_only);
        let (_, missing) = results.recv_blocking().unwrap();
        assert_eq!(missing, Outcome::Done(None));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
