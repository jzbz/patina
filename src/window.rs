//! One player window: its Slint component, its mpv core, and the glue.

use crate::app::App;
use crate::input::{Binding, KeyCombo};
use crate::jellyfin::lyrics::Lyrics;
use crate::jellyfin::models::StreamKind;
use crate::jellyfin::playback::{self, Playing, Report};
use crate::jellyfin::segments::{self, Segments, Span};
use crate::jellyfin::{session, trickplay};
use crate::mpv::{EndFileReason, Event, Mpv, Secret};
use crate::opensubtitles;
use crate::player::state::{
    AudioStatus, LastPosition, PlaybackState, PlaylistEntry, Track, TrackKind, file_name,
};
use crate::player::{self, Player, Prop};
use crate::settings::ResizeWindow;
use crate::subtitle_match;
use crate::thumbnails;
use crate::util::{self, format_delay, format_speed, format_time};
use crate::youtube::VideoId;
use crate::youtube::playing::{self, Sitting};
use crate::ytdl;
use crate::{
    Actions, ChapterItem, DeviceItem, LyricItem, Media, OnlineSubs, OnlineSubtitle, Osd, Platform,
    Playback, PlayerWindow, PlaylistItem, Prefs, QualityItem, RecentItem, ShortcutItem, Theme,
    TrackItem,
};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Gives the keyboard back to the window when what has it can take no key.
/// Slint keeps its focus on an item that has gone and hands that every key,
/// Ctrl+Q's too, until Tab. Nothing says this has happened, and there are many
/// ways to it: a card scrolled out of a list, whose row the ListView destroys;
/// a choice from a submenu, as Slint 1.18 closes a menu before its submenus and
/// each gives the focus back to what had it when it opened, the last of them to
/// an item of a menu closed by then; a row made again. So it is looked for here,
/// ahead of each of the window's events.
///
/// Slint also drops the focus of an item clipped out of sight, a control
/// scrolled off a page, along with the key that finds it there. That is only
/// looked for ahead of a key (`key_coming`): a list scrolling to what Tab just
/// reached has it out of sight for a moment.
pub(crate) fn keep_keyboard(window: &PlayerWindow, key_coming: bool) {
    let inner = i_slint_core::window::WindowInner::from_pub(window.window());
    // A menu has the keyboard while it is open.
    if !inner.active_popups().is_empty() {
        return;
    }
    let lost = match inner.focus_item.borrow().upgrade() {
        Some(item) => key_coming && !item.is_visible(),
        None => true,
    };
    if lost {
        window.invoke_take_keyboard();
    }
}

/// Reply userdata for `show-text`, whose expanded text becomes an OSD message.
const REPLY_SHOW_TEXT: u64 = 10;
const REPLY_SCREENSHOT: u64 = 11;
/// Reply userdata base for what yt-dlp said about the file, from mpv's yt-dlp
/// hook; low bits carry the track generation so stale replies are ignored.
const REPLY_YTDL_BASE: u64 = 1 << 39;
const REPLY_YTDL_MASK: u64 = REPLY_YTDL_BASE - 1;
/// Reply userdata for the audio devices, asked for when about to be shown by
/// a core that doesn't keep them listed (CoreOptions::list_audio_devices).
const REPLY_AUDIO_DEVICES: u64 = 13;

/// Per-row playlist identity snapshot used to detect PlaylistPos-only updates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlaylistRowSnapshot {
    id: i64,
    filename: String,
    title: String,
    from_network: bool,
    current: bool,
}

/// Incremental playlist total duration state so `probe_ready` updates in O(1).
#[derive(Default)]
struct PlaylistDurationSummary {
    per_row: Vec<Option<f64>>,
    total: f64,
    unknown: usize,
}

impl PlaylistDurationSummary {
    fn reset(&mut self, durations: Vec<Option<f64>>) {
        let mut total = 0.0;
        let mut unknown = 0usize;
        for d in &durations {
            match d {
                Some(seconds) => total += *seconds,
                None => unknown += 1,
            }
        }
        self.per_row = durations;
        self.total = total;
        self.unknown = unknown;
    }

    fn set(&mut self, index: usize, duration: Option<f64>) {
        let Some(slot) = self.per_row.get_mut(index) else {
            return;
        };
        if *slot == duration {
            return;
        }
        match (*slot, duration) {
            (Some(old), Some(new)) => self.total += new - old,
            (Some(old), None) => {
                self.total -= old;
                self.unknown += 1;
            }
            (None, Some(new)) => {
                self.total += new;
                self.unknown = self.unknown.saturating_sub(1);
            }
            (None, None) => {}
        }
        *slot = duration;
    }
}

/// Qualities chosen from the Video Quality and Audio Quality menus for one
/// online video: None leaves that part to the preferences.
#[derive(Debug, Clone, Default, PartialEq)]
struct QualityChoice {
    video: Option<String>,
    audio: Option<String>,
    /// The yt-dlp format the two make.
    format: Option<String>,
}

const ASPECTS: [&str; 6] = ["no", "4:3", "16:9", "16:10", "21:9", "5:4"];
const CROPS: [(f64, f64); 6] = [
    (0.0, 0.0),
    (4.0, 3.0),
    (16.0, 9.0),
    (16.0, 10.0),
    (21.0, 9.0),
    (5.0, 4.0),
];
/// The speeds the controller's arrow buttons step through, as in IINA.
const ARROW_SPEEDS: [f64; 11] = [
    0.03125, 0.0625, 0.125, 0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0,
];
const EQ_BANDS: [u32; 10] = [32, 64, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];
/// How long after a user action property changes still count as caused by it.
const USER_ACTION_WINDOW: Duration = Duration::from_millis(1500);
/// How long "Could not open …" stays up, unless clicked away sooner.
const LOAD_ERROR_FOR: Duration = Duration::from_secs(8);
/// Music mode's width and strip of controls, as in IINA's mini player, and
/// how tall its playlist drawer opens; with less of it than the minimum,
/// the drawer shuts.
const MUSIC_WIDTH: f32 = 300.0;
const MUSIC_PANEL: f32 = 72.0;
const MUSIC_DRAWER: f32 = 300.0;
const MUSIC_DRAWER_MIN: f32 = 200.0;
/// The player window's size when it opens (its preferred size in app.slint),
/// on a screen with room for it (`default_size`).
const DEFAULT_SIZE: slint::LogicalSize = slint::LogicalSize::new(1280.0, 720.0);
/// The most of the screen a window opens to, leaving room for the desktop's
/// panels; as much as a first fit to a video takes.
const SCREEN_SHARE: f64 = 0.85;
/// The events a new window waits through for its screen to be known: on
/// Wayland only once the compositor has shown it on one.
const SCREEN_FIT_TRIES: u8 = 100;
/// How long a size change waits for Slint to apply new size limits: its own
/// zero-delay timer, which a later one of the same deadline would precede.
const AFTER_LIMITS: Duration = Duration::from_millis(1);
/// The qualities a Jellyfin item can be asked for below its own, in bits
/// per second: the server transcodes to them.
const JELLYFIN_QUALITIES: [(i64, &str); 5] = [
    (20_000_000, "20 Mbit/s"),
    (10_000_000, "10 Mbit/s"),
    (6_000_000, "6 Mbit/s"),
    (4_000_000, "4 Mbit/s"),
    (2_000_000, "2 Mbit/s"),
];

pub struct PlayerController {
    app: Weak<App>,
    window: PlayerWindow,
    player: RefCell<Option<Player>>,
    mpv: Arc<Mpv>,
    state: RefCell<PlaybackState>,
    ready: Cell<bool>,
    pending_open: RefCell<Vec<(Vec<String>, Placement)>>,
    /// Bring the window to the front once it exists, with the desktop's
    /// activation token if a launch passed one on.
    pending_raise: RefCell<Option<Option<String>>>,
    /// Picture-in-picture asked for a file that is opening.
    pip_pending: Cell<PipPending>,
    /// A load asked of mpv that it hasn't started yet: the window is no
    /// longer free for another open, though mpv still reports it idle.
    load_asked: Cell<bool>,
    /// The core started with a request's own mpv options.
    own_options: Cell<bool>,
    /// mpv keeps the audio devices listed; otherwise they are asked for
    /// when about to be shown.
    lists_audio_devices: bool,
    closed: Cell<bool>,
    osd_timer: Timer,
    /// Takes a load's error down again (LOAD_ERROR_FOR).
    error_timer: Timer,
    last_user_action: Cell<Option<Instant>>,
    loading: Cell<bool>,
    /// Fit the window to the next video size reported by mpv.
    fit_pending: Cell<bool>,
    has_fitted: Cell<bool>,
    crop_index: Cell<usize>,
    /// Counts files started, so media controls can tell tracks apart.
    track: Cell<u64>,
    eq_gains: RefCell<[f32; 10]>,
    eq_timer: Timer,
    drops: RefCell<Vec<String>>,
    drop_timer: Timer,
    wheel: Cell<(f32, f32)>,
    /// Window geometry to restore when leaving picture-in-picture.
    pip_restore: Cell<Option<(slint::LogicalSize, bool)>>,
    /// What music mode puts back when it ends.
    music_restore: RefCell<Option<MusicRestore>>,
    /// Set by a switch made by hand, and cleared by the next one: music
    /// mode doesn't switch by itself meanwhile, as in IINA.
    music_override: Cell<bool>,
    /// How tall the playlist drawer is while it is open.
    music_drawer: Cell<f32>,
    /// Snaps the drawer open or shut once the window stops being resized.
    music_snap_timer: Timer,
    /// The property a user command targeted, for an OSD message even when
    /// the value did not change (volume already at its maximum, say).
    osd_fallback: Cell<Option<Prop>>,
    osd_fallback_timer: Timer,
    /// A size we asked for, re-requested if a stale configure from the
    /// Wayland compositor undoes it: (size, deadline, attempts left).
    wanted_size: Cell<Option<(slint::LogicalSize, Instant, u8)>>,
    /// Counts the sizes asked for, so that a delayed one can tell it came
    /// too late.
    resizes: Cell<u64>,
    /// How many more of the window's events may pass before it gives up on
    /// learning its screen, to fit a new window to (`fit_new_window`); 0
    /// once it has, or need not.
    screen_fit_tries: Cell<u8>,
    /// Seek-bar thumbnails for the current file, filled in as they arrive.
    thumbnails: RefCell<Vec<Option<slint::Image>>>,
    thumbnail_job: RefCell<Option<thumbnails::Job>>,
    thumbnail_path: RefCell<String>,
    /// The playlist rows, kept so file information can update one row.
    playlist_model: Rc<VecModel<PlaylistItem>>,
    /// Snapshot of the last rendered playlist rows for incremental updates.
    playlist_snapshot: RefCell<Vec<PlaylistRowSnapshot>>,
    /// Maps each playlist entry filename to its row indices for O(1) probe updates.
    playlist_by_path: RefCell<HashMap<String, Vec<usize>>>,
    /// Incremental duration total across playlist rows.
    playlist_durations: RefCell<PlaylistDurationSummary>,
    /// Track generation and path of the in-flight yt-dlp metadata request.
    ytdl_request: RefCell<Option<(u64, String)>>,
    /// The video renderer when the window has no OpenGL (None otherwise:
    /// the OpenGL one lives in the window's rendering notifier).
    software_video: RefCell<Option<crate::video::software::SoftwareVideo>>,
    /// The current file as yt-dlp sees it, when it came through yt-dlp.
    online: RefCell<Option<Rc<ytdl::Media>>>,
    /// Qualities chosen from the menus, by the address they were chosen
    /// for; they last as long as the window.
    qualities: RefCell<HashMap<String, QualityChoice>>,
    /// Where the file reloading for a new quality picks up again, and the
    /// message for when it has: (address, seconds), (address, title, label).
    resume_at: RefCell<Option<(String, f64)>>,
    quality_message: RefCell<Option<(String, &'static str, String)>>,
    /// Find Online Subtitles: what each row stands for, and a count that
    /// tells the answer to the latest search or download from older ones.
    online_found: RefCell<Vec<opensubtitles::Found>>,
    online_request: Cell<u64>,
    /// macOS: the transparent title bar has been applied (it can only be
    /// once winit has made the window).
    #[cfg(target_os = "macos")]
    titlebar_styled: Cell<bool>,
    /// Linux: whether this is a Wayland window has been looked at (it can
    /// only be once winit has made the window).
    #[cfg(all(unix, not(target_os = "macos")))]
    window_system_known: Cell<bool>,
    /// Selected playlist rows, by mpv's entry ids.
    playlist_selection: RefCell<crate::playlist::Selection>,
    /// How much of each row's name is a series prefix shared with its
    /// neighbours, in bytes (0 for none).
    series_prefixes: RefCell<Vec<usize>>,
    /// The Jellyfin library shown while the window is idle; None once the
    /// window has closed.
    library: RefCell<Option<Rc<crate::jellyfin::library::LibraryController>>>,
    /// What plays was opened from the YouTube section, which comes back when it
    /// ends. This, rather than the address, says so, as the same address opened
    /// any other way stays on its last frame as a stream does.
    from_section: Cell<bool>,
    /// What the section sent to play, in order.
    section_list: RefCell<Vec<String>>,
    /// The time a YouTube video has spent playing, which its mark goes by.
    sitting: RefCell<Option<Sitting>>,
    /// What yt-dlp said went wrong as mpv's hook ran it for the file opening.
    hook_failure: RefCell<Option<crate::youtube::Error>>,
    /// The YouTube section, which shows over the welcome screen and the
    /// library while the window is idle; None once the window has closed.
    youtube: RefCell<Option<Rc<crate::youtube::view::YouTubeController>>>,
    /// Counts the times the playlist was replaced, so that the library can
    /// drop a Play answer that comes after the window opened something
    /// else.
    opens: Cell<u64>,
    /// The Jellyfin playback of the file open now, for its reports and the
    /// mapping of its tracks; None for any other file.
    jellyfin: RefCell<Option<Playing>>,
    /// What the load hook made of a Jellyfin entry, until mpv has opened it
    /// or failed to.
    jellyfin_resolved: playback::Resolved,
    /// The versions chosen for Jellyfin entries from the Version menu, by
    /// entry, until the library opens the entry again with its page's.
    jellyfin_versions: RefCell<HashMap<String, String>>,
    /// The bitrate chosen from the Video Quality menu for Jellyfin items,
    /// which holds for every one the window plays: lowered for the
    /// network, it is wanted for the next episode too.
    jellyfin_quality: Cell<Option<i64>>,
    /// What the next load of an entry, reloading it for another quality,
    /// version or subtitle, carries over: where it was and its streams.
    jellyfin_reload: RefCell<Option<(String, playback::Reload)>>,
    /// The segments of the playback a reload replaces, by entry: which
    /// were skipped without asking stays so.
    jellyfin_kept_segments: RefCell<Option<(String, Segments)>>,
    jellyfin_pacer: RefCell<playback::Pacer>,
    /// Asks the pacer once a second whether progress is due.
    jellyfin_timer: Timer,
    /// Where the Jellyfin file was when last heard, for its reports: once
    /// it has ended mpv no longer says.
    jellyfin_position: Cell<f64>,
    /// The server's tracks wait to be selected until mpv lists the file's.
    jellyfin_tracks: Cell<bool>,
    /// A seek is under way; it is reported once playback restarts.
    jellyfin_seeked: Cell<bool>,
    /// The file has opened and not yet started playing: its start is
    /// reported once it has, when mpv knows where it is, whether it can
    /// seek and which tracks play.
    jellyfin_start_pending: Cell<bool>,
    /// mpv said where playback is last time it said anything: at a file's
    /// end it says nothing, which the state reads as 0, the start of an
    /// intro or recap the file ending would be sent back to skip.
    position_known: Cell<bool>,
    /// Where the file playing was when mpv last said, for History: Stop,
    /// Home or another file ends it, when the state's position can be 0.
    last_position: Cell<LastPosition>,
    /// The file reached its end, where mpv keeps it open: its stop was
    /// reported then, and playing on (a seek back) starts it again.
    jellyfin_at_end: Cell<bool>,
    /// A stop was reported: the library shows the server's progress once
    /// the server has taken it (`Change::Played`), not before.
    jellyfin_stopping: Cell<bool>,
    /// The intros, credits and the like the server marks in the Jellyfin
    /// file, and the one whose Skip button shows.
    jellyfin_segments: RefCell<Segments>,
    jellyfin_offer: Cell<Option<Span>>,
    /// Seek-bar previews from the server's trickplay images, for a
    /// Jellyfin file that has them.
    jellyfin_tiles: RefCell<Option<Rc<trickplay::Tiles>>>,
    /// The lyrics of the Jellyfin song playing, once its server has sent
    /// them, and the line being sung.
    jellyfin_lyrics: RefCell<Option<Lyrics>>,
    lyric_line: Cell<Option<usize>>,
    /// The time the seek preview was asked for last, shown once a tile
    /// that was missing has come.
    preview_time: Cell<f64>,
    /// See `set_focus_serial`.
    focus_serial: Cell<u64>,
    /// The size the window goes back to when it is idle again (see
    /// `IdleSize`).
    idle_size: Cell<IdleSize>,
    /// Whether leaving music mode has asked for the window to be maximized
    /// again and the window manager has yet to do it. Until then the window
    /// is in no window of its own, though Slint, which takes the state again
    /// from each `Resized`, may say it is not maximized.
    maximizing: Cell<bool>,
    this: Weak<PlayerController>,
}

impl PlayerController {
    pub fn new(app: &Rc<App>, options: &crate::player::CoreOptions) -> Result<Rc<Self>, String> {
        let window = PlayerWindow::new().map_err(|error| error.to_string())?;
        crate::fonts::lead_sans_serif(&window.global::<Theme>().get_font_family());
        let (player, events) = Player::start(options)?;
        let mpv = player.mpv().clone();

        let controller = Rc::new_cyclic(|this| Self {
            this: this.clone(),
            osd_fallback: Cell::new(None),
            osd_fallback_timer: Timer::default(),
            wanted_size: Cell::new(None),
            resizes: Cell::new(0),
            screen_fit_tries: Cell::new(SCREEN_FIT_TRIES),
            thumbnails: RefCell::new(Vec::new()),
            thumbnail_job: RefCell::new(None),
            thumbnail_path: RefCell::new(String::new()),
            playlist_model: Rc::new(VecModel::default()),
            playlist_snapshot: RefCell::new(Vec::new()),
            playlist_by_path: RefCell::new(HashMap::new()),
            playlist_durations: RefCell::new(PlaylistDurationSummary::default()),
            ytdl_request: RefCell::new(None),
            software_video: RefCell::new(None),
            online: RefCell::new(None),
            qualities: RefCell::new(HashMap::new()),
            resume_at: RefCell::new(None),
            quality_message: RefCell::new(None),
            online_found: RefCell::new(Vec::new()),
            online_request: Cell::new(0),
            #[cfg(target_os = "macos")]
            titlebar_styled: Cell::new(false),
            #[cfg(all(unix, not(target_os = "macos")))]
            window_system_known: Cell::new(false),
            playlist_selection: RefCell::new(Default::default()),
            series_prefixes: RefCell::new(Vec::new()),
            library: RefCell::new(None),
            from_section: Cell::new(false),
            section_list: RefCell::new(Vec::new()),
            sitting: RefCell::new(None),
            hook_failure: RefCell::new(None),
            youtube: RefCell::new(None),
            opens: Cell::new(0),
            jellyfin: RefCell::new(None),
            jellyfin_resolved: playback::Resolved::default(),
            jellyfin_versions: RefCell::new(HashMap::new()),
            jellyfin_quality: Cell::new(None),
            jellyfin_reload: RefCell::new(None),
            jellyfin_kept_segments: RefCell::new(None),
            jellyfin_pacer: RefCell::new(playback::Pacer::default()),
            jellyfin_timer: Timer::default(),
            jellyfin_position: Cell::new(0.0),
            jellyfin_tracks: Cell::new(false),
            jellyfin_seeked: Cell::new(false),
            jellyfin_start_pending: Cell::new(false),
            position_known: Cell::new(false),
            last_position: Cell::new(LastPosition::default()),
            jellyfin_at_end: Cell::new(false),
            jellyfin_stopping: Cell::new(false),
            jellyfin_segments: RefCell::new(Segments::default()),
            jellyfin_offer: Cell::new(None),
            jellyfin_tiles: RefCell::new(None),
            jellyfin_lyrics: RefCell::new(None),
            lyric_line: Cell::new(None),
            preview_time: Cell::new(0.0),
            idle_size: Cell::new(IdleSize::Kept),
            maximizing: Cell::new(false),
            focus_serial: Cell::new(0),
            app: Rc::downgrade(app),
            window,
            player: RefCell::new(Some(player)),
            mpv,
            state: RefCell::new(PlaybackState::default()),
            ready: Cell::new(false),
            pending_open: RefCell::new(Vec::new()),
            pending_raise: RefCell::new(None),
            pip_pending: Cell::new(PipPending::No),
            load_asked: Cell::new(false),
            own_options: Cell::new(false),
            lists_audio_devices: options.list_audio_devices,
            closed: Cell::new(false),
            osd_timer: Timer::default(),
            error_timer: Timer::default(),
            last_user_action: Cell::new(None),
            loading: Cell::new(false),
            fit_pending: Cell::new(false),
            has_fitted: Cell::new(false),
            crop_index: Cell::new(0),
            track: Cell::new(0),
            eq_gains: RefCell::new([0.0; 10]),
            eq_timer: Timer::default(),
            drops: RefCell::new(Vec::new()),
            drop_timer: Timer::default(),
            wheel: Cell::new((0.0, 0.0)),
            pip_restore: Cell::new(None),
            music_restore: RefCell::new(None),
            music_override: Cell::new(false),
            music_drawer: Cell::new(MUSIC_DRAWER),
            music_snap_timer: Timer::default(),
        });

        controller
            .window
            .global::<Media>()
            .set_playlist(ModelRc::from(controller.playlist_model.clone()));
        // Push the initial state so the interface starts consistent with it.
        controller.sync(&Prop::ALL.iter().copied().collect());
        controller.apply_preferences();
        controller.wire_callbacks();
        *controller.library.borrow_mut() = Some(crate::jellyfin::library::LibraryController::new(
            &app.jellyfin(),
            &controller.window,
            Rc::downgrade(&controller),
        ));
        let prefs_of = controller.app.clone();
        *controller.youtube.borrow_mut() = Some(crate::youtube::view::YouTubeController::new(
            &app.youtube(),
            &controller.window,
            Rc::downgrade(&controller),
            Box::new(move || {
                prefs_of
                    .upgrade()
                    .map(|app| app.prefs())
                    .unwrap_or_default()
            }),
        ));
        controller.wire_window_events();
        controller.attach_video()?;
        controller.spawn_event_pump(events);
        controller.refresh_recent();
        controller
            .window
            .show()
            .map_err(|error| error.to_string())?;
        Ok(controller)
    }

    fn app(&self) -> Rc<App> {
        self.app.upgrade().expect("the app outlives its windows")
    }

    fn player(&self) -> std::cell::Ref<'_, Player> {
        std::cell::Ref::map(self.player.borrow(), |player| {
            player.as_ref().expect("player is running")
        })
    }

    fn is_running(&self) -> bool {
        self.player.borrow().is_some()
    }

    pub fn is_playing(&self) -> bool {
        let state = self.state.borrow();
        !self.closed.get() && !state.idle && !state.paused
    }

    /// Has mpv write where the file playing is, for it to resume there when
    /// it is opened again, as a file taking its place or Home leaves it:
    /// only when mpv would save it by itself on a quit or a replace
    /// (`save-position-on-quit`). Resume Playback sets that, and it is off,
    /// for the file only, for a Jellyfin item, whose place the server keeps
    /// (jellyfin::playback::prepare), and a video the YouTube section sent,
    /// which keeps its own marks and starts one over on purpose
    /// (apply_section): mpv reads a watch-later file before the load hook,
    /// so it would win over either. Both are checked here as well, for one
    /// still opening, before the load hook has said so.
    fn save_place(&self, player: &Player) {
        // A file mpv keeps open at its end, as it does by default, would be
        // saved there and open again on its last frame. It goes back to its
        // start instead, as one mpv closed at its end does.
        if self.state.borrow().eof {
            return;
        }
        let path = self.state.borrow().path.clone();
        let saves = self
            .state
            .borrow()
            .save_position_on_quit
            .unwrap_or_else(|| self.app().prefs().resume_playback);
        let section = self.from_section.get() && self.section_list.borrow().contains(&path);
        if saves && session::parse_entry(&path).is_none() && !section {
            player.command_quiet(&["write-watch-later-config"]);
        }
    }

    /// Stops what plays, for Stop and Home, keeping where it was
    /// (save_place) for Resume to go back to the place History says. From
    /// full screen the welcome screen comes back in a window, at its own
    /// size (`IdleSize`), which it takes as the window leaves full screen.
    fn stop_keeping_place(&self, args: &[&str]) {
        let stopping = !self.is_idle();
        let player = self.player();
        if !self.state.borrow().idle {
            self.save_place(&player);
        }
        player.command(args);
        if stopping && self.window.window().is_fullscreen() {
            player.set("fullscreen", false);
        }
    }

    pub fn is_idle(&self) -> bool {
        self.state.borrow().idle && self.pending_open.borrow().is_empty() && !self.load_asked.get()
    }

    pub fn set_own_options(&self, own: bool) {
        self.own_options.set(own);
    }

    /// Shows why a file didn't open, for a while: it says what happened, and
    /// would otherwise stay over the welcome screen or the library until
    /// something else plays. A click takes it down sooner.
    fn show_load_error(&self, text: String) {
        self.window.set_error(text.clone().into());
        let this = self.this.clone();
        self.error_timer
            .start(TimerMode::SingleShot, LOAD_ERROR_FOR, move || {
                if let Some(this) = this.upgrade()
                    && this.window.get_error() == text.as_str()
                {
                    this.window.set_error(SharedString::new());
                }
            });
    }

    /// Asks mpv for the audio devices, which a menu, the Audio panel or the
    /// preferences are about to show, when the core doesn't keep them
    /// listed. Each ask goes through all of mpv's audio outputs, PipeWire's
    /// too, so it happens only on the way to showing them.
    pub fn request_audio_devices(&self) {
        if self.lists_audio_devices || !self.is_running() {
            return;
        }
        if let Err(error) = self
            .mpv
            .get_property_async(REPLY_AUDIO_DEVICES, "audio-device-list")
        {
            log::debug!("{error}");
        }
    }

    /// Whether the core started with a request's own mpv options, which
    /// other opens shouldn't inherit.
    pub fn has_own_options(&self) -> bool {
        self.own_options.get()
    }

    /// The file playing now, as mpv was given it.
    pub fn current_path(&self) -> String {
        self.state.borrow().path.clone()
    }

    /// Reads a property for the inspector; the value arrives as a reply
    /// event, which goes to the inspector.
    pub fn request_property(&self, userdata: u64, name: &str) {
        if let Err(error) = self.mpv.get_property_async(userdata, name) {
            log::debug!("{error}");
        }
    }

    /// Runs a command for the Media Info window; its result arrives as a
    /// reply event, which goes to that window.
    pub fn request_command(&self, userdata: u64, args: &[&str]) {
        if let Err(error) = self.mpv.command_async(userdata, args) {
            log::debug!("{error}");
        }
    }

    /// What the window plays, for the inspector and the Media Info window.
    pub fn media_name(&self) -> String {
        let state = self.state.borrow();
        crate::inspector::media_name(&state.path, &state.title)
    }

    /// macOS: IINA's transparent title bar, applied as soon as the window
    /// exists, which is by its first event.
    fn style_titlebar(&self) {
        #[cfg(target_os = "macos")]
        if !self.titlebar_styled.get()
            && self.app().prefs().transparent_titlebar()
            && crate::macos::use_transparent_titlebar(self.window.window())
        {
            self.titlebar_styled.set(true);
        }
    }

    /// The title bar and controller faded in or out. On macOS the window
    /// buttons fade with them, as in IINA (not in fullscreen, where macOS
    /// shows them itself).
    /// Music mode keeps them hidden, as IINA's mini player does.
    fn chrome_visible(&self, visible: bool) {
        #[cfg(target_os = "macos")]
        if self.app().prefs().transparent_titlebar() && !self.window.window().is_fullscreen() {
            crate::macos::set_window_buttons_visible(
                self.window.window(),
                visible && !self.in_music_mode(),
            );
        }
        #[cfg(not(target_os = "macos"))]
        let _ = visible;
    }

    /// Takes Float on Top away from a Wayland window, which can't float:
    /// the pin, the menu item and the preference go, for this window and
    /// every later one.
    fn check_window_system(&self) {
        #[cfg(all(unix, not(target_os = "macos")))]
        if !self.window_system_known.replace(true)
            && crate::wayland::is_wayland(self.window.window())
        {
            crate::platform::windows_cannot_float();
            self.window.global::<Platform>().set_can_float(false);
        }
    }

    /// Brings the window to the front.
    pub fn raise(&self) {
        self.raise_with(None);
    }

    /// Brings the window to the front, now or once it exists. On Wayland
    /// that takes an activation token from whatever started the request
    /// (winit's focus_window does nothing there).
    pub fn raise_with(&self, token: Option<String>) {
        let window = self.window.window();
        if window.with_winit_window(|_| ()).is_none() {
            // A raise without a token keeps the one already waiting.
            let mut pending = self.pending_raise.borrow_mut();
            if token.is_some() || pending.is_none() {
                *pending = Some(token);
            }
            return;
        }
        window.set_minimized(false);
        window.with_winit_window(|winit| winit.focus_window());
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(token) = token {
            crate::wayland::activate(window, &token);
        }
    }

    pub fn enter_fullscreen(&self) {
        if !self.window.window().is_fullscreen() {
            self.run_action("toggle-fullscreen");
        }
    }

    /// Picture-in-picture for the video showing now, if there is one.
    pub fn enter_pip(&self) {
        if !self.window.get_pip() && self.has_video() {
            self.toggle_pip();
        }
    }

    /// Picture-in-picture once the file that is opening shows its video;
    /// forgotten if it ends first (it had no video, or failed to open).
    pub fn pip_when_video(&self) {
        if !self.window.get_pip() {
            self.pip_pending.set(PipPending::Asked);
        }
    }

    pub fn has_video(&self) -> bool {
        self.state.borrow().has_video()
    }

    pub fn window(&self) -> &PlayerWindow {
        &self.window
    }

    /// Runs an mpv command for a dialog or another window.
    pub fn run_mpv_command(&self, args: &[&str]) {
        if self.is_running() {
            self.player().command(args);
        }
    }

    pub fn audio_devices(&self) -> Vec<(String, String)> {
        self.state
            .borrow()
            .audio_devices
            .iter()
            .map(|device| (device.name.clone(), device.description.clone()))
            .collect()
    }

    /// The playlist as (title, path) pairs, for Save Playlist: only the
    /// entries that may open again elsewhere, since the file saved opens as
    /// the user's own playlist (see `reopenable_entries`).
    pub fn playlist_paths(&self) -> Vec<(String, String)> {
        let links = self.app().link_sources();
        let state = self.state.borrow();
        reopenable_entries(&state.playlist, &links)
            .into_iter()
            .map(|entry| (self.entry_label(entry), entry.filename.clone()))
            .collect()
    }

    fn entry_label_with(
        &self,
        entry: &PlaylistEntry,
        history: Option<&crate::app::HistoryLookup>,
    ) -> String {
        if session::parse_entry(&entry.filename).is_some()
            && let Some(title) = self.app().entry_title_with(&entry.filename, history)
        {
            return title;
        }
        if let Some(title) = self.app().youtube().title_of(&entry.filename) {
            return title;
        }
        entry.label()
    }

    /// A playlist entry's name: a Jellyfin item's title, as the library or
    /// the history knows it, a video's from the YouTube section, and otherwise
    /// as `PlaylistEntry::label` has it.
    fn entry_label(&self, entry: &PlaylistEntry) -> String {
        self.entry_label_with(entry, None)
    }

    /// What a file is called in messages: a Jellyfin item by its title.
    fn display_name(&self, path: &str) -> String {
        if session::parse_entry(path).is_some()
            && let Some(title) = self.app().entry_title(path)
        {
            return title;
        }
        if let Some(title) = self.app().youtube().title_of(path) {
            return title;
        }
        if path.is_empty() {
            String::from("the file")
        } else {
            file_name(path)
        }
    }

    // ---- Setup ----------------------------------------------------------

    fn apply_preferences(&self) {
        self.apply_interface_preferences();
        let prefs = self.app().prefs();
        self.window.set_float_on_top(prefs.always_on_top);
        if prefs.always_on_top {
            self.player().set("ontop", true);
        }
    }

    /// Copies the interface preferences into the window; safe to repeat
    /// whenever they change.
    pub fn apply_interface_preferences(&self) {
        let app = self.app();
        let prefs = app.prefs();
        let platform = self.window.global::<Platform>();
        platform.set_macos(cfg!(target_os = "macos"));
        platform.set_windows(cfg!(target_os = "windows"));
        platform.set_custom_titlebar(prefs.custom_titlebar());
        platform.set_overlay_titlebar(prefs.custom_titlebar() || prefs.transparent_titlebar());
        platform.set_can_float(crate::platform::windows_float());
        platform.set_version(env!("CARGO_PKG_VERSION").into());

        let ui = self.window.global::<Prefs>();
        ui.set_show_remaining_time(prefs.show_remaining_time);
        ui.set_show_chapter_marks(prefs.show_chapter_marks);
        ui.set_osc_timeout((prefs.osc_timeout.max(0.5) * 1000.0) as i64);
        ui.set_osd_timeout((prefs.osd_timeout.max(0.3) * 1000.0) as i64);
        ui.set_osd_font_size(if prefs.osd_enabled {
            prefs.osd_font_size
        } else {
            0.0
        });
        ui.set_arrow_action(prefs.arrow_action.clone().into());
        ui.set_toolbar_buttons(string_model(&prefs.toolbar_buttons));
        ui.set_toolbar_music(prefs.toolbar_buttons.iter().any(|button| button == "music"));
        ui.set_single_click(prefs.single_click.clone().into());
        ui.set_double_click(prefs.double_click.clone().into());
        ui.set_right_click(prefs.right_click.clone().into());
        ui.set_middle_click(prefs.middle_click.clone().into());
        ui.set_thumbnail_width(prefs.thumbnail_width as f32);
    }

    /// Sets changed mpv options on this window's running core.
    pub fn apply_mpv_options(&self, options: &[(&'static str, String)]) {
        if !self.is_running() {
            return;
        }
        let player = self.player();
        let mut secrets = Vec::new();
        for (name, value) in options {
            if crate::mpv::is_secret_option(name) && !value.is_empty() {
                secrets.push((*name, crate::mpv::Secret(value.as_str().into())));
            } else {
                player.set_quiet(name, value.as_str());
            }
        }
        if !secrets.is_empty() {
            let mpv = self.mpv.clone();
            if let Err(error) =
                std::thread::Builder::new()
                    .name("mpv-secret".into())
                    .spawn(move || {
                        for (name, value) in secrets {
                            if let Err(error) = mpv.set_property_secret(name, &value) {
                                log::warn!("{error}");
                            }
                        }
                    })
            {
                log::warn!("could not apply secret mpv options: {error}");
            }
        }
    }

    /// Sets Patina's `script-opts` entries on this window's running core
    /// asynchronously (`Player::set_hook_options_async`).
    pub fn apply_hook_options(&self, entries: &[(String, String)]) {
        if self.is_running() {
            let observed = self.state.borrow().script_opts.clone();
            self.player()
                .set_hook_options_async(observed.as_deref(), entries);
        }
    }

    fn attach_video(self: &Rc<Self>) -> Result<(), String> {
        if !crate::video::software::enabled() {
            match crate::video::attach(&self.window, self.mpv.clone(), self.video_hooks()) {
                Ok(()) => return Ok(()),
                // Slint found no OpenGL when it made the window and draws it
                // with its software renderer instead, which has no notifier.
                Err(slint::SetRenderingNotifierError::Unsupported) => {
                    log::warn!("the window is drawn without OpenGL; drawing video in software");
                }
                Err(error) => {
                    return Err(format!("could not attach the video renderer: {error:?}"));
                }
            }
        }
        let (width, height) = self.video_size();
        let video = crate::video::software::SoftwareVideo::start(
            self.mpv.clone(),
            width,
            height,
            self.video_hooks(),
        )?;
        *self.software_video.borrow_mut() = Some(video);
        Ok(())
    }

    fn video_hooks(self: &Rc<Self>) -> crate::video::Hooks {
        let ready = Rc::downgrade(self);
        let frame = self.window.as_weak();
        let target = self.window.as_weak();
        let error = self.window.as_weak();
        crate::video::Hooks {
            set_frame: Box::new(move |image| {
                if let Some(window) = frame.upgrade() {
                    window.global::<Playback>().set_video_frame(image);
                }
            }),
            target_size: Box::new(move || target.upgrade().and_then(|window| video_area(&window))),
            ready: Box::new(move || {
                if let Some(controller) = ready.upgrade() {
                    controller.on_renderer_ready();
                }
            }),
            error: Box::new(move |message| {
                if let Some(window) = error.upgrade() {
                    window.set_error(message.into());
                }
            }),
        }
    }

    /// The size mpv draws at, in physical pixels.
    fn video_size(&self) -> (u32, u32) {
        video_area(&self.window).unwrap_or_else(|| {
            let size = self.window.window().size();
            (size.width, size.height)
        })
    }

    fn resize_software_video(&self) {
        if let Some(video) = &*self.software_video.borrow() {
            let (width, height) = self.video_size();
            video.resize(width, height);
        }
    }

    fn on_renderer_ready(&self) {
        self.ready.set(true);
        self.window.global::<Playback>().set_ready(true);
        let pending: Vec<_> = self.pending_open.borrow_mut().drain(..).collect();
        self.idle_size
            .set(self.idle_size.get().opened_with(!pending.is_empty()));
        for (sources, placement) in pending {
            self.load(&sources, placement);
        }
    }

    fn spawn_event_pump(self: &Rc<Self>, events: async_channel::Receiver<Vec<Event>>) {
        let weak = Rc::downgrade(self);
        let spawned = slint::spawn_local(async move {
            while let Ok(batch) = events.recv().await {
                let Some(controller) = weak.upgrade() else {
                    break;
                };
                if !controller.is_running() {
                    break;
                }
                controller.handle_events(batch);
            }
        });
        if let Err(error) = spawned {
            log::error!("could not start the event pump: {error}");
        }
    }

    // ---- Opening media --------------------------------------------------

    /// Opens sources, replacing the playlist unless `append` is set.
    pub fn open(&self, sources: Vec<String>, append: bool) {
        let placement = if append {
            Placement::Append
        } else {
            Placement::Replace
        };
        self.open_at(sources, placement);
    }

    /// Opens sources in place of the playlist and in their order, playing
    /// from the one at `start` (those before it are in the playlist too,
    /// before it), with the playlist's Shuffle off: the library's Play of
    /// an album, or of one of its songs.
    pub fn open_from(&self, sources: Vec<String>, start: usize) {
        self.open_at(sources, Placement::InOrder(start));
    }

    /// Plays videos from the YouTube section, in their list's order from the
    /// one at `start`. When they end the window goes back to the section, which
    /// has stayed where it was, under them.
    pub fn play_from_section(&self, sources: Vec<String>, start: usize) {
        self.section_list.borrow_mut().clone_from(&sources);
        self.open_at(sources, Placement::Section(start));
    }

    /// Opens something from the history, in place of the playlist. A video the
    /// YouTube section sent goes the way it went then, with none of the user's
    /// yt-dlp options: they can hold cookies, and the section has no account.
    /// Reached from Recent, this is too easy to do without meaning to.
    pub fn open_again(&self, path: String) {
        if self.app().came_from_section(&path) {
            self.play_from_section(vec![path], 0);
        } else {
            self.open(vec![path], false);
        }
    }

    /// The preferences now name another yt-dlp, or none.
    pub fn yt_dlp_changed(&self) {
        if let Some(youtube) = self.youtube() {
            youtube.tool_changed();
        }
    }

    /// Opens sources in place of the playlist in a random order, with the
    /// playlist's Shuffle on: the library's Shuffle.
    pub fn open_shuffled(&self, sources: Vec<String>) {
        self.open_at(sources, Placement::Shuffled);
    }

    fn open_at(&self, sources: Vec<String>, placement: Placement) {
        // A closed window has no player to load into, and something that
        // finished after it closed (a dialog it showed) may still ask.
        if sources.is_empty() || self.closed.get() {
            return;
        }
        if placement != Placement::Append {
            self.opens.set(self.opens.get() + 1);
            self.from_section
                .set(matches!(placement, Placement::Section(_)));
        }
        if self.ready.get() {
            self.load(&sources, placement);
        } else {
            self.pending_open.borrow_mut().push((sources, placement));
        }
    }

    /// Where Play Next and Add to Queue from this window's library go: the
    /// window used last of those with something to play, since the
    /// library shows only while this one has nothing. None when no other
    /// has anything.
    pub fn queue_window(&self) -> Option<Rc<PlayerController>> {
        self.app.upgrade()?.queue_window(self)
    }

    /// Counts the times the window was focused, in the order of all the
    /// windows': the window with the highest was used last.
    pub fn set_focus_serial(&self, serial: u64) {
        self.focus_serial.set(serial);
    }

    pub fn focus_serial(&self) -> u64 {
        self.focus_serial.get()
    }

    /// Adds sources to the playlist: right after the file playing with
    /// `next`, otherwise at the end. A window with nothing to play opens
    /// them as a new playlist (`queueing`).
    pub fn queue(&self, sources: Vec<String>, next: bool) {
        let playing = usize::try_from(self.state.borrow().playlist_pos).ok();
        match queueing(self.is_idle(), next && self.ready.get(), playing) {
            Queueing::Open => self.open(sources, false),
            Queueing::After(at) => {
                let player = self.player();
                for (index, mode, place) in queue_steps(sources.len(), at) {
                    loadfile(&player, &sources[index], mode, place);
                }
            }
            Queueing::End => self.open(sources, true),
        }
    }

    fn library(&self) -> Option<Rc<crate::jellyfin::library::LibraryController>> {
        self.library.borrow().clone()
    }

    fn youtube(&self) -> Option<Rc<crate::youtube::view::YouTubeController>> {
        self.youtube.borrow().clone()
    }

    /// How many times the playlist was replaced so far (see `opens`).
    pub fn opened(&self) -> u64 {
        self.opens.get()
    }

    fn load(&self, sources: &[String], placement: Placement) {
        let append = placement == Placement::Append;
        self.remember_idle_size();
        if sources.iter().any(|source| util::is_web(source)) {
            self.app().ytdl_current();
        }
        let player = self.player();
        self.load_asked.set(true);
        if !append {
            self.save_place(&player);
            self.has_fitted.set(false);
        }
        if placement == Placement::Shuffled {
            // What is left of a playlist that ended.
            player.command(&["playlist-clear"]);
        }
        for (index, mode, place) in load_steps(sources.len(), placement) {
            loadfile(&player, &sources[index], mode, place);
        }
        match placement {
            // Shuffled as the playlist's Shuffle does it, which keeps their
            // order for turning it off again, and only then played: nothing
            // starts loading before.
            Placement::Shuffled => {
                player.set("shuffle", true);
                player.command(&["playlist-shuffle"]);
                player.command(&["playlist-play-index", "0"]);
            }
            Placement::InOrder(_) | Placement::Section(_) => player.set("shuffle", false),
            Placement::Replace | Placement::Append => {}
        }
        if !append {
            player.set("pause", self.app().prefs().pause_when_open);
        }
        drop(player);
        match placement {
            // A list stays out of the history until its videos have played:
            // Recent would otherwise be two hundred videos nobody has seen.
            Placement::Section(start) => {
                if let Some(source) = sources.get(start) {
                    self.app().note_opened(std::slice::from_ref(source), true);
                }
            }
            _ => self.app().note_opened(sources, false),
        }
        self.window.invoke_show_controls();
    }

    // ---- mpv events -----------------------------------------------------

    fn handle_events(&self, batch: Vec<Event>) {
        let mut changed = HashSet::new();
        let mut restarted = false;
        for event in batch {
            match event {
                Event::PropertyChange {
                    userdata, value, ..
                } => {
                    if log::log_enabled!(log::Level::Trace) && userdata != Prop::TimePos as u64 {
                        log::trace!("{:?} = {value:?}", Prop::from_userdata(userdata));
                    }
                    // The last position mpv gave: at a file's end it gives
                    // none, which the state reads as 0.
                    if userdata == Prop::TimePos as u64 {
                        let position = value.as_f64();
                        self.position_known.set(position.is_some());
                        let mut last = self.last_position.get();
                        last.heard(&value);
                        self.last_position.set(last);
                        if let Some(position) = position
                            && self.jellyfin.borrow().is_some()
                        {
                            self.jellyfin_position.set(position.max(0.0));
                        }
                        if let (Some(position), Some(sitting)) =
                            (position, &mut *self.sitting.borrow_mut())
                        {
                            sitting.at(position);
                        }
                    }
                    if userdata == Prop::EofReached as u64 {
                        let mut last = self.last_position.get();
                        last.heard_end(&value);
                        self.last_position.set(last);
                    }
                    if userdata == Prop::Duration as u64
                        && let (Some(duration), Some(sitting)) =
                            (value.as_f64(), &mut *self.sitting.borrow_mut())
                    {
                        sitting.lasts(duration);
                    }
                    if let Some(prop) = Prop::from_userdata(userdata)
                        && self.state.borrow_mut().apply(prop, &value)
                    {
                        changed.insert(prop);
                        if prop == Prop::Idle && !self.state.borrow().idle {
                            self.load_asked.set(false);
                        }
                    }
                }
                Event::StartFile { .. } => {
                    if self.pip_pending.get() == PipPending::Asked {
                        self.pip_pending.set(PipPending::Opening);
                    }
                    self.track.set(self.track.get() + 1);
                    self.ytdl_request.borrow_mut().take();
                    self.last_position.set(LastPosition::default());
                    self.reset_thumbnails();
                    self.set_online(None);
                    self.reset_segments();
                    self.clear_lyrics(true);
                    self.window
                        .global::<Media>()
                        .set_video_versions(ModelRc::new(VecModel::default()));
                    self.jellyfin_tracks.set(false);
                    self.jellyfin_seeked.set(false);
                    self.jellyfin_start_pending.set(false);
                    self.jellyfin_stopping.set(false);
                    self.hook_failure.borrow_mut().take();
                    self.loading.set(true);
                    changed.insert(Prop::PausedForCache);
                    self.crop_index.set(0);
                    self.window.set_error(SharedString::new());
                    let resize = self.app().prefs().resize_window;
                    self.fit_pending.set(match resize {
                        ResizeWindow::Always => true,
                        ResizeWindow::OnOpen => !self.has_fitted.get(),
                        ResizeWindow::Never => false,
                    });
                }
                Event::FileLoaded => {
                    self.loading.set(false);
                    changed.insert(Prop::PausedForCache);
                    self.reapply_audio_filters();
                    self.jellyfin_loaded();
                    self.start_sitting();
                    if self.jellyfin.borrow().is_some() {
                        // Whether it is music is the server's to say, which
                        // the window knows only now.
                        changed.insert(Prop::TrackList);
                    } else {
                        self.clear_lyrics(false);
                    }
                    let state = self.state.borrow();
                    // mpv may not have said the title it was given yet.
                    let title = match &*self.jellyfin.borrow() {
                        Some(playing) => playing.title.clone(),
                        None => self
                            .section_title(&state.path)
                            .unwrap_or_else(|| state.title.clone()),
                    };
                    let section =
                        self.from_section.get() && self.section_list.borrow().contains(&state.path);
                    self.app()
                        .record_history(&state.path, &title, state.duration, section);
                    // A Jellyfin item's stream is the server's, which mpv's
                    // yt-dlp hook leaves alone.
                    if util::is_url(&state.path) && self.jellyfin.borrow().is_none() {
                        let track = self.track.get();
                        *self.ytdl_request.borrow_mut() = Some((track, state.path.clone()));
                        self.request_property(
                            REPLY_YTDL_BASE | (track & REPLY_YTDL_MASK),
                            "user-data/mpv/ytdl/json-subprocess-result/stdout",
                        );
                    }
                    let message = self
                        .quality_message
                        .take()
                        .filter(|(path, ..)| *path == state.path);
                    drop(state);
                    if let Some((_, title, label)) = message {
                        self.show_osd(title, &label, None);
                    }
                    if let Some(this) = self.this.upgrade() {
                        this.search_online_automatically();
                    }
                }
                // mpv replaced the entry, with the folder's files when it
                // makes a playlist of them; the file itself plays on.
                Event::EndFile {
                    reason: EndFileReason::Redirect,
                    ..
                } => {}
                Event::EndFile { reason, error, .. } => {
                    let opened = !self.loading.replace(false);
                    self.ytdl_request.borrow_mut().take();
                    self.load_asked.set(false);
                    if self.pip_pending.get() == PipPending::Opening {
                        self.pip_pending.set(PipPending::No);
                    }
                    changed.insert(Prop::PausedForCache);
                    // A file that never opened (a Jellyfin item while
                    // signed out, a drive not mounted) keeps where History
                    // says it was. One that reached its end opens again at
                    // its start, as mpv writes no watch-later file for it.
                    if opened {
                        let state = self.state.borrow();
                        let position = self.last_position.get().at_end(reason);
                        self.app()
                            .update_history(&state.path, position, state.duration);
                    }
                    let failure = self.jellyfin_ended();
                    self.end_sitting();
                    if reason == EndFileReason::Error {
                        let path = self.state.borrow().path.clone();
                        let name = self.display_name(&path);
                        let hook = self.hook_failure.borrow_mut().take();
                        if self.from_section.get() {
                            let mpv_said = error.map(|error| error.description());
                            self.section_video_failed(&name, hook, mpv_said);
                        } else {
                            // Only its one address: what yt-dlp says of other
                            // sites isn't in these words.
                            let named = hook
                                .filter(|_| VideoId::from_watch_url(&path).is_some())
                                .map(|hook| hook.said());
                            let detail = failure
                                .or(named)
                                .or_else(|| error.map(|error| error.description()))
                                .unwrap_or_default();
                            self.show_load_error(format!("Could not open {name}\n{detail}"));
                        }
                    }
                }
                Event::Log(message) => self.hook_said(&message.text),
                Event::Seek => {
                    if self.user_acted() {
                        self.osd_seek();
                    }
                    if self.jellyfin.borrow().is_some() {
                        self.jellyfin_seeked.set(true);
                    }
                    if let Some(sitting) = &mut *self.sitting.borrow_mut() {
                        sitting.seeked();
                    }
                }
                Event::PlaybackRestart => {
                    restarted = true;
                    if self.jellyfin_seeked.replace(false)
                        && !self.jellyfin_at_end.get()
                        && !self.jellyfin_start_pending.get()
                    {
                        self.jellyfin_changed_now();
                    }
                    // A seek finished (or playback began): tell the media
                    // controls where playback is now.
                    if let Some(app) = self.app.upgrade()
                        && app.is_media_target(self)
                    {
                        app.media_position(self.state.borrow().position, true);
                    }
                }
                Event::CommandReply { userdata, result }
                    if crate::media_info::is_reply(userdata) =>
                {
                    self.app().media_info_reply(userdata, result);
                }
                Event::CommandReply { userdata, result } => match (userdata, result) {
                    (REPLY_SHOW_TEXT, Ok(node)) => {
                        if let Some(text) = node.as_str() {
                            self.show_osd(text, "", None);
                        }
                    }
                    (REPLY_SCREENSHOT, Ok(_)) => {
                        let dir = self.app().prefs().screenshot_dir();
                        self.show_osd("Screenshot Saved", &dir.to_string_lossy(), None);
                    }
                    (player::REPLY_QUIET, _) => {}
                    (_, Err(error)) => {
                        log::warn!("{error}");
                        self.show_osd(&error.description(), "", None);
                    }
                    _ => {}
                },
                Event::SetPropertyReply {
                    result: Err(error), ..
                } => log::warn!("{error}"),
                Event::Shutdown => {
                    // mpv quit by itself (the `quit` command, or a script).
                    self.close();
                    return;
                }
                Event::GetPropertyReply { userdata, result }
                    if (userdata & REPLY_YTDL_BASE) != 0
                        && !crate::media_info::is_reply(userdata)
                        && userdata < crate::inspector::REPLY_BASE =>
                {
                    let reply_track = userdata & REPLY_YTDL_MASK;
                    let matches_current = reply_track == (self.track.get() & REPLY_YTDL_MASK)
                        && self.ytdl_request.borrow().as_ref().is_some_and(
                            |(req_track, req_path)| {
                                (*req_track & REPLY_YTDL_MASK) == reply_track
                                    && *req_path == self.state.borrow().path
                            },
                        );
                    if matches_current {
                        let json = result
                            .ok()
                            .and_then(|(_, json)| json.as_str().map(str::to_owned));
                        if let Some(title) = json.as_deref().and_then(ytdl::title) {
                            self.title_from_ytdl(&title);
                        }
                        let media = json.as_deref().and_then(ytdl::Media::parse).map(Rc::new);
                        self.set_online(media);
                    }
                }
                Event::GetPropertyReply {
                    userdata: REPLY_AUDIO_DEVICES,
                    result,
                } => match result {
                    Ok((_, value)) => {
                        if self.state.borrow_mut().apply(Prop::AudioDeviceList, &value) {
                            changed.insert(Prop::AudioDeviceList);
                            if let Some(app) = self.app.upgrade() {
                                // Deferred: the app may be borrowing its
                                // windows right now.
                                Timer::single_shot(Duration::ZERO, move || {
                                    app.audio_devices_changed()
                                });
                            }
                        }
                    }
                    Err(error) => log::debug!("{error}"),
                },
                Event::GetPropertyReply { userdata, result }
                    if crate::media_info::is_reply(userdata) =>
                {
                    self.app()
                        .media_info_reply(userdata, result.map(|(_, node)| node));
                }
                Event::GetPropertyReply { userdata, result }
                    if userdata >= crate::inspector::REPLY_BASE =>
                {
                    self.app().inspector_reply(userdata, result);
                }
                Event::Hook {
                    userdata: player::HOOK_LOAD,
                    id,
                    ..
                } => self.before_load(id),
                Event::QueueOverflow => log::warn!("mpv's event queue overflowed"),
                _ => {}
            }
        }
        if self.jellyfin.borrow().is_some() {
            self.jellyfin_changes(&changed);
            // Reported once mpv has said, in this batch, where playback
            // began and what plays: at the file's load it knows neither.
            if restarted && self.jellyfin_start_pending.replace(false) {
                self.jellyfin_started();
                self.check_segments();
            }
        }
        if self.from_section.get() && self.section_video_over(&changed) && self.on_last_entry() {
            self.player().command(&["stop"]);
        }
        if !changed.is_empty() {
            self.sync(&changed);
        }
    }

    fn user_acted(&self) -> bool {
        self.last_user_action
            .get()
            .is_some_and(|at| at.elapsed() < USER_ACTION_WINDOW)
    }

    fn mark_user_action(&self) {
        self.last_user_action.set(Some(Instant::now()));
    }

    /// Copies changed state into the interface.
    fn sync(&self, changed: &HashSet<Prop>) {
        let any = |props: &[Prop]| props.iter().any(|prop| changed.contains(prop));

        // Music mode ends with what played, and back comes the welcome
        // screen; the next file decides afresh. Run window-resizing actions
        // outside the `self.state` borrow so synchronous resize events on
        // Windows/macOS cannot re-enter and borrow `self.state` mutably.
        let idle = self.state.borrow().idle;
        if any(&[Prop::Idle]) && idle {
            self.music_override.set(false);
            self.clear_lyrics(false);
            self.leave_music_mode(false);
            self.restore_idle_size();
            // What played may have moved on the server's progress, which
            // the library shows again now; after a Jellyfin item, once the
            // server has taken the report of its end.
            if let Some(library) = self.library() {
                let stopping = self.jellyfin_stopping.get();
                Timer::single_shot(Duration::ZERO, move || library.shown_again(stopping));
            }
            if let Some(youtube) = self.youtube() {
                Timer::single_shot(Duration::ZERO, move || youtube.shown_again());
            }
            self.from_section.set(false);
            self.section_list.borrow_mut().clear();
        }
        if any(&[Prop::TrackList, Prop::Idle]) && !idle {
            self.auto_music_mode();
        }

        let state = self.state.borrow();
        let playback = self.window.global::<Playback>();
        let media = self.window.global::<Media>();
        if any(&[Prop::Idle]) {
            playback.set_has_media(!state.idle);
            if state.idle {
                self.window.set_sidebar_open(false);
            }
        }
        if any(&[Prop::Pause]) {
            playback.set_paused(state.paused);
        }
        if any(&[Prop::Pause, Prop::Idle, Prop::TrackList])
            && let Some(app) = self.app.upgrade()
        {
            // Deferred: the app may be borrowing its window list right now.
            let idle_changed = any(&[Prop::Idle]);
            Timer::single_shot(Duration::ZERO, move || {
                app.playback_changed();
                // The media controls follow a window that has something
                // to play over one that has nothing.
                if idle_changed {
                    app.retarget_media();
                }
            });
        }
        // The Media Info window reads again what it shows. Deferred, as the
        // app may be borrowing its windows right now.
        if any(&[
            Prop::Idle,
            Prop::Path,
            Prop::MediaTitle,
            Prop::Metadata,
            Prop::TrackList,
            Prop::Vid,
            Prop::Aid,
            Prop::Sid,
            Prop::VideoParams,
            Prop::AudioParams,
        ]) && let (Some(app), Some(this)) = (self.app.upgrade(), self.this.upgrade())
        {
            Timer::single_shot(Duration::ZERO, move || app.media_changed(&this));
        }
        if any(&[Prop::PausedForCache, Prop::CacheBuffering, Prop::Idle]) {
            playback.set_buffering(!state.idle && (state.paused_for_cache || self.loading.get()));
            playback.set_buffering_percent(state.cache_buffering as i32);
        }
        if any(&[Prop::PausedForCache, Prop::Path, Prop::Idle]) {
            // A Jellyfin item opens once its server has answered.
            let waiting = session::parse_entry(&state.path)
                .filter(|_| self.loading.get() && !state.idle)
                .and_then(|(server, _)| self.app().jellyfin().server(server))
                .map(|server| format!("Waiting for {}…", server.name))
                .or_else(|| {
                    // yt-dlp's answer takes seconds, longer on a bad day.
                    (self.from_section.get()
                        && self.loading.get()
                        && !state.idle
                        && util::is_url(&state.path))
                    .then(|| "Waiting for YouTube…".to_owned())
                })
                .unwrap_or_default();
            playback.set_loading_text(waiting.into());
        }
        if any(&[Prop::Seekable]) {
            playback.set_seekable(state.seekable);
        }
        if any(&[Prop::TimePos]) {
            playback.set_position(state.position as f32);
            if let Some(app) = self.app.upgrade()
                && app.is_media_target(self)
            {
                app.media_position(state.position, false);
            }
        }
        if any(&[Prop::Duration]) {
            playback.set_duration(state.duration as f32);
        }
        if any(&[Prop::DemuxerCacheTime]) {
            playback.set_cache_end(state.cache_time as f32);
        }
        if any(&[Prop::Volume, Prop::VolumeMax, Prop::Mute]) {
            playback.set_volume(state.volume as f32);
            playback.set_volume_max(state.volume_max as f32);
            playback.set_muted(state.muted);
        }
        if any(&[Prop::Speed]) {
            playback.set_speed(state.speed as f32);
        }
        if any(&[Prop::MediaTitle, Prop::Path]) {
            // Like IINA, local files are titled by their file name. A
            // Jellyfin item by its own, which mpv has only once the load
            // hook has asked the server: before, it would show the item's
            // id.
            let jellyfin = session::parse_entry(&state.path)
                .and_then(|_| self.app().entry_title(&state.path))
                .or_else(|| self.section_title(&state.path));
            let title = if let Some(title) = jellyfin {
                title
            } else if state.path.is_empty() || util::is_url(&state.path) {
                state.title.clone()
            } else {
                file_name(&state.path)
            };
            playback.set_title(title.into());
            playback.set_path(state.path.clone().into());
        }
        if any(&[Prop::Path, Prop::Idle]) {
            self.show_watch_later(&state);
        }
        if any(&[Prop::VideoParams, Prop::TrackList, Prop::Idle]) {
            playback.set_has_video(state.has_video() && !state.is_audio_only());
            playback.set_audio_only(state.is_audio_only());
        }
        if any(&[Prop::VideoParams, Prop::TrackList, Prop::Idle, Prop::Vid])
            && let Some(picture) = state.picture_aspect()
        {
            // Music mode keeps its cover to sensible shapes; mpv letterboxes
            // anything beyond them.
            let aspect = picture.unwrap_or(1.0).clamp(0.5, 4.0) as f32;
            let resize = playback.get_has_picture() != picture.is_some()
                || (playback.get_picture_aspect() - aspect).abs() > 0.001;
            playback.set_has_picture(picture.is_some());
            playback.set_picture_aspect(aspect);
            if resize {
                self.resize_music_later();
            }
        }
        if any(&[
            Prop::MediaTitle,
            Prop::Metadata,
            Prop::ChapterList,
            Prop::Chapter,
            Prop::ChapterMetadata,
        ]) {
            let (title, artist, album) = state.music_metadata();
            playback.set_music_title(title.into());
            playback.set_artist(artist.into());
            playback.set_album(album.into());
        }
        if any(&[Prop::ChapterList]) {
            let marks: Vec<f32> = state
                .chapters
                .iter()
                .map(|chapter| chapter.time as f32)
                .collect();
            playback.set_chapter_marks(ModelRc::new(VecModel::from(marks)));
        }
        if any(&[Prop::LoopFile, Prop::LoopPlaylist, Prop::Shuffle]) {
            playback.set_loop_file(state.loop_file);
            playback.set_loop_playlist(state.loop_playlist);
            playback.set_shuffle(state.shuffle);
        }
        if any(&[Prop::AbLoopA, Prop::AbLoopB]) {
            playback.set_ab_a(state.ab_loop_a.map_or(-1.0, |a| a as f32));
            playback.set_ab_b(state.ab_loop_b.map_or(-1.0, |b| b as f32));
        }
        if any(&[Prop::VideoAspectOverride]) {
            playback.set_aspect_index(aspect_index(state.aspect_override));
        }
        if any(&[Prop::VideoCrop, Prop::VideoParams]) {
            playback.set_crop_index(if state.crop.is_empty() {
                0
            } else {
                self.crop_index.get() as i32
            });
        }
        if any(&[Prop::VideoRotate]) {
            playback.set_rotation(state.rotate as i32);
        }
        if any(&[Prop::VideoFilters]) {
            playback.set_flipped(
                state
                    .video_filters
                    .iter()
                    .any(|filter| filter.label == "patina-flip"),
            );
            playback.set_mirrored(
                state
                    .video_filters
                    .iter()
                    .any(|filter| filter.label == "patina-mirror"),
            );
        }
        if any(&[Prop::Deinterlace, Prop::Hwdec, Prop::HwdecCurrent]) {
            playback.set_deinterlace(state.deinterlace);
            playback.set_hwdec(state.hwdec != "no");
            playback.set_hwdec_current(match state.hwdec_current.as_str() {
                "" if state.idle => SharedString::new(),
                "" | "no" => "software".into(),
                other => other.into(),
            });
        }
        if any(&[
            Prop::Brightness,
            Prop::Contrast,
            Prop::Saturation,
            Prop::Gamma,
            Prop::Hue,
        ]) {
            playback.set_brightness(state.brightness as i32);
            playback.set_contrast(state.contrast as i32);
            playback.set_saturation(state.saturation as i32);
            playback.set_gamma(state.gamma as i32);
            playback.set_hue(state.hue as i32);
        }
        if any(&[
            Prop::VideoParams,
            Prop::VideoCodec,
            Prop::EstimatedVfFps,
            Prop::ContainerFps,
        ]) {
            playback.set_video_info(video_info(&state).into());
        }
        if any(&[Prop::AudioParams, Prop::AudioCodecName]) {
            playback.set_audio_info(audio_info(&state).into());
        }
        if any(&[Prop::AudioDelay]) {
            playback.set_audio_delay(state.audio_delay as f32);
        }
        if any(&[
            Prop::SubDelay,
            Prop::SecondarySubDelay,
            Prop::SubScale,
            Prop::SubPos,
            Prop::SubVisibility,
            Prop::SecondarySubVisibility,
        ]) {
            playback.set_sub_delay(state.sub_delay as f32);
            playback.set_secondary_sub_delay(state.secondary_sub_delay as f32);
            playback.set_sub_scale(state.sub_scale as f32);
            playback.set_sub_pos(state.sub_pos as f32);
            playback.set_sub_visible(state.sub_visible);
            playback.set_secondary_sub_visible(state.secondary_sub_visible);
        }

        if any(&[Prop::Duration])
            && !any(&[Prop::Playlist, Prop::PlaylistPos])
            && let Ok(index) = usize::try_from(state.playlist_pos)
            && let Some(entry) = state.playlist.get(index)
            && index < self.playlist_model.row_count()
        {
            let (item, duration) = self.playlist_item_with(index, entry, None, None);
            self.playlist_model.set_row_data(index, item);
            self.playlist_durations.borrow_mut().set(index, duration);
            self.update_playlist_summary(&state);
        }
        if any(&[Prop::Playlist, Prop::PlaylistPos]) {
            self.update_playlist_rows(&state);
            media.set_playlist_pos(state.playlist_pos as i32);
        }
        if any(&[
            Prop::TrackList,
            Prop::Vid,
            Prop::Aid,
            Prop::Sid,
            Prop::SecondarySid,
        ]) {
            media.set_video_tracks(track_model(&state, TrackKind::Video, false, false));
            media.set_audio_tracks(self.audio_track_model(&state));
            media.set_sub_tracks(self.sub_track_model(&state));
            media.set_secondary_sub_tracks(track_model(&state, TrackKind::Sub, true, true));
            media.set_downloaded_subtitle(self.downloaded_subtitle(&state).is_some());
        }
        if any(&[Prop::ChapterList, Prop::Chapter]) {
            let chapters: Vec<ChapterItem> = state
                .chapters
                .iter()
                .enumerate()
                .map(|(index, chapter)| ChapterItem {
                    title: chapter.title.clone().into(),
                    time: chapter.time as f32,
                    time_text: format_time(chapter.time).into(),
                    current: index as i64 == state.chapter,
                })
                .collect();
            media.set_chapters(ModelRc::new(VecModel::from(chapters)));
            media.set_chapter(state.chapter as i32);
        }
        if any(&[Prop::AudioDeviceList, Prop::AudioDevice]) {
            let devices: Vec<DeviceItem> = state
                .audio_devices
                .iter()
                .map(|device| DeviceItem {
                    name: device.name.clone().into(),
                    description: if device.description.is_empty() {
                        device.name.clone()
                    } else {
                        device.description.clone()
                    }
                    .into(),
                    selected: device.name == state.audio_device,
                })
                .collect();
            media.set_audio_devices(ModelRc::new(VecModel::from(devices)));
        }

        if any(&[
            Prop::Duration,
            Prop::VideoParams,
            Prop::Path,
            Prop::TrackList,
        ]) {
            self.maybe_start_thumbnails(&state);
        }
        if any(&[
            Prop::Idle,
            Prop::Pause,
            Prop::MediaTitle,
            Prop::Path,
            Prop::Metadata,
            Prop::Duration,
            Prop::Speed,
            Prop::Volume,
            Prop::LoopFile,
            Prop::LoopPlaylist,
            Prop::Shuffle,
            Prop::Playlist,
            Prop::PlaylistPos,
            Prop::Seekable,
            Prop::TrackList,
            Prop::ChapterList,
            Prop::Chapter,
            Prop::ChapterMetadata,
        ]) && let Some(app) = self.app.upgrade()
            && app.is_media_target(self)
        {
            app.publish_now_playing(self.now_playing(&state));
        }

        let fullscreen = state.fullscreen;
        let ontop = state.ontop;
        let has_video = state.video.is_some();
        let window_scale = state.window_scale;
        // Drop the borrow before changing window state (fullscreen, sizing),
        // which may synchronously dispatch WindowEvent::Resized.
        drop(state);

        // mpv window properties, driven by key bindings such as "cycle fullscreen".
        if any(&[Prop::Fullscreen]) && self.window.window().is_fullscreen() != fullscreen {
            if self.in_music_mode() && fullscreen {
                // Music mode has no full screen, as IINA's mini player has none.
                self.player().set("fullscreen", false);
            } else {
                self.window.window().set_fullscreen(fullscreen);
            }
        }
        if any(&[Prop::Ontop]) && self.window.get_float_on_top() != ontop {
            self.window.set_float_on_top(ontop);
        }
        // Music mode sizes the window to the cover rather than fitting it,
        // and has no picture-in-picture or full screen to start in.
        if any(&[Prop::VideoParams]) && self.in_music_mode() {
            // Leaving music mode sizes the window itself.
            if has_video {
                self.fit_pending.set(false);
            }
            if self.pip_pending.get() == PipPending::Opening {
                self.pip_pending.set(PipPending::No);
            }
            self.osd_for_changes(changed);
            return;
        }
        if any(&[Prop::VideoParams]) && self.fit_pending.get() && has_video {
            self.fit_pending.set(false);
            let first = !self.has_fitted.replace(true);
            let prefs = self.app().prefs();
            let scale = match prefs.window_size.as_str() {
                "fit" => f64::INFINITY,
                other => other.parse().unwrap_or(1.0),
            };
            self.fit_to_video(scale, true);
            // Picture-in-picture asked for wins over full screen on open.
            if self.pip_pending.get() == PipPending::Opening {
                self.pip_pending.set(PipPending::No);
                if !self.window.get_pip() {
                    self.toggle_pip();
                }
            } else if first && prefs.fullscreen_when_open && !self.window.window().is_fullscreen() {
                self.player().set("fullscreen", true);
            }
            self.osd_for_changes(changed);
            return;
        }
        // Without a fit to wait for (the window size preference is Never,
        // or the window has fitted once already).
        if any(&[Prop::VideoParams]) && has_video && self.pip_pending.get() == PipPending::Opening {
            self.pip_pending.set(PipPending::No);
            if !self.window.get_pip() {
                self.toggle_pip();
            }
            self.osd_for_changes(changed);
            return;
        }
        if any(&[Prop::WindowScale]) && self.user_acted() {
            self.fit_to_video(window_scale, false);
            self.osd_for_changes(changed);
            return;
        }
        self.osd_for_changes(changed);
    }

    // ---- On-screen display ---------------------------------------------

    pub fn show_osd(&self, text: &str, detail: &str, progress: Option<f64>) {
        let timeout = self.app().prefs().osd_timeout;
        self.show_osd_for(text, detail, progress, timeout);
    }

    /// An OSD message shown for at least `seconds`: one that explains
    /// something, such as a sign-in that won't be kept, can't be read in
    /// the second a playback message lasts.
    pub fn show_message(&self, text: &str, detail: &str, seconds: f32) {
        let timeout = self.app().prefs().osd_timeout.max(seconds);
        self.show_osd_for(text, detail, None, timeout);
    }

    fn show_osd_for(&self, text: &str, detail: &str, progress: Option<f64>, timeout: f32) {
        self.osd_fallback.set(None);
        // Music mode shows its state in its own controls instead.
        if self.in_music_mode() {
            return;
        }
        if !self.app().prefs().osd_enabled {
            return;
        }
        let osd = self.window.global::<Osd>();
        osd.set_text(text.into());
        osd.set_detail(detail.into());
        osd.set_progress(progress.map_or(-1.0, |p| p.clamp(0.0, 1.0) as f32));
        osd.set_visible(true);
        let seconds = if timeout.is_finite() {
            timeout.clamp(0.3, 60.0)
        } else {
            1.5
        };
        let window = self.window.as_weak();
        self.osd_timer.start(
            TimerMode::SingleShot,
            Duration::from_secs_f32(seconds),
            move || {
                if let Some(window) = window.upgrade() {
                    window.global::<Osd>().set_visible(false);
                }
            },
        );
    }

    fn osd_seek(&self) {
        let state = self.state.borrow();
        let progress = (state.duration > 0.0).then(|| state.position / state.duration);
        let text = format!(
            "{} / {}",
            format_time(state.position),
            format_time(state.duration)
        );
        let detail = state
            .current_chapter()
            .map(|chapter| chapter.title.clone())
            .unwrap_or_default();
        drop(state);
        self.show_osd(&text, &detail, progress);
    }

    /// IINA reports user-visible changes in the OSD; so does Patina, for
    /// changes made shortly after a user action.
    fn osd_for_changes(&self, changed: &HashSet<Prop>) {
        if !self.user_acted() {
            return;
        }
        if self.in_music_mode() {
            if changed.contains(&Prop::Volume) || changed.contains(&Prop::Mute) {
                self.window.invoke_show_volume();
            }
            return;
        }
        let state = self.state.borrow();
        let on_off = |on: bool| if on { "On" } else { "Off" };
        let message: Option<(String, String, Option<f64>)> = if changed.contains(&Prop::Mute) {
            Some((
                if state.muted { "Mute" } else { "Unmute" }.into(),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::Volume) {
            Some((
                format!("Volume: {}", state.volume.round()),
                String::new(),
                Some(state.volume / state.volume_max.max(1.0)),
            ))
        } else if changed.contains(&Prop::Pause) && !state.idle {
            Some((
                if state.paused { "Pause" } else { "Resume" }.into(),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::Speed) {
            Some((
                format!("Speed: {}", format_speed(state.speed)),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::AudioDelay) {
            Some((
                format!("Audio Delay: {}", format_delay(state.audio_delay)),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::SubDelay) {
            Some((
                format!("Subtitle Delay: {}", format_delay(state.sub_delay)),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::SecondarySubDelay) {
            Some((
                format!(
                    "Secondary Subtitle Delay: {}",
                    format_delay(state.secondary_sub_delay)
                ),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::SubScale) {
            Some((
                format!("Subtitle Scale: {}", format_speed(state.sub_scale)),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::SubPos) {
            Some((
                format!("Subtitle Position: {}", state.sub_pos.round()),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::SubVisibility) {
            Some((
                if state.sub_visible {
                    "Subtitles Shown"
                } else {
                    "Subtitles Hidden"
                }
                .into(),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::SecondarySubVisibility) {
            Some((
                if state.secondary_sub_visible {
                    "Secondary Subtitles Shown"
                } else {
                    "Secondary Subtitles Hidden"
                }
                .into(),
                String::new(),
                None,
            ))
        // Not as a file stops, when mpv sets every track back: Home, or
        // Stop, would say "Audio: None" over the welcome screen.
        } else if changed.contains(&Prop::Aid) && !state.idle {
            Some(track_osd("Audio", state.selected_track(TrackKind::Audio)))
        } else if changed.contains(&Prop::Sid) && !state.idle {
            Some(track_osd("Subtitle", state.selected_track(TrackKind::Sub)))
        } else if changed.contains(&Prop::SecondarySid) && !state.idle {
            let track = state
                .secondary_sid
                .and_then(|id| state.tracks(TrackKind::Sub).find(|t| t.id == id));
            Some(track_osd("Secondary Subtitle", track))
        } else if changed.contains(&Prop::Vid) && !state.idle {
            Some(track_osd("Video", state.selected_track(TrackKind::Video)))
        } else if changed.contains(&Prop::LoopFile) {
            Some((
                format!("Loop File: {}", on_off(state.loop_file)),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::LoopPlaylist) {
            Some((
                format!("Loop Playlist: {}", on_off(state.loop_playlist)),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::Shuffle) {
            Some((
                format!("Shuffle: {}", on_off(state.shuffle)),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::AbLoopA) || changed.contains(&Prop::AbLoopB) {
            Some(match (state.ab_loop_a, state.ab_loop_b) {
                (Some(a), Some(b)) => (
                    format!("A-B Loop: {} → {}", format_time(a), format_time(b)),
                    String::new(),
                    None,
                ),
                (Some(a), None) => (
                    format!("A-B Loop: A = {}", format_time(a)),
                    String::new(),
                    None,
                ),
                _ => ("A-B Loop: Off".into(), String::new(), None),
            })
        } else if changed.contains(&Prop::Chapter) {
            state.current_chapter().map(|chapter| {
                (
                    format!("Chapter: {}", chapter.title),
                    format_time(chapter.time),
                    None,
                )
            })
        } else if changed.contains(&Prop::VideoRotate) {
            Some((format!("Rotation: {}°", state.rotate), String::new(), None))
        } else if changed.contains(&Prop::VideoAspectOverride) {
            let label = match aspect_index(state.aspect_override) {
                -1 => format!("{:.2}:1", state.aspect_override),
                index => {
                    ["Default", "4:3", "16:9", "16:10", "21:9", "5:4"][index as usize].to_owned()
                }
            };
            Some((format!("Aspect Ratio: {label}"), String::new(), None))
        } else if changed.contains(&Prop::Deinterlace) {
            Some((
                format!("Deinterlace: {}", on_off(state.deinterlace)),
                String::new(),
                None,
            ))
        } else if changed.contains(&Prop::Hwdec) {
            Some((
                format!("Hardware Decoding: {}", on_off(state.hwdec != "no")),
                String::new(),
                None,
            ))
        } else {
            [
                (Prop::Brightness, "Brightness", state.brightness),
                (Prop::Contrast, "Contrast", state.contrast),
                (Prop::Saturation, "Saturation", state.saturation),
                (Prop::Gamma, "Gamma", state.gamma),
                (Prop::Hue, "Hue", state.hue),
            ]
            .into_iter()
            .find(|(prop, ..)| changed.contains(prop))
            .map(|(_, name, value)| {
                (
                    format!("{name}: {value}"),
                    String::new(),
                    Some((value as f64 + 100.0) / 200.0),
                )
            })
        };
        drop(state);
        if let Some((text, detail, progress)) = message {
            self.show_osd(&text, &detail, progress);
        }
    }

    // ---- Interface callbacks -------------------------------------------

    fn wire_callbacks(self: &Rc<Self>) {
        let actions = self.window.global::<Actions>();

        macro_rules! handler {
            ($method:ident, |$this:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                actions.$method(move |$($arg),*| {
                    if let Some($this) = weak.upgrade() {
                        $body
                    } else {
                        Default::default()
                    }
                });
            }};
        }

        handler!(on_mpv, |this, args| {
            this.mark_user_action();
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            this.run_mpv(&args);
        });
        handler!(on_set, |this, name, value| {
            this.mark_user_action();
            this.player().set(&name, value.as_str());
        });
        handler!(on_patina, |this, action| {
            this.mark_user_action();
            this.run_action(&action);
        });
        handler!(on_seek, |this, time, exact| {
            this.mark_user_action();
            let time = format!("{time:.3}");
            this.player().command_quiet(&[
                "seek",
                &time,
                if exact {
                    "absolute+exact"
                } else {
                    "absolute+keyframes"
                },
            ]);
        });
        handler!(on_key, |this, text, shift, ctrl, alt, meta, _repeat| {
            this.handle_key(&text, shift, ctrl, alt, meta)
        });
        handler!(on_wheel, |this, dx, dy| this.handle_wheel(dx, dy));
        handler!(on_seek_wheel, |this, dx, dy| this
            .wheel_action(dx, dy, "seek", "seek"));
        handler!(on_select_track, |this, kind, id| {
            this.mark_user_action();
            let property = match kind.as_str() {
                "video" => "vid",
                "audio" => "aid",
                _ => "sid",
            };
            if property == "sid" && this.choose_jellyfin_subtitle(id) {
                return;
            }
            // One of the source's audio streams a transcode doesn't carry.
            if property == "aid" && id < 0 {
                if let Some(index) = decode_jellyfin_stream_id(id) {
                    this.choose_jellyfin_audio(index);
                }
                return;
            }
            if id > 0 {
                this.player().set(property, id as i64);
            } else {
                this.player().set(property, "no");
            }
        });
        handler!(on_select_secondary_sub, |this, id| {
            this.mark_user_action();
            if id > 0 {
                this.player().set("secondary-sid", id as i64);
            } else {
                this.player().set("secondary-sid", "no");
            }
        });
        handler!(on_play_index, |this, index| {
            this.mark_user_action();
            this.player()
                .command(&["playlist-play-index", &index.to_string()]);
            this.player().set("pause", false);
        });
        handler!(on_remove_index, |this, index| {
            this.player()
                .command(&["playlist-remove", &index.to_string()]);
        });
        handler!(on_move_index, |this, from, to| {
            this.move_playlist(from as usize, to as usize)
        });
        handler!(on_select_playlist, |this, index, toggle, extend| {
            this.select_playlist(index as usize, toggle, extend)
        });
        handler!(on_playlist_menu, |this, index| this
            .playlist_menu(index as usize));
        handler!(on_chrome_visible, |this, visible| this
            .chrome_visible(visible));
        handler!(on_select_chapter, |this, index| {
            this.mark_user_action();
            this.player().set("chapter", index as i64);
        });
        // By path, not by row: history moves on while a menu shows the
        // rows it had when it opened. A row whose entry has gone since opens
        // nothing, as it can no longer say whether the section sent it.
        handler!(on_open_recent, |this, path| {
            let path = String::from(path);
            if this.app().in_history(&path) {
                if this.has_own_options() {
                    if let Some(window) = this.app().library_window() {
                        window.open_again(path);
                    }
                } else {
                    this.open_again(path);
                }
            }
        });
        handler!(on_remove_recent, |this, path| {
            this.app().remove_from_history(&path);
        });
        handler!(on_set_eq, |this, band, gain| this.set_eq(band, gain));
        handler!(on_activity, |this| this.mark_user_action());
        handler!(on_preview, |this, time| this.show_preview(time as f64));

        let weak = Rc::downgrade(self);
        self.window.on_video_area_changed(move || {
            if let Some(this) = weak.upgrade() {
                this.resize_software_video();
            }
        });

        let weak = Rc::downgrade(self);
        self.window.on_dialog_confirmed(move |kind, text| {
            if let Some(this) = weak.upgrade() {
                this.dialog_confirmed(&kind, text.trim());
            }
        });

        let weak = Rc::downgrade(self);
        self.window.window().on_close_requested(move || {
            if let Some(this) = weak.upgrade() {
                this.close();
            }
            slint::CloseRequestResponse::HideWindow
        });

        let online = self.window.global::<OnlineSubs>();
        let weak = Rc::downgrade(self);
        online.on_search(move |text| {
            if let Some(this) = weak.upgrade() {
                this.search_online(text.to_string(), false);
            }
        });
        let weak = Rc::downgrade(self);
        online.on_download(move |index| {
            if let Some(this) = weak.upgrade() {
                let found = usize::try_from(index)
                    .ok()
                    .and_then(|index| this.online_found.borrow().get(index).cloned());
                if let Some(found) = found {
                    this.download_online(found, false);
                }
            }
        });
    }

    fn wire_window_events(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.window.window().on_winit_window_event(move |_, event| {
            let Some(this) = weak.upgrade() else {
                return EventResult::Propagate;
            };
            keep_keyboard(
                &this.window,
                matches!(event, winit::event::WindowEvent::KeyboardInput { .. }),
            );
            this.fit_new_window();
            this.style_titlebar();
            this.check_window_system();
            this.app().start_media_controls(&this);
            // Once the window is first drawn, which is when the desktop
            // shows it: after Slint draws for this event.
            if matches!(event, winit::event::WindowEvent::RedrawRequested) {
                let raise = this.pending_raise.borrow_mut().take();
                if let Some(token) = raise {
                    let weak = Rc::downgrade(&this);
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        if let Some(this) = weak.upgrade() {
                            this.raise_with(token);
                        }
                    });
                }
            }
            match event {
                winit::event::WindowEvent::HoveredFile(_) => this.window.set_drop_active(true),
                winit::event::WindowEvent::HoveredFileCancelled => {
                    this.window.set_drop_active(false)
                }
                winit::event::WindowEvent::DroppedFile(path) => {
                    this.window.set_drop_active(false);
                    this.queue_drop(path.to_string_lossy().into_owned());
                }
                winit::event::WindowEvent::Resized(size) => {
                    this.check_size(*size);
                    // Slint takes the new size after this.
                    if let Some(video) = &*this.software_video.borrow() {
                        let (width, height) =
                            video_area(&this.window).unwrap_or((size.width, size.height));
                        video.resize(width, height);
                    }
                    // winit tells of no end to a resize by hand: take a
                    // moment without one for it.
                    if this.in_music_mode() {
                        let weak = Rc::downgrade(&this);
                        this.music_snap_timer.start(
                            TimerMode::SingleShot,
                            Duration::from_millis(300),
                            move || {
                                if let Some(this) = weak.upgrade() {
                                    this.snap_music_drawer();
                                }
                            },
                        );
                    }
                    // Keep mpv's fullscreen property in step when the window
                    // manager changes the state itself.
                    let fullscreen = this.window.window().is_fullscreen();
                    if fullscreen != this.state.borrow().fullscreen && this.is_running() {
                        this.state.borrow_mut().fullscreen = fullscreen;
                        this.player().set("fullscreen", fullscreen);
                    }
                    // A maximize music mode asked for is done once winit,
                    // which asks the window manager, says so; Slint takes
                    // the state from winit only after this.
                    let window = this.window.window();
                    if this.maximizing.get()
                        && window.with_winit_window(|window| window.is_maximized()) != Some(false)
                    {
                        this.maximizing.set(false);
                    }
                    // An idle window that was full screen or maximized when
                    // it went idle may be back in a window now, and Home
                    // leaves full screen only as playback stops.
                    if this.is_idle() {
                        this.restore_idle_size();
                    }
                }
                winit::event::WindowEvent::Occluded(true)
                    if this.app().prefs().pause_when_minimized && this.is_running() =>
                {
                    this.player().set("pause", true);
                }
                winit::event::WindowEvent::Focused(true) => this.app().set_active(&this),
                _ => {}
            }
            EventResult::Propagate
        });
    }

    fn queue_drop(self: &Rc<Self>, path: String) {
        self.drops.borrow_mut().push(path);
        // Files of one drop arrive as separate events; take them together.
        let weak = Rc::downgrade(self);
        self.drop_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(60),
            move || {
                if let Some(this) = weak.upgrade() {
                    let paths: Vec<String> = this.drops.borrow_mut().drain(..).collect();
                    this.open_dropped(paths);
                }
            },
        );
    }

    fn open_dropped(&self, mut paths: Vec<String>) {
        if !self.is_running() {
            return;
        }
        paths.sort_by(|a, b| natural_cmp(a, b));
        let (subtitles, media): (Vec<_>, Vec<_>) =
            paths.into_iter().partition(|path| is_subtitle(path));
        if !self.state.borrow().idle {
            for subtitle in &subtitles {
                self.player().command(&["sub-add", subtitle, "select"]);
            }
        }
        if media.is_empty() {
            return;
        }
        if self.has_own_options() {
            self.app().open_sources(media, false);
            return;
        }
        // Dropped with the playlist in view, files join the playlist after
        // the selected rows rather than replacing what plays. (IINA inserts
        // them where they are dropped; winit doesn't report where that is.)
        let playlist_open =
            self.window.get_sidebar_open() && self.window.get_sidebar_tab() == "playlist";
        if playlist_open && !self.state.borrow().idle {
            self.insert_after_selection(&media);
        } else {
            self.open(media, false);
        }
    }

    // ---- Input ----------------------------------------------------------

    fn handle_key(&self, text: &str, shift: bool, ctrl: bool, alt: bool, meta: bool) -> bool {
        if !self.is_running() {
            return false;
        }
        let Some(combo) = KeyCombo::from_event(text, shift, ctrl, alt, meta) else {
            return false;
        };
        let binding = self.app().bindings().get(&combo).cloned();
        let Some(binding) = binding else {
            log::debug!("unbound key {}", combo.label());
            return false;
        };
        self.mark_user_action();
        if self.leaves_item(&combo, &binding) {
            self.player().command(&["stop"]);
            return true;
        }
        match binding {
            Binding::Mpv(commands) => {
                for command in commands {
                    if !self.is_running() {
                        break;
                    }
                    self.run_mpv(&command);
                }
            }
            Binding::Patina(action) => self.run_action(&action),
        }
        true
    }

    /// Whether a key goes back to the library from a Jellyfin item playing
    /// or opening, or to the YouTube section from a video opened there, as
    /// their own Back would: Escape, outside full screen, where as bound by
    /// default it does nothing. Playing from them replaces them, and Stop was
    /// the only way back.
    fn leaves_item(&self, combo: &KeyCombo, binding: &Binding) -> bool {
        let state = self.state.borrow();
        !state.fullscreen
            && !state.idle
            && (session::parse_entry(&state.path).is_some() || self.from_section.get())
            && leaves_full_screen(combo, binding)
    }

    fn handle_wheel(&self, dx: f32, dy: f32) {
        let prefs = self.app().prefs();
        self.wheel_action(dx, dy, &prefs.vertical_scroll, &prefs.horizontal_scroll);
    }

    /// Scrolling with these actions for its two directions.
    fn wheel_action(&self, dx: f32, dy: f32, vertical: &str, horizontal: &str) {
        // Accumulate pixel deltas into notches of 40 logical pixels, so
        // touchpads and wheels step at a similar pace.
        const NOTCH: f32 = 40.0;
        let (mut ax, mut ay) = self.wheel.get();
        ax += dx;
        ay += dy;
        let steps_y = (ay / NOTCH).trunc();
        let steps_x = (ax / NOTCH).trunc();
        ay -= steps_y * NOTCH;
        ax -= steps_x * NOTCH;
        self.wheel.set((ax, ay));
        self.mark_user_action();
        let prefs = self.app().prefs();
        // A step up or to the right is positive: louder, faster, later.
        for (steps, action) in [(steps_y, vertical), (-steps_x, horizontal)] {
            if steps == 0.0 {
                continue;
            }
            match action {
                "volume" => {
                    let delta = format!("{}", steps as f64 * prefs.volume_step);
                    self.player().command_quiet(&["add", "volume", &delta]);
                }
                "speed" => {
                    let factor = format!("{}", 1.1f64.powf(steps as f64));
                    self.player().command_quiet(&["multiply", "speed", &factor]);
                }
                "seek" => {
                    let delta = format!("{}", steps as f64 * prefs.seek_step / 2.0);
                    self.player()
                        .command_quiet(&["seek", &delta, "relative+keyframes"]);
                }
                _ => {}
            }
        }
    }

    /// Runs an mpv command, handling the ones that concern the window.
    fn run_mpv(&self, args: &[String]) {
        if !self.is_running() {
            return;
        }
        let Some(name) = args.iter().find(|arg| !is_command_prefix(arg)) else {
            return;
        };
        let rest: Vec<&str> = args
            .iter()
            .skip_while(|arg| is_command_prefix(arg))
            .skip(1)
            .map(String::as_str)
            .collect();
        match (name.as_str(), rest.as_slice()) {
            ("quit" | "quit-watch-later", _) => self.close(),
            ("show-progress", _) => self.osd_seek(),
            ("stop", _) => {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                self.stop_keeping_place(&args);
            }
            ("show-text", [text, ..]) => {
                if let Err(error) = self
                    .mpv
                    .command_async(REPLY_SHOW_TEXT, &["expand-text", text])
                {
                    log::warn!("{error}");
                }
            }
            ("screenshot" | "screenshot-to-file", _) => {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                if let Err(error) = self.mpv.command_async(REPLY_SCREENSHOT, &args) {
                    log::warn!("{error}");
                }
            }
            ("seek", [amount]) if self.app().prefs().seek_mode == "exact" => {
                self.player().command(&["seek", amount, "relative+exact"]);
            }
            ("set", ["window-scale", scale]) => {
                if let Ok(scale) = scale.parse() {
                    self.fit_to_video(scale, false);
                }
            }
            _ => {
                if let ("add" | "set" | "cycle" | "cycle-values" | "multiply", [property, ..]) =
                    (name.as_str(), rest.as_slice())
                {
                    self.expect_osd(property);
                }
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                self.player().command(&args);
            }
        }
    }

    /// Shows the OSD for `property` shortly, unless its change already did.
    fn expect_osd(&self, property: &str) {
        let Some(prop) = Prop::ALL
            .iter()
            .copied()
            .find(|prop| prop.name() == property)
        else {
            return;
        };
        self.osd_fallback.set(Some(prop));
        let this = self.this.clone();
        self.osd_fallback_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(200),
            move || {
                if let Some(this) = this.upgrade()
                    && let Some(prop) = this.osd_fallback.take()
                {
                    this.osd_for_changes(&HashSet::from([prop]));
                }
            },
        );
    }

    /// Runs a Patina action (from the interface, menus or key bindings).
    pub fn run_action(&self, action: &str) {
        if !self.is_running() {
            return;
        }
        let (name, argument) = action.split_once(' ').unwrap_or((action, ""));
        let argument = argument.trim();
        let app = self.app();
        match name {
            "open-file" => app.open_file_dialog(Some(self), false, false),
            "add-files" => app.open_file_dialog(Some(self), true, false),
            "open-folder" => app.open_file_dialog(Some(self), false, true),
            "open-url" | "add-url" => {
                self.window.set_dialog_text(SharedString::new());
                self.window.set_dialog(name.into());
            }
            "jump-to" => {
                self.window
                    .set_dialog_text(format_time(self.state.borrow().position).into());
                self.window.set_dialog("jump-to".into());
            }
            "about" => self.window.set_dialog("about".into()),
            "show-shortcuts" => {
                let bindings = app.bindings();
                let items: Vec<ShortcutItem> = bindings
                    .iter()
                    .map(|(combo, binding)| ShortcutItem {
                        keys: combo.label().into(),
                        action: binding.describe().into(),
                    })
                    .collect();
                self.window
                    .set_shortcuts(ModelRc::new(VecModel::from(items)));
                self.window.set_dialog("shortcuts".into());
            }
            "new-window" => {
                app.new_window();
            }
            "preferences" => app.open_preferences(),
            "history" => app.open_history(),
            "video-quality" => self.choose_quality(Some(argument), None),
            "video-version" => self.choose_jellyfin_version(argument),
            "skip-segment" => self.skip_segment(),
            "audio-quality" => self.choose_quality(None, Some(argument)),
            "download-video" => self.download_video(),
            "toggle-watch-later" => self.toggle_watch_later(),
            "downloads" => app.open_downloads(),
            "find-online-subtitles" => {
                if let Some(this) = self.this.upgrade() {
                    this.find_online_subtitles();
                }
            }
            "save-downloaded-subtitle" => {
                if let Some(this) = self.this.upgrade() {
                    this.save_downloaded_subtitle();
                }
            }
            "inspector" => app.open_inspector(),
            "media-info" => app.open_media_info(),
            // The library shows only in an idle window: while this one
            // plays, signing in starts in a new window rather than behind
            // the video, where it would come up when the playlist ends.
            "jellyfin-sign-in" => {
                let library = if self.is_idle() && !self.has_own_options() {
                    if let Some(youtube) = self.youtube() {
                        youtube.hide();
                    }
                    self.library()
                } else {
                    app.new_window().and_then(|window| window.library())
                };
                if let Some(library) = library {
                    library.begin_sign_in();
                }
            }
            // The same for the YouTube section.
            "youtube" => {
                let youtube = if self.is_idle() && !self.has_own_options() {
                    self.youtube()
                } else {
                    app.new_window().and_then(|window| window.youtube())
                };
                if let Some(youtube) = youtube {
                    youtube.open();
                }
            }
            // Home, in the title bar, on the controller bar where the title
            // bar isn't over the video (full screen, the system's title bar),
            // and with music mode's window buttons, though not in picture in
            // picture, which has its own two: the library and the YouTube
            // section go, and a file playing stops, which the section or the
            // library it was played from would otherwise come back for. Where
            // it stopped is kept, as when another file takes its place
            // (save_place).
            "welcome" => {
                if let Some(youtube) = self.youtube() {
                    youtube.hide();
                }
                if let Some(library) = self.library() {
                    library.leave();
                }
                // From full screen, where the controller bar has Home, the
                // welcome screen comes back in the window.
                if !self.is_idle() {
                    self.stop_keeping_place(&["stop"]);
                }
            }
            "close-window" => self.close(),
            "quit" => app.quit(),
            "minimize" => self.window.window().set_minimized(true),
            // Music mode has no full screen, as IINA's mini player has none.
            "toggle-fullscreen" if self.in_music_mode() => {}
            "toggle-fullscreen" => {
                let fullscreen = !self.window.window().is_fullscreen();
                self.player().set("fullscreen", fullscreen);
            }
            "toggle-music-mode" => self.toggle_music_mode(),
            "music-layout" => self.music_layout(),
            "music-previous" => {
                // The first entry starts over, as in IINA.
                if self.state.borrow().playlist_pos > 0 {
                    self.player().command(&["playlist-prev"]);
                } else {
                    self.player().command(&["seek", "0", "absolute"]);
                }
            }
            "music-next" => self.player().command(&["playlist-next"]),
            "audio-devices" => self.request_audio_devices(),
            "dismiss-error" => {
                self.error_timer.stop();
                self.window.set_error(SharedString::new());
            }
            "toggle-ontop" => {
                let ontop = !self.window.get_float_on_top();
                self.player().set("ontop", ontop);
            }
            "toggle-pip" => self.toggle_pip(),
            "toolbar" => match argument {
                "pip" => self.toggle_pip(),
                "playlist" => self.window.invoke_toggle_sidebar("playlist".into()),
                "media-info" => self.app().open_media_info(),
                "settings" => self.window.invoke_toggle_sidebar("settings".into()),
                "subtitles" => self.window.invoke_toggle_sidebar("subtitles".into()),
                "fullscreen" => self.run_action("toggle-fullscreen"),
                "screenshot" => self.run_action("screenshot"),
                "music" => self.toggle_music_mode(),
                other => log::warn!("unknown toolbar button {other}"),
            },
            "toggle-sidebar" => self.window.invoke_toggle_sidebar(argument.into()),
            "video-panel" => self.window.invoke_toggle_sidebar("video".into()),
            "audio-panel" => self.window.invoke_toggle_sidebar("audio".into()),
            "sub-panel" => self.window.invoke_toggle_sidebar("subtitles".into()),
            "playlist-panel" => self.window.invoke_toggle_sidebar("playlist".into()),
            "chapter-panel" => self.window.invoke_toggle_sidebar("chapters".into()),
            "osc-left" | "osc-right" => self.arrow_button(name == "osc-left"),
            "window-scale" => {
                if let Ok(scale) = argument.parse() {
                    self.fit_to_video(scale, false);
                }
            }
            "fit-to-screen" => self.fit_to_video(f64::INFINITY, false),
            "bigger-window" => self.scale_window(1.2),
            "smaller-window" => self.scale_window(1.0 / 1.2),
            "screenshot" => {
                let mode = match argument {
                    "video" => "video",
                    "subtitles" => "subtitles",
                    _ if app.prefs().screenshot_subtitles => "subtitles",
                    _ => "video",
                };
                self.run_mpv(&["screenshot".into(), mode.into()]);
            }
            "open-screenshot-folder" => {
                let dir = app.prefs().screenshot_dir();
                let _ = std::fs::create_dir_all(&dir);
                crate::platform::open_path(&dir);
            }
            "reveal-file" => {
                let path = current_local_path(&self.state.borrow());
                if let Some(path) = path {
                    crate::platform::reveal(std::path::Path::new(&path));
                }
            }
            "open-website" => crate::platform::open_url(crate::WEBSITE),
            "save-playlist" => app.save_playlist_dialog(self),
            // Everything goes, what plays too, which mpv's playlist-clear keeps:
            // a playlist of one had a Clear that did nothing. Stopping ends it
            // as its end would, back to where it was opened from.
            "clear-playlist" => self.stop_keeping_place(&["stop"]),
            "playlist-select-all" => self.playlist_select_all(),
            "playlist-play-selected" => {
                if let Some((index, _)) = self.selected_entries().first() {
                    self.mark_user_action();
                    self.player()
                        .command(&["playlist-play-index", &index.to_string()]);
                    self.player().set("pause", false);
                }
            }
            "playlist-play-next" => self.playlist_play_next(),
            "playlist-play-new-window" => {
                let paths = self.reopenable(&self.selected_entries());
                if !paths.is_empty()
                    && let Some(window) = app.new_window()
                {
                    window.open(paths, false);
                }
            }
            "playlist-go-to-album" => self.go_to_music(false),
            "playlist-go-to-artist" => self.go_to_music(true),
            "playlist-remove" => self.playlist_remove(&self.selected_entries()),
            "playlist-copy" => self.playlist_copy(false),
            "playlist-cut" => self.playlist_copy(true),
            "playlist-paste" => {
                let sources = app
                    .clipboard_text()
                    .map(|text: String| crate::playlist::pasted_sources(&text))
                    .unwrap_or_default();
                if !sources.is_empty() {
                    if self.has_own_options() {
                        app.open_sources(sources, true);
                    } else {
                        self.insert_after_selection(&sources);
                    }
                }
            }
            "playlist-add-subtitle" => {
                if let [(_, entry)] = self.selected_entries().as_slice()
                    && entry.is_local()
                {
                    app.add_subtitles_dialog(self, &entry.filename);
                }
            }
            "playlist-wrong-subtitle" => {
                if let [(_, entry)] = self.selected_entries().as_slice()
                    && entry.is_local()
                {
                    self.toggle_wrong_subtitle(&entry.filename);
                }
            }
            "playlist-open-in-browser" => {
                // Web pages only: a playlist from the network may name any
                // URL, and the system opens other kinds with other apps.
                for (_, entry) in self.selected_entries() {
                    if util::is_web(&entry.filename) {
                        crate::platform::open_url(&entry.filename);
                    }
                }
            }
            "playlist-reveal" => {
                let first = self
                    .selected_entries()
                    .into_iter()
                    .find(|(_, entry)| entry.is_local());
                if let Some((_, entry)) = first {
                    crate::platform::reveal(std::path::Path::new(&entry.filename));
                }
            }
            "playlist-trash" => {
                let local: Vec<(usize, PlaylistEntry)> = self
                    .selected_entries()
                    .into_iter()
                    .filter(|(_, entry)| entry.is_local())
                    .collect();
                self.move_to_trash(&local);
            }
            "delete-current-file" => {
                let state = self.state.borrow();
                let current = usize::try_from(state.playlist_pos)
                    .ok()
                    .and_then(|index| Some((index, state.playlist.get(index)?.clone())))
                    .filter(|(_, entry)| entry.is_local());
                drop(state);
                if let Some(current) = current {
                    self.move_to_trash(&[current]);
                }
            }
            "clear-recent" => app.clear_history(),
            "load-subtitles" => app.load_track_dialog(self, TrackKind::Sub),
            "load-audio" => app.load_track_dialog(self, TrackKind::Audio),
            "toggle-loop-file" => {
                self.player()
                    .command(&["cycle-values", "loop-file", "inf", "no"])
            }
            "toggle-loop-playlist" => {
                self.player()
                    .command(&["cycle-values", "loop-playlist", "inf", "no"])
            }
            "toggle-shuffle" => {
                let shuffle = !self.state.borrow().shuffle;
                self.player().set("shuffle", shuffle);
                self.player().command(&[if shuffle {
                    "playlist-shuffle"
                } else {
                    "playlist-unshuffle"
                }]);
            }
            "toggle-flip" => self
                .player()
                .command(&["vf", "toggle", "@patina-flip:vflip"]),
            "toggle-mirror" => self
                .player()
                .command(&["vf", "toggle", "@patina-mirror:hflip"]),
            "aspect" => {
                if let Some(aspect) = argument
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| ASPECTS.get(index))
                {
                    self.player().set("video-aspect-override", *aspect);
                }
            }
            "crop" => {
                if let Ok(index) = argument.parse::<usize>() {
                    self.set_crop(index);
                }
            }
            "hwdec" => {
                // Like IINA's switch: this player only, back to the preferred
                // decoder when turned on.
                let preferred = match app.prefs().hwdec.as_str() {
                    "no" => "auto-safe".to_owned(),
                    other => other.to_owned(),
                };
                let value = if argument == "off" {
                    "no".to_owned()
                } else {
                    preferred
                };
                self.player().set("hwdec", value.as_str());
            }
            "save-ui-prefs" => {
                let remaining = self.window.global::<Prefs>().get_show_remaining_time();
                app.update_prefs(|prefs| prefs.show_remaining_time = remaining);
            }
            other => log::warn!("unknown action: {other}"),
        }
    }

    fn dialog_confirmed(&self, kind: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        match kind {
            "open-url" => {
                if self.has_own_options() {
                    self.app().open_sources(vec![text.to_owned()], false);
                } else {
                    self.open(vec![text.to_owned()], false);
                }
            }
            "add-url" => {
                if self.has_own_options() {
                    self.app().open_sources(vec![text.to_owned()], true);
                } else {
                    self.open(vec![text.to_owned()], true);
                }
            }
            "jump-to" => match util::parse_time(text) {
                Some(util::TimeSpec::Seconds(seconds)) => {
                    self.mark_user_action();
                    self.player()
                        .command(&["seek", &seconds.to_string(), "absolute+exact"]);
                }
                Some(util::TimeSpec::Percent(percent)) => {
                    self.mark_user_action();
                    self.player().command(&[
                        "seek",
                        &percent.to_string(),
                        "absolute-percent+exact",
                    ]);
                }
                None => self.show_osd("Not a valid time", text, None),
            },
            _ => {}
        }
    }

    /// The controller's ◀◀ and ▶▶ buttons.
    fn arrow_button(&self, left: bool) {
        let action = self.app().prefs().arrow_action.clone();
        match action.as_str() {
            "playlist" => self.player().command(&[if left {
                "playlist-prev"
            } else {
                "playlist-next"
            }]),
            "seek" => self
                .player()
                .command(&["seek", if left { "-10" } else { "10" }]),
            _ => {
                let speed = self.state.borrow().speed;
                let next = if left {
                    if speed > 1.0 {
                        1.0
                    } else {
                        ARROW_SPEEDS
                            .iter()
                            .rev()
                            .copied()
                            .find(|s| *s < speed - 1e-6)
                            .unwrap_or(ARROW_SPEEDS[0])
                    }
                } else if speed < 1.0 {
                    1.0
                } else {
                    ARROW_SPEEDS
                        .iter()
                        .copied()
                        .find(|s| *s > speed + 1e-6)
                        .unwrap_or(ARROW_SPEEDS[10])
                };
                self.player().set("speed", next);
                self.player().set("pause", false);
            }
        }
    }

    fn set_crop(&self, index: usize) {
        let Some((w, h)) = CROPS.get(index).copied() else {
            return;
        };
        self.crop_index.set(index);
        let video = self.state.borrow().video.clone();
        let (Some(video), true) = (video, index > 0) else {
            self.player().set("video-crop", "");
            self.window.global::<Playback>().set_crop_index(0);
            return;
        };
        let target = w / h;
        let display = if video.display_height > 0 {
            video.display_width as f64 / video.display_height as f64
        } else {
            video.width as f64 / video.height as f64
        };
        let (cw, ch) = if display > target {
            (
                (video.width as f64 * target / display).round() as i64,
                video.height,
            )
        } else {
            (
                video.width,
                (video.height as f64 * display / target).round() as i64,
            )
        };
        let crop = format!(
            "{cw}x{ch}+{}+{}",
            (video.width - cw) / 2,
            (video.height - ch) / 2
        );
        self.player().set("video-crop", crop.as_str());
        self.window
            .global::<Playback>()
            .set_crop_index(index as i32);
        let label = ["None", "4:3", "16:9", "16:10", "21:9", "5:4"][index];
        self.show_osd(&format!("Crop: {label}"), "", None);
    }

    fn set_eq(self: &Rc<Self>, band: i32, gain: f32) {
        {
            let mut gains = self.eq_gains.borrow_mut();
            match usize::try_from(band) {
                Ok(band) if band < gains.len() => gains[band] = gain,
                _ => *gains = [0.0; 10],
            }
            let playback = self.window.global::<Playback>();
            playback.set_eq_gains(ModelRc::new(VecModel::from(gains.to_vec())));
        }
        // Rebuilding the filter chain interrupts audio briefly; wait for the
        // slider to settle.
        let weak = Rc::downgrade(self);
        self.eq_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(120),
            move || {
                if let Some(this) = weak.upgrade() {
                    this.reapply_audio_filters();
                }
            },
        );
    }

    fn reapply_audio_filters(&self) {
        if !self.is_running() {
            return;
        }
        let filter = eq_filter(&self.eq_gains.borrow());
        let has_eq = self
            .state
            .borrow()
            .audio_filters
            .iter()
            .any(|filter| filter.label == "patina-eq");
        if has_eq {
            self.player().command_quiet(&["af", "remove", "@patina-eq"]);
        }
        if let Some(filter) = filter {
            self.player().command(&["af", "add", &filter]);
        }
    }

    // ---- Window sizing --------------------------------------------------

    fn monitor_logical_size(&self) -> Option<(f64, f64)> {
        self.window
            .window()
            .with_winit_window(|winit| {
                let monitor = winit.current_monitor()?;
                let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
                Some((size.width, size.height))
            })
            .flatten()
    }

    /// Shrinks a new window to a screen too small for DEFAULT_SIZE. Slint
    /// opens it at its preferred size whatever the screen, and the screen is
    /// known only once winit has made the window, which it does as the event
    /// loop runs, so this waits for the window's events. A window that has
    /// another size by then, given by the user or fitted to a video, keeps it.
    fn fit_new_window(&self) {
        let tries = self.screen_fit_tries.get();
        if tries == 0 {
            return;
        }
        let window = self.window.window();
        // Before its first configure a window can have no size yet.
        let sized = window.size().width > 0;
        if (sized && !self.has_size(DEFAULT_SIZE))
            || window.is_fullscreen()
            || window.is_maximized()
            || self.in_music_mode()
        {
            self.screen_fit_tries.set(0);
            return;
        }
        let screen = self.monitor_logical_size().filter(|_| sized);
        if screen.is_none() {
            self.screen_fit_tries.set(tries - 1);
            return;
        }
        self.screen_fit_tries.set(0);
        let size = self.default_size();
        if size != DEFAULT_SIZE {
            log::debug!("fitting the new window to the screen at {size:?}");
            self.keep_on_screen(size);
            self.resize_window(size);
        }
    }

    /// The size a window opens to: DEFAULT_SIZE, or as much of it as fits
    /// a smaller screen, in its shape.
    fn default_size(&self) -> slint::LogicalSize {
        let screen = self.monitor_logical_size();
        let (width, height) = fit_default(screen);
        slint::LogicalSize::new(width as f32, height as f32)
    }

    /// Resizes the window to the video size times `scale`, limited to the
    /// screen. An infinite scale fills the screen.
    fn fit_to_video(&self, scale: f64, initial: bool) {
        let window = self.window.window();
        if self.in_music_mode() {
            return;
        }
        if window.is_fullscreen() || window.is_maximized() {
            log::debug!("not fitting the window: it is fullscreen or maximized");
            return;
        }
        let Some(video) = self.state.borrow().video.clone() else {
            return;
        };
        let (w, h) = video.oriented_size();
        let Some((width, height)) =
            fit_video_size((w, h), scale, initial, self.monitor_logical_size())
        else {
            return;
        };
        log::debug!("fitting the window to {width:.0}×{height:.0} for {w}×{h} video at {scale}×");
        self.note_size_before_video();
        let size = slint::LogicalSize::new(width as f32, height as f32);
        self.keep_on_screen(size);
        self.resize_window(size);
    }

    /// Moves a window about to be resized to `size` back onto its screen,
    /// should the new size run it past the screen's bottom or right edge:
    /// Patina resizes from the window's top-left corner, which stays, so a
    /// tall video's window opened low on the screen went down past a
    /// taskbar, its controller out of reach. Those edges keep a margin for
    /// a taskbar or dock (`on_screen`), whose size winit doesn't know. It
    /// runs before the resize, as winit can report the new size as soon as
    /// it is asked for, and the old one says where the window ended before.
    /// Not full screen or maximized, where the system places the window,
    /// nor on Wayland, where a window can't place itself and winit says it
    /// is nowhere.
    fn keep_on_screen(&self, size: slint::LogicalSize) {
        let window = self.window.window();
        if window.is_fullscreen() || window.is_maximized() {
            return;
        }
        let wanted = size.to_physical(window.scale_factor());
        window.with_winit_window(|winit| {
            let position = winit.outer_position().ok()?;
            let monitor = winit.current_monitor()?;
            // The title bar and borders, which the size asked for leaves
            // out and the window's place takes in.
            let (outer, inner) = (winit.outer_size(), winit.inner_size());
            let before = Rect {
                x: position.x,
                y: position.y,
                width: outer.width,
                height: outer.height,
            };
            let width = wanted.width + outer.width.saturating_sub(inner.width);
            let height = wanted.height + outer.height.saturating_sub(inner.height);
            let screen = Rect {
                x: monitor.position().x,
                y: monitor.position().y,
                width: monitor.size().width,
                height: monitor.size().height,
            };
            let (x, y) = on_screen(before, (width, height), screen)?;
            log::debug!("moving the window from {position:?} to ({x}, {y}) to keep it on screen");
            winit.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
            Some(())
        });
    }

    fn resize_window(&self, size: slint::LogicalSize) {
        self.resizes.set(self.resizes.get() + 1);
        let window = self.window.window();
        window.set_size(size);
        // Wayland takes a size at once, and reports nothing to check.
        if self.has_size(size) {
            self.wanted_size.set(None);
            return;
        }
        self.wanted_size
            .set(Some((size, Instant::now() + Duration::from_secs(2), 3)));
        // A window manager that held to the old size limits sends no
        // Resized for check_size to retry on.
        let this = self.this.clone();
        Timer::single_shot(Duration::from_millis(150), move || {
            let Some(this) = this.upgrade() else {
                return;
            };
            if let Some((wanted, deadline, attempts)) = this.wanted_size.get()
                && wanted == size
                && attempts > 0
                && !this.has_size(size)
            {
                this.wanted_size.set(Some((size, deadline, attempts - 1)));
                log::debug!("re-requesting window size {size:?}");
                this.window.window().set_size(size);
            }
        });
    }

    /// The window's size while it is in a window of its own: None full
    /// screen, maximized, in picture-in-picture or in music mode, whose
    /// sizes are theirs.
    fn own_size(&self) -> Option<slint::LogicalSize> {
        let window = self.window.window();
        let framed = window.is_fullscreen()
            || window.is_maximized()
            || self.maximizing.get()
            || self.window.get_pip()
            || self.in_music_mode();
        (!framed).then(|| window.size().to_logical(window.scale_factor()))
    }

    /// Notes the idle screen's size as a load starts (`IdleSize::loaded`).
    fn remember_idle_size(&self) {
        let loaded = self.idle_size.get().loaded(self.is_idle(), self.own_size());
        self.idle_size.set(loaded);
    }

    /// Notes the window's size, as a video fits or scales it, for an idle
    /// screen that was left full screen or maximized (`IdleSize::Framed`).
    fn note_size_before_video(&self) {
        self.idle_size
            .set(self.idle_size.get().fitting(self.own_size()));
    }

    /// The window is idle again, or idle and resized, which it is as it
    /// leaves full screen: back to the idle screen's size (`IdleSize`).
    /// After music mode's own restoring, which waits for Slint to lift its
    /// size limits, and in its place; not if something is loading again
    /// by then, which keeps the size for its own end.
    fn restore_idle_size(&self) {
        if self.idle_size.get() == IdleSize::Kept {
            return;
        }
        let this = self.this.clone();
        Timer::single_shot(AFTER_LIMITS + Duration::from_millis(4), move || {
            if let Some(this) = this.upgrade() {
                this.back_to_idle_size();
            }
        });
    }

    /// Resizes an idle window to the idle screen's size now, if it has one
    /// to go back to and is in a window of its own, and says whether it
    /// did. Music mode and picture-in-picture, left while idle, go there
    /// in place of their own sizes from before, which would only be a
    /// second resize on the way.
    fn back_to_idle_size(&self) -> bool {
        if !self.is_idle() {
            return false;
        }
        let framed = self.own_size().is_none();
        let (size, left) = self.idle_size.get().back(framed, self.default_size());
        self.idle_size.set(left);
        let Some(size) = size else {
            return false;
        };
        log::debug!("back to the idle screen's size, {size:?}");
        self.resize_window(size);
        true
    }

    /// Whether the window is `size` already, give or take a pixel or two.
    fn has_size(&self, size: slint::LogicalSize) -> bool {
        let window = self.window.window();
        let wanted = size.to_physical(window.scale_factor());
        let actual = window.size();
        actual.width.abs_diff(wanted.width) <= 2 && actual.height.abs_diff(wanted.height) <= 2
    }

    /// Re-requests a wanted size that a compositor configure overrode.
    fn check_size(&self, actual: winit::dpi::PhysicalSize<u32>) {
        let Some((size, deadline, attempts)) = self.wanted_size.get() else {
            return;
        };
        let scale = self.window.window().scale_factor();
        let wanted = size.to_physical(scale);
        let close = |a: u32, b: u32| a.abs_diff(b) <= 2;
        if close(actual.width, wanted.width) && close(actual.height, wanted.height) {
            self.wanted_size.set(None);
            return;
        }
        if Instant::now() > deadline
            || attempts == 0
            || self.window.window().is_fullscreen()
            || self.window.window().is_maximized()
        {
            self.wanted_size.set(None);
            return;
        }
        self.wanted_size.set(Some((size, deadline, attempts - 1)));
        let this = self.this.clone();
        Timer::single_shot(Duration::from_millis(30), move || {
            // Unless another size has been asked for since.
            if let Some(this) = this.upgrade()
                && this
                    .wanted_size
                    .get()
                    .is_some_and(|(wanted, ..)| wanted == size)
            {
                log::debug!("re-requesting window size {size:?}");
                this.window.window().set_size(size);
            }
        });
    }

    fn scale_window(&self, factor: f32) {
        let window = self.window.window();
        if self.in_music_mode() {
            return;
        }
        let size = window.size().to_logical(window.scale_factor());
        self.note_size_before_video();
        self.resize_window(slint::LogicalSize::new(
            size.width * factor,
            size.height * factor,
        ));
    }

    /// A small always-on-top window, Patina's stand-in for macOS's
    /// picture-in-picture on platforms without a system PiP.
    fn toggle_pip(&self) {
        let window = self.window.window();
        // Not in music mode, as in IINA.
        if self.in_music_mode() {
            return;
        }
        if let Some((size, ontop)) = self.pip_restore.take() {
            self.window.set_pip(false);
            if !self.back_to_idle_size() {
                self.resize_window(size);
            }
            self.player().set("ontop", ontop);
            return;
        }
        if !self.state.borrow().has_video() {
            return;
        }
        if window.is_fullscreen() {
            self.player().set("fullscreen", false);
        }
        let size = window.size().to_logical(window.scale_factor());
        self.pip_restore
            .set(Some((size, self.window.get_float_on_top())));
        self.window.set_pip(true);
        self.window.set_sidebar_open(false);
        self.player().set("ontop", true);
        let (w, h) = self
            .state
            .borrow()
            .video
            .as_ref()
            .map(|v| v.oriented_size())
            .unwrap_or((16, 9));
        let (width, height) = pip_size((w, h), self.monitor_logical_size());
        self.resize_window(slint::LogicalSize::new(width, height));
    }

    // ---- Music mode -----------------------------------------------------

    pub fn in_music_mode(&self) -> bool {
        self.window.get_music_mode()
    }

    /// Whether the computer, but not the screen, is all that need stay
    /// awake for this window (the allow-screensaver-for-audio preference).
    pub fn plays_music(&self) -> bool {
        self.in_music_mode() || self.state.borrow().is_audio_only()
    }

    /// A switch by hand: it turns the automatic one off until the next
    /// switch by hand, as in IINA.
    /// Not with nothing to play, as the menu has it: IINA's mini player
    /// belongs to a player.
    fn toggle_music_mode(&self) {
        if self.in_music_mode() {
            self.leave_music_mode(true);
        } else if !self.is_idle() {
            self.enter_music_mode(true);
        }
    }

    /// Music mode asked for with what this window opens (--music-mode): a
    /// switch by hand, as IINA's, so a video stays in it.
    pub fn start_music_mode(&self) {
        self.enter_music_mode(false);
        self.music_override.set(true);
    }

    /// The automatic switch, by what the file turned out to be: in for
    /// music, out for video and streams, as IINA's.
    fn auto_music_mode(&self) {
        if self.music_override.get() || !self.app().prefs().auto_switch_to_music_mode {
            return;
        }
        let status = {
            let state = self.state.borrow();
            // Picture-in-picture asked for a file with no picture at all.
            if self.pip_pending.get() != PipPending::No
                && !state.tracks.is_empty()
                && state.tracks(TrackKind::Video).next().is_none()
            {
                self.pip_pending.set(PipPending::No);
            }
            self.audio_status(&state)
        };
        match status {
            // Never out of full screen or picture-in-picture.
            AudioStatus::Audio
                if !self.in_music_mode()
                    && !self.window.window().is_fullscreen()
                    && !self.window.get_pip()
                    && self.pip_pending.get() == PipPending::No =>
            {
                self.enter_music_mode(false);
            }
            AudioStatus::NotAudio if self.in_music_mode() => self.leave_music_mode(false),
            _ => {}
        }
    }

    /// Whether the file is music, as `PlaybackState::audio_status` has it,
    /// except for a Jellyfin item: its stream is remote, which the state
    /// never counts as music, and the server says what it is.
    fn audio_status(&self, state: &PlaybackState) -> AudioStatus {
        if state.idle || session::parse_entry(&state.path).is_none() {
            return state.audio_status();
        }
        match &*self.jellyfin.borrow() {
            Some(playing) if playing.audio_only => AudioStatus::Audio,
            Some(_) => AudioStatus::NotAudio,
            None => AudioStatus::Unknown,
        }
    }

    pub fn reset_music_override(&self) {
        self.music_override.set(false);
    }

    fn enter_music_mode(&self, manual: bool) {
        if self.in_music_mode() {
            return;
        }
        if manual {
            self.music_override.set(!self.music_override.get());
        }
        // What to go back to, read before leaving picture-in-picture, full
        // screen or maximized: the window's size changes only later.
        let window = self.window.window();
        let maximized = window.is_maximized();
        let size = match self.pip_restore.get() {
            Some((size, _)) => Some(size),
            None if window.is_fullscreen()
                || maximized
                || window.with_winit_window(|_| ()).is_none() =>
            {
                None
            }
            None => Some(window.size().to_logical(window.scale_factor())),
        };
        *self.music_restore.borrow_mut() = Some(MusicRestore {
            size,
            maximized,
            sidebar_open: self.window.get_sidebar_open(),
            sidebar_tab: self.window.get_sidebar_tab(),
        });
        if self.window.get_pip() {
            self.toggle_pip();
        }
        self.pip_pending.set(PipPending::No);
        if window.is_fullscreen() {
            window.set_fullscreen(false);
            if self.is_running() {
                self.player().set("fullscreen", false);
            }
        }
        if maximized {
            window.set_maximized(false);
        }
        let prefs = self.app().prefs();
        self.window.set_music_mode(true);
        self.window.set_music_art(prefs.music_mode_show_album_art);
        if !matches!(
            self.window.get_sidebar_tab().as_str(),
            "playlist" | "chapters" | "lyrics"
        ) {
            self.window.set_sidebar_tab("playlist".into());
        }
        self.music_drawer.set(MUSIC_DRAWER);
        self.window.set_sidebar_open(prefs.music_mode_show_playlist);
        self.window.global::<Osd>().set_visible(false);
        self.chrome_visible(false);
        log::debug!("entering music mode");
        self.music_mode_changed();
        self.resize_music_later();
    }

    fn leave_music_mode(&self, manual: bool) {
        if !self.in_music_mode() {
            return;
        }
        if manual {
            self.music_override.set(!self.music_override.get());
        }
        self.music_snap_timer.stop();
        self.window.set_music_mode(false);
        let restore = self.music_restore.borrow_mut().take();
        let restore = restore.unwrap_or_else(|| MusicRestore {
            size: None,
            maximized: false,
            sidebar_open: false,
            sidebar_tab: self.window.get_sidebar_tab(),
        });
        self.window.set_sidebar_tab(restore.sidebar_tab);
        self.window.set_sidebar_open(restore.sidebar_open);
        self.chrome_visible(true);
        self.window.invoke_show_controls();
        log::debug!("leaving music mode");
        self.music_mode_changed();
        // Once Slint has lifted music mode's size limits, unless the window
        // was sized since (fitted to the video that ended music mode).
        // Without a size from before, the video's, or the window's first.
        let this = self.this.clone();
        let resizes = self.resizes.get();
        let (size, maximized) = (restore.size, restore.maximized);
        Timer::single_shot(AFTER_LIMITS, move || {
            let Some(this) = this
                .upgrade()
                .filter(|this| !this.in_music_mode() && this.resizes.get() == resizes)
            else {
                return;
            };
            match size {
                _ if maximized => {
                    this.maximizing.set(true);
                    this.window.window().set_maximized(true);
                }
                // Idle again: the idle screen's size, not this one first.
                _ if this.back_to_idle_size() => {}
                Some(size) => this.resize_window(size),
                None if this.state.borrow().video.is_some() => this.fit_to_video(1.0, true),
                None => this.resize_window(this.default_size()),
            }
        });
    }

    /// What follows the mode: the playlist's rows (their tags may be for
    /// music mode only) and how awake the computer is kept.
    fn music_mode_changed(&self) {
        self.rebuild_playlist(&self.state.borrow());
        if let Some(app) = self.app.upgrade() {
            Timer::single_shot(Duration::ZERO, move || app.playback_changed());
        }
    }

    /// The drawer opened or shut, or the cover was shown or hidden: the
    /// window follows, and the choice is remembered, as in IINA.
    fn music_layout(&self) {
        if !self.in_music_mode() {
            return;
        }
        let playlist = self.window.get_sidebar_open();
        let art = self.window.get_music_art();
        if !playlist {
            self.music_drawer.set(MUSIC_DRAWER);
        }
        self.app().update_prefs(|prefs| {
            prefs.music_mode_show_playlist = playlist;
            prefs.music_mode_show_album_art = art;
        });
        self.resize_music_later();
    }

    /// Sizes the window to music mode's cover, controls and drawer, and
    /// while a dialog shows, tall enough for it.
    fn resize_music(&self) {
        if !self.in_music_mode() || self.window.window().is_fullscreen() {
            return;
        }
        let drawer = if self.window.get_sidebar_open() {
            self.music_drawer.get()
        } else {
            0.0
        };
        // The dialog's own layout says how tall it is at this width, so
        // About's credits or a longer message still fit; it is 0 while
        // none shows.
        let dialog = self.window.get_dialog_height().ceil();
        let height = (self.window.get_music_art_height() + MUSIC_PANEL + drawer).max(dialog);
        self.resize_window(slint::LogicalSize::new(MUSIC_WIDTH, height));
    }

    /// resize_music, once Slint has applied size limits that just changed
    /// (a window manager would hold the window to the old ones).
    fn resize_music_later(&self) {
        let this = self.this.clone();
        Timer::single_shot(AFTER_LIMITS, move || {
            if let Some(this) = this.upgrade() {
                this.resize_music();
            }
        });
    }

    /// Once a resize by hand ends, as IINA does: made tall enough, the
    /// drawer opens at that height; made too short, it shuts.
    fn snap_music_drawer(&self) {
        let window = self.window.window();
        let resizing = self
            .wanted_size
            .get()
            .is_some_and(|(_, deadline, _)| Instant::now() < deadline);
        if !self.in_music_mode()
            || resizing
            || window.is_fullscreen()
            || window.is_maximized()
            || !self.window.get_dialog().is_empty()
        {
            return;
        }
        // A tiling window manager keeps its own size, which isn't the user
        // asking for the drawer.
        let size = window.size().to_logical(window.scale_factor());
        if (size.width - MUSIC_WIDTH).abs() > 2.0 {
            return;
        }
        let height = size.height;
        let extra = height - (self.window.get_music_art_height() + MUSIC_PANEL);
        if extra >= MUSIC_DRAWER_MIN {
            self.music_drawer.set(extra);
            self.window.set_sidebar_open(true);
        } else if self.window.get_sidebar_open() {
            self.window.set_sidebar_open(false);
        } else if extra.abs() > 1.0 {
            self.resize_music();
        }
    }

    // ---- System media controls ------------------------------------------

    /// This window's state as the system media controls show it.
    fn now_playing(&self, state: &PlaybackState) -> crate::media_controls::NowPlaying {
        use crate::media_controls::{LoopMode, NowPlaying, Status};
        if state.idle {
            return NowPlaying::default();
        }
        let meta = |keys: &[&str]| {
            state
                .metadata
                .iter()
                .find(|(key, _)| keys.iter().any(|wanted| key.eq_ignore_ascii_case(wanted)))
                .map(|(_, value)| value.clone())
                .unwrap_or_default()
        };
        // Streams and music are known by their title, which for an album in
        // one file follows its chapters; local videos by name.
        let audio = state.is_audio_only();
        let (music_title, music_artist, music_album) = state.music_metadata();
        let titled = util::is_url(&state.path) || audio;
        let title = if audio && !music_title.is_empty() {
            music_title
        } else if titled && !state.title.is_empty() {
            state.title.clone()
        } else {
            file_name(&state.path)
        };
        let url = if util::is_url(&state.path) {
            state.path.clone()
        } else {
            crate::platform::file_uri(std::path::Path::new(&state.path))
        };
        let count = state.playlist.len() as i64;
        // A Jellyfin item as the server describes it, with its artwork from
        // the server (whose image URLs carry no token).
        let jellyfin = self.jellyfin.borrow();
        let shown = jellyfin
            .as_ref()
            .filter(|playing| playing.entry == state.path)
            .map(|playing| &playing.shown);
        let (artist, album) = match shown {
            Some(shown) => (shown.artist.clone(), shown.album.clone()),
            None if audio => (music_artist, music_album),
            None => (
                meta(&["artist", "album_artist", "performer"]),
                meta(&["album"]),
            ),
        };
        NowPlaying {
            status: if state.paused {
                Status::Paused
            } else {
                Status::Playing
            },
            track: self.track.get(),
            title,
            artist,
            album,
            url,
            art_url: shown.map(|shown| shown.art_url.clone()).unwrap_or_default(),
            duration: state.duration,
            rate: state.speed,
            volume: state.volume / 100.0,
            loop_mode: if state.loop_file {
                LoopMode::Track
            } else if state.loop_playlist {
                LoopMode::Playlist
            } else {
                LoopMode::None
            },
            shuffle: state.shuffle,
            can_next: state.playlist_pos + 1 < count || (state.loop_playlist && count > 1),
            can_previous: state.playlist_pos > 0,
            can_seek: state.seekable,
            audio_only: state.is_audio_only(),
        }
    }

    /// Shows what the window plays in the media controls, and where: they
    /// show this window from now on.
    pub fn publish_now_playing(&self) {
        if let Some(app) = self.app.upgrade() {
            let (now, position) = {
                let state = self.state.borrow();
                (self.now_playing(&state), state.position)
            };
            app.publish_now_playing(now);
            app.media_position(position, true);
        }
    }

    /// A media key or a request from the desktop's player controls. Keys go
    /// through their key bindings when the user has bound them, as in IINA.
    pub fn media_command(&self, command: crate::media_controls::Command) {
        use crate::media_controls::{Command, LoopMode};
        if !self.is_running() {
            return;
        }
        self.mark_user_action();
        let key = match &command {
            Command::Play => Some("PLAYONLY"),
            Command::Pause => Some("PAUSEONLY"),
            Command::PlayPause => Some("PLAYPAUSE"),
            Command::Stop => Some("STOP"),
            Command::Next => Some("NEXT"),
            Command::Previous => Some("PREV"),
            _ => None,
        };
        let binding = key
            .and_then(KeyCombo::parse)
            .and_then(|combo| self.app().bindings().get(&combo).cloned());
        if let Some(binding) = binding {
            match binding {
                Binding::Mpv(commands) => commands.iter().for_each(|command| self.run_mpv(command)),
                Binding::Patina(action) => self.run_action(&action),
            }
            return;
        }
        let player = self.player();
        match command {
            Command::Play => player.set("pause", false),
            Command::Pause => player.set("pause", true),
            Command::PlayPause => player.command(&["cycle", "pause"]),
            Command::Stop => {
                drop(player);
                self.stop_keeping_place(&["stop"]);
            }
            Command::Next => player.command(&["playlist-next"]),
            Command::Previous => player.command(&["playlist-prev"]),
            Command::Seek(seconds) if seconds.is_finite() => {
                player.command(&["seek", &format!("{seconds:.3}"), "relative"])
            }
            Command::SetPosition(seconds) if seconds.is_finite() && seconds >= 0.0 => {
                player.command(&["seek", &format!("{seconds:.3}"), "absolute+exact"])
            }
            Command::SetVolume(volume) if volume.is_finite() => {
                player.set("volume", (volume.clamp(0.0, 10.0) * 100.0).round())
            }
            Command::SetRate(rate) if rate.is_finite() && rate > 0.0 => {
                player.set("speed", rate.clamp(0.03125, 32.0))
            }
            Command::Seek(_)
            | Command::SetPosition(_)
            | Command::SetVolume(_)
            | Command::SetRate(_) => {}
            Command::SetLoop(mode) => {
                player.set(
                    "loop-file",
                    if mode == LoopMode::Track { "inf" } else { "no" },
                );
                player.set(
                    "loop-playlist",
                    if mode == LoopMode::Playlist {
                        "inf"
                    } else {
                        "no"
                    },
                );
            }
            Command::SetShuffle(shuffle) => {
                drop(player);
                if shuffle != self.state.borrow().shuffle {
                    self.run_action("toggle-shuffle");
                }
            }
            Command::Raise => {
                drop(player);
                let window = self.window.window();
                window.set_minimized(false);
                let _ = window.show();
                window.with_winit_window(|winit| winit.focus_window());
            }
            Command::OpenUri(_) | Command::Quit => {}
        }
    }

    // ---- Playlist ------------------------------------------------------

    /// Rebuilds every playlist row, after the playlist itself changed.
    pub fn refresh_playlist(&self) {
        self.rebuild_playlist(&self.state.borrow());
    }

    /// Updates only the affected current rows when the playlist items are
    /// unchanged (a `PlaylistPos` transition), otherwise rebuilds all rows.
    fn update_playlist_rows(&self, state: &PlaybackState) {
        let same_items = {
            let snap = self.playlist_snapshot.borrow();
            snap.len() == state.playlist.len()
                && self.playlist_model.row_count() == state.playlist.len()
                && snap.iter().zip(&state.playlist).all(|(prev, entry)| {
                    prev.id == entry.id
                        && prev.filename == entry.filename
                        && prev.title == entry.title
                        && prev.from_network == entry.from_network
                })
        };
        if !same_items {
            self.app().reset_probe_generation();
            self.rebuild_playlist(state);
            return;
        }
        let mut changed_indices = Vec::new();
        {
            let mut snap = self.playlist_snapshot.borrow_mut();
            for (index, (prev, entry)) in snap.iter_mut().zip(&state.playlist).enumerate() {
                if prev.current != entry.current {
                    prev.current = entry.current;
                    changed_indices.push(index);
                }
            }
        }
        if !changed_indices.is_empty() {
            for index in changed_indices {
                if let Some(entry) = state.playlist.get(index) {
                    let (item, duration) = self.playlist_item_with(index, entry, None, None);
                    self.playlist_model.set_row_data(index, item);
                    self.playlist_durations.borrow_mut().set(index, duration);
                }
            }
            self.update_playlist_summary(state);
        }
    }

    fn rebuild_playlist(&self, state: &PlaybackState) {
        let history = self.app().history_lookup();
        let labels: Vec<String> = state
            .playlist
            .iter()
            .map(|entry| self.entry_label_with(entry, Some(&history)))
            .collect();
        let names: Vec<&str> = labels.iter().map(String::as_str).collect();
        *self.series_prefixes.borrow_mut() = crate::playlist::series_prefixes(&names);
        self.playlist_selection
            .borrow_mut()
            .retain(&playlist_order(state));
        let mut snapshot = Vec::with_capacity(state.playlist.len());
        let mut by_path: HashMap<String, Vec<usize>> = HashMap::with_capacity(state.playlist.len());
        let mut durations = Vec::with_capacity(state.playlist.len());
        let mut items = Vec::with_capacity(state.playlist.len());
        for (index, entry) in state.playlist.iter().enumerate() {
            snapshot.push(PlaylistRowSnapshot {
                id: entry.id,
                filename: entry.filename.clone(),
                title: entry.title.clone(),
                from_network: entry.from_network,
                current: entry.current,
            });
            by_path
                .entry(entry.filename.clone())
                .or_default()
                .push(index);
            let (item, duration) =
                self.playlist_item_with(index, entry, Some(&labels[index]), Some(&history));
            durations.push(duration);
            items.push(item);
        }
        *self.playlist_snapshot.borrow_mut() = snapshot;
        *self.playlist_by_path.borrow_mut() = by_path;
        self.playlist_durations.borrow_mut().reset(durations);
        self.playlist_model.set_vec(items);
        self.update_playlist_summary(state);
        self.update_selection_state(state);
    }

    /// A playlist row and its known duration (for the incremental total): the
    /// name (or an audio file's tags), its folder, its length once probed, and
    /// how far it was watched.
    fn playlist_item_with(
        &self,
        index: usize,
        entry: &PlaylistEntry,
        cached_label: Option<&str>,
        history: Option<&crate::app::HistoryLookup>,
    ) -> (PlaylistItem, Option<f64>) {
        let app = self.app();
        let probe = (!entry.from_network)
            .then(|| app.probe(&entry.filename))
            .flatten();
        let state = self.state.borrow();
        let summary_duration = if entry.current && state.duration > 0.0 {
            Some(state.duration)
        } else if entry.from_network {
            None
        } else {
            probe.as_ref().map(|probe| probe.duration)
        };
        let duration = summary_duration.filter(|d| *d > 0.0);
        let folder = app.source_place(&entry.filename);
        let prefs = app.prefs();
        let tags = probe
            .as_ref()
            .filter(|probe| probe.audio_only && !probe.title.is_empty())
            .filter(|_| {
                prefs.playlist_show_metadata
                    && (self.in_music_mode() || !prefs.playlist_show_metadata_in_music_mode)
            });
        let (title, short_title, detail) = match tags {
            Some(probe) if probe.artist.is_empty() => (probe.title.clone(), String::new(), folder),
            Some(probe) => (probe.title.clone(), String::new(), probe.artist.clone()),
            None => {
                let label = match cached_label {
                    Some(label) => label.to_owned(),
                    None => self.entry_label_with(entry, history),
                };
                let prefix = self
                    .series_prefixes
                    .borrow()
                    .get(index)
                    .copied()
                    .unwrap_or(0);
                let short = label
                    .get(prefix..)
                    .filter(|_| prefix > 0)
                    .unwrap_or_default()
                    .to_owned();
                (label, short, folder)
            }
        };
        let progress = match history {
            Some(lookup) => lookup.watched(&entry.filename),
            None => app.watched(&entry.filename),
        }
        .map_or(-1.0, |p| p as f32);
        let item = PlaylistItem {
            title: title.into(),
            short_title: short_title.into(),
            detail: detail.into(),
            duration: duration.map(format_time).unwrap_or_default().into(),
            current: entry.current,
            selected: self.playlist_selection.borrow().ids.contains(&entry.id),
            progress,
        };
        (item, summary_duration)
    }

    fn update_playlist_summary(&self, state: &PlaybackState) {
        let count = state.playlist.len();
        let selected = self.playlist_selection.borrow().ids.len();
        let items = match count {
            0 => "Empty".to_owned(),
            1 => "1 item".to_owned(),
            n => format!("{n} items"),
        };
        // IINA shows how many rows are selected, or else the total once
        // every length is known.
        let summary = if selected > 0 {
            format!("{selected} of {count} selected")
        } else if count > 0 {
            let durations = self.playlist_durations.borrow();
            if durations.per_row.len() == count && durations.unknown == 0 {
                format!("{items} · {}", format_time(durations.total))
            } else {
                items
            }
        } else {
            items
        };
        self.window
            .global::<Media>()
            .set_playlist_summary(summary.into());
    }

    /// File information for `path` arrived; refresh its rows in O(matches).
    pub fn probe_ready(&self, path: &str) {
        let Some(indices) = self.playlist_by_path.borrow().get(path).cloned() else {
            return;
        };
        let state = self.state.borrow();
        let mut found = false;
        for index in indices {
            if let Some(entry) = state.playlist.get(index)
                && entry.filename == path
                && index < self.playlist_model.row_count()
            {
                let (item, duration) = self.playlist_item_with(index, entry, None, None);
                self.playlist_model.set_row_data(index, item);
                self.playlist_durations.borrow_mut().set(index, duration);
                found = true;
            }
        }
        if found {
            self.update_playlist_summary(&state);
        }
    }

    /// The selected rows, in playlist order.
    fn selected_entries(&self) -> Vec<(usize, PlaylistEntry)> {
        let state = self.state.borrow();
        self.playlist_selection
            .borrow()
            .indices(&playlist_order(&state))
            .into_iter()
            .filter_map(|index| Some((index, state.playlist.get(index)?.clone())))
            .collect()
    }

    fn select_playlist(&self, index: usize, toggle: bool, extend: bool) {
        let state = self.state.borrow();
        self.playlist_selection
            .borrow_mut()
            .click(&playlist_order(&state), index, toggle, extend);
        self.selection_changed(&state);
    }

    /// A right click on row `index`: the menu acts on the selection, or on
    /// that row alone when it isn't part of it.
    fn playlist_menu(&self, index: usize) {
        let state = self.state.borrow();
        self.playlist_selection
            .borrow_mut()
            .for_menu(&playlist_order(&state), index);
        self.selection_changed(&state);
    }

    fn playlist_select_all(&self) {
        let state = self.state.borrow();
        self.playlist_selection
            .borrow_mut()
            .select_all(&playlist_order(&state));
        self.selection_changed(&state);
    }

    fn selection_changed(&self, state: &PlaybackState) {
        let ids = self.playlist_selection.borrow().ids.clone();
        for (index, entry) in state.playlist.iter().enumerate() {
            if let Some(mut row) = self.playlist_model.row_data(index) {
                let selected = ids.contains(&entry.id);
                if row.selected != selected {
                    row.selected = selected;
                    self.playlist_model.set_row_data(index, row);
                }
            }
        }
        self.update_playlist_summary(state);
        self.update_selection_state(state);
    }

    /// What the row menu offers, for the rows it will act on.
    fn update_selection_state(&self, state: &PlaybackState) {
        let indices = self
            .playlist_selection
            .borrow()
            .indices(&playlist_order(state));
        let entries: Vec<&PlaylistEntry> = indices
            .iter()
            .filter_map(|&index| state.playlist.get(index))
            .collect();
        let media = self.window.global::<Media>();
        media.set_playlist_selected(entries.len() as i32);
        media.set_selection_local(entries.iter().any(|entry| entry.is_local()));
        media.set_selection_urls(entries.iter().any(|entry| util::is_url(&entry.filename)));
        media.set_selection_web(entries.iter().any(|entry| util::is_web(&entry.filename)));
        let single = match entries.as_slice() {
            [entry] if entry.is_local() && subtitle_match::takes_subtitles(&entry.filename) => {
                Some(*entry)
            }
            _ => None,
        };
        media.set_selection_subtitles(single.is_some());
        media.set_wrong_subtitle(
            single.is_some_and(|entry| self.app().subtitle_choice(&entry.filename).wrong),
        );
        media.set_selection_song(match entries.as_slice() {
            [entry] => self.is_jellyfin_song(&entry.filename),
            _ => false,
        });
    }

    /// Whether a playlist entry is a Jellyfin song: as it plays, or as the
    /// library opened it.
    fn is_jellyfin_song(&self, entry: &str) -> bool {
        if session::parse_entry(entry).is_none() {
            return false;
        }
        let playing = self
            .jellyfin
            .borrow()
            .as_ref()
            .filter(|playing| playing.entry == entry)
            .map(|playing| playing.audio_only);
        playing.unwrap_or_else(|| {
            self.app()
                .jellyfin()
                .registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(entry)
                .is_some_and(|info| info.audio)
        })
    }

    /// Go to Album and Go to Artist: the library's page of the selected
    /// Jellyfin song's album, or its artist, in an idle window or a new
    /// one, since this one plays. The song says which they are.
    fn go_to_music(&self, artist: bool) {
        let entries = self.selected_entries();
        let [(_, entry)] = entries.as_slice() else {
            return;
        };
        let Some((server_id, item_id)) = session::parse_entry(&entry.filename) else {
            return;
        };
        let session = self.app().jellyfin();
        let Some(account) = session.account(server_id) else {
            return;
        };
        let server_id = server_id.to_owned();
        let weak = self.this.clone();
        let client = account.client;
        let asked = client.clone();
        let item_id = item_id.to_owned();
        session::load(
            move || asked.item(&item_id),
            move |result| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                let song = match result {
                    Ok(song) => song,
                    Err(crate::jellyfin::api::Error::Unauthorized) => {
                        this.app().jellyfin().unauthorized(&server_id, &client);
                        return;
                    }
                    Err(error) => {
                        let name = this
                            .app()
                            .jellyfin()
                            .server(&server_id)
                            .map(|server| server.name);
                        this.show_message(
                            "Can't Open the Library",
                            &error.about(name.as_deref()),
                            4.0,
                        );
                        return;
                    }
                };
                let page = if artist {
                    song.album_artists
                        .first()
                        .or(song.artist_items.first())
                        .map(|artist| (artist.id.clone(), "artist"))
                } else {
                    song.album_id.clone().map(|album| (album, "album"))
                };
                let Some((id, kind)) = page else {
                    return;
                };
                let app = this.app();
                if let Some(window) = app.library_window() {
                    if let Some(library) = window.library() {
                        library.go_to(&server_id, &id, kind);
                    }
                    window.raise();
                }
            },
        );
    }

    /// Moves entry `from` to before row `to`, taking the rest of the
    /// selection along when it is part of it.
    fn move_playlist(&self, from: usize, to: usize) {
        let state = self.state.borrow();
        let order = playlist_order(&state);
        let Some(&id) = order.get(from) else {
            return;
        };
        let selection = &self.playlist_selection.borrow().ids;
        let moving: HashSet<i64> = if selection.contains(&id) && selection.len() > 1 {
            selection.clone()
        } else {
            [id].into()
        };
        let desired = crate::playlist::moved(&order, &moving, to);
        drop(state);
        self.reorder(&order, &desired);
    }

    fn reorder(&self, current: &[i64], desired: &[i64]) {
        let player = self.player();
        for (from, to) in crate::playlist::moves(current, desired) {
            player.command(&["playlist-move", &from.to_string(), &to.to_string()]);
        }
    }

    /// Moves the selected rows to just after the one playing, as IINA's
    /// Play Next does.
    fn playlist_play_next(&self) {
        let state = self.state.borrow();
        let order = playlist_order(&state);
        let current = usize::try_from(state.playlist_pos).ok();
        let current_id = current.and_then(|index| order.get(index).copied());
        let moving: HashSet<i64> = self
            .playlist_selection
            .borrow()
            .ids
            .iter()
            .copied()
            .filter(|id| Some(*id) != current_id)
            .collect();
        let target = current.map_or(0, |index| index + 1);
        let desired = crate::playlist::moved(&order, &moving, target);
        drop(state);
        self.reorder(&order, &desired);
    }

    fn playlist_remove(&self, entries: &[(usize, PlaylistEntry)]) {
        let player = self.player();
        // From the end, so the indices of the rest stay valid.
        for (index, _) in entries.iter().rev() {
            player.command(&["playlist-remove", &index.to_string()]);
        }
    }

    /// Copies the selected rows' paths and URLs, one per line; `cut` also
    /// removes the rows.
    fn playlist_copy(&self, cut: bool) {
        let entries = self.selected_entries();
        if entries.is_empty() {
            return;
        }
        // Pasted, they open as the user's own.
        let text = format_copied_playlist(&self.reopenable(&entries));
        self.app().set_clipboard_text(text);
        if cut {
            self.playlist_remove(&entries);
        }
    }

    /// The entries that may open again elsewhere, by path (see
    /// `reopenable_entries`).
    fn reopenable(&self, entries: &[(usize, PlaylistEntry)]) -> Vec<String> {
        let links = self.app().link_sources();
        reopenable_entries(entries.iter().map(|(_, entry)| entry), &links)
            .into_iter()
            .map(|entry| entry.filename.clone())
            .collect()
    }

    /// Adds sources to the playlist right after the last selected row, or
    /// at its end when nothing is selected.
    fn insert_after_selection(&self, sources: &[String]) {
        let at = self.selected_entries().last().map(|(index, _)| index + 1);
        let player = self.player();
        for (offset, source) in sources.iter().enumerate() {
            match at {
                Some(at) => loadfile(&player, source, "insert-at", Some(at + offset)),
                None => loadfile(&player, source, "append", None),
            }
        }
    }

    /// Removes local files from the playlist and moves them to the trash,
    /// as IINA's Delete does.
    fn move_to_trash(&self, entries: &[(usize, PlaylistEntry)]) {
        if entries.is_empty() {
            return;
        }
        let count = entries.len();
        // Files that can't go (in a Flatpak, those Patina may only read) stay
        // in the playlist.
        let mut refused = Vec::new();
        let movable: Vec<(usize, PlaylistEntry)> = entries
            .iter()
            .filter(
                |(_, entry)| match crate::platform::can_trash(&entry.filename) {
                    Ok(()) => true,
                    Err(error) => {
                        refused.push((entry.filename.clone(), error));
                        false
                    }
                },
            )
            .cloned()
            .collect();
        self.playlist_remove(&movable);
        let paths: Vec<String> = movable
            .iter()
            .map(|(_, entry)| entry.filename.clone())
            .collect();
        let detail = match paths.as_slice() {
            [path] => file_name(path),
            paths => format!("{} files", paths.len()),
        };
        // Said once it is done.
        crate::platform::move_to_trash(paths, move |mut failed| {
            failed.splice(0..0, refused);
            let _ = slint::invoke_from_event_loop(move || {
                App::with_current(|app| match failed.as_slice() {
                    [] => app.notify("Moved to Trash", &detail),
                    [(path, error)] if count == 1 => app.notify(
                        "Could Not Move to Trash",
                        &format!("{}: {error}", file_name(path)),
                    ),
                    failed => app.notify(
                        "Could Not Move to Trash",
                        &format!("{} of {count} files", failed.len()),
                    ),
                });
            });
        });
    }

    /// Turns a file's matched subtitles down, as IINA's Wrong Subtitle
    /// does, or back on.
    fn toggle_wrong_subtitle(&self, path: &str) {
        let app = self.app();
        let wrong = !app.subtitle_choice(path).wrong;
        app.update_subtitle_choice(path, |choice| choice.wrong = wrong);
        let state = self.state.borrow();
        if state.path == path {
            if wrong {
                // Drop the files loaded automatically; keep the user's.
                let added = app.subtitle_choice(path).added;
                for track in state.tracks(TrackKind::Sub) {
                    if track.external && !added.contains(&track.external_filename) {
                        self.player()
                            .command(&["sub-remove", &track.id.to_string()]);
                    }
                }
            } else if app.prefs().sub_auto == "smart" {
                // Find them again; reading the folder happens off this thread,
                // and sub-add runs back on the UI thread only if the same file
                // is still playing and matched subtitles are still enabled.
                let languages = sub_languages(&app.prefs());
                let video = path.to_owned();
                let (sender, receiver) = async_channel::bounded(1);
                let spawned =
                    std::thread::Builder::new()
                        .name("subtitles".into())
                        .spawn(move || {
                            let matched = subtitle_match::matches(&video, &languages);
                            let _ = sender.send_blocking((video, matched));
                        });
                if let Err(error) = spawned {
                    log::warn!("could not match subtitles: {error}");
                } else {
                    let weak = self.this.clone();
                    if let Err(error) = slint::spawn_local(async move {
                        let Ok((video, matched)) = receiver.recv().await else {
                            return;
                        };
                        let Some(this) = weak.upgrade() else {
                            return;
                        };
                        if !this.is_running()
                            || this.state.borrow().path != video
                            || this.app().subtitle_choice(&video).wrong
                        {
                            return;
                        }
                        let player = this.player();
                        for (index, file) in matched.iter().enumerate() {
                            let flag = if index == 0 { "select" } else { "auto" };
                            player.command_quiet(&["sub-add", file, flag]);
                        }
                    }) {
                        log::warn!("could not apply matched subtitles: {error}");
                    }
                }
            }
        }
        self.update_selection_state(&state);
        let message = if wrong {
            "Matched Subtitles Off"
        } else {
            "Matched Subtitles On"
        };
        self.show_osd(message, &file_name(path), None);
    }

    // ---- Subtitle matching ----------------------------------------------

    /// mpv is about to open a file. With Patina's subtitle matching on
    /// (mpv's own `sub-auto` is off then), the subtitle files that belong
    /// to it are found on a thread of their own and handed to mpv first.
    fn before_load(&self, id: u64) {
        let prefs = self.app().prefs();
        let languages = (prefs.sub_auto == "smart").then(|| sub_languages(&prefs));
        let choices = self.app().subtitle_choices();
        let qualities = self.qualities.borrow().clone();
        let resume_at = self.resume_at.borrow_mut().take();
        let reload = self.jellyfin_reload.borrow_mut().take();
        let section = self.section_load();
        let links = self.app().link_sources();
        let session = self.app().jellyfin();
        let jellyfin = playback::Hook {
            servers: session.servers(),
            registry: session.registry(),
            versions: self.jellyfin_versions.borrow().clone(),
            max_bitrate: self.jellyfin_quality.get(),
            rules: playback::transcode_rules(&prefs),
            resolved: self.jellyfin_resolved.clone(),
        };
        let mpv = self.mpv.clone();
        let Some(hook) = self.player.borrow().as_ref().map(Player::hook) else {
            return;
        };
        let spawned = std::thread::Builder::new().name("subtitles".into()).spawn({
            let hook = hook.clone();
            move || {
                crate::scheme::screen_playlist_entry(&mpv, &links);
                let path = mpv
                    .get_property("path")
                    .ok()
                    .and_then(|path| path.as_str().map(str::to_owned))
                    .unwrap_or_default();
                // A Jellyfin entry is a stream the server picks, asked for
                // here: it may block, as the hook waits on this thread.
                if session::parse_entry(&path).is_some() {
                    let reload = reload
                        .filter(|(entry, _)| *entry == path)
                        .map(|(_, reload)| reload);
                    playback::prepare(&mpv, &path, &jellyfin, reload);
                } else {
                    if let Some(section) = &section {
                        apply_section(&mpv, &path, section);
                    }
                    if playing::is_youtube(&path) {
                        stream_in_parts(&mpv);
                    }
                    apply_quality(&mpv, &qualities, resume_at);
                    subtitle_match::load_for_current_file(&mpv, languages.as_deref(), &choices);
                }
                hook.resume(&mpv, id);
            }
        });
        if let Err(error) = spawned {
            log::warn!("could not match subtitles: {error}");
            hook.resume(&self.mpv, id);
        }
    }

    // ---- Jellyfin -------------------------------------------------------

    /// mpv opened a file: a Jellyfin entry's playback, as the load hook
    /// planned it. Its start is reported once it has started playing.
    fn jellyfin_loaded(&self) {
        let path = self.state.borrow().path.clone();
        let kept = self
            .jellyfin_kept_segments
            .borrow_mut()
            .take()
            .filter(|(entry, _)| *entry == path)
            .map(|(_, segments)| segments);
        let resolved = self
            .jellyfin_resolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let playing = match resolved {
            Some(playback::ResolvedEntry {
                entry,
                result: Ok(playing),
                ..
            }) if entry == path => playing,
            Some(playback::ResolvedEntry { entry, .. }) => {
                log::debug!("the load hook's answer for {entry} came for {path}");
                return;
            }
            None => return,
        };
        // If the server signed out or switched users between on_load and
        // FileLoaded, stop instead of sending metadata requests under another
        // user's token.
        let same_user = self
            .app()
            .jellyfin()
            .account(&playing.server_id)
            .is_some_and(|account| account.server.user_id == playing.user_id);
        if !same_user {
            self.player().command(&["stop"]);
            return;
        }
        self.jellyfin_position.set(playing.start);
        self.start_trickplay(&playing);
        *self.jellyfin.borrow_mut() = Some(playing);
        self.jellyfin_tracks.set(true);
        self.jellyfin_at_end.set(false);
        self.jellyfin_start_pending.set(true);
        self.set_jellyfin_qualities();
        self.set_jellyfin_versions();
        self.fetch_segments(kept);
        self.fetch_lyrics();
    }

    /// Reports the playback's start, and its progress from then on.
    fn jellyfin_started(&self) {
        self.jellyfin_report(true);
        let weak = self.this.clone();
        self.jellyfin_timer
            .start(TimerMode::Repeated, Duration::from_secs(1), move || {
                if let Some(this) = weak.upgrade() {
                    this.jellyfin_tick();
                }
            });
    }

    /// A file ended, or the window closed: a Jellyfin playback reports its
    /// stop. For an entry that never opened, what went wrong, in words.
    fn jellyfin_ended(&self) -> Option<String> {
        self.jellyfin_timer.stop();
        self.jellyfin_tracks.set(false);
        self.jellyfin_tiles.borrow_mut().take();
        self.window.global::<Playback>().set_preview_ready(false);
        self.reset_segments();
        let session = self.app().jellyfin();
        let never_played = self.jellyfin_start_pending.replace(false);
        if let Some(playing) = self.jellyfin.borrow_mut().take() {
            // Reported when it reached the end.
            if self.jellyfin_at_end.replace(false) {
                return None;
            }
            // Opened and stopped before it began playing, the server never
            // heard of it: its session ends, and nothing of the account's
            // changes.
            let position = self.jellyfin_position.get();
            session.report(
                &playing.server_id,
                &playing.user_id,
                Report::Stopped(playing.stopped(position, never_played)),
            );
            self.jellyfin_stopping.set(true);
            return None;
        }
        let path = self.state.borrow().path.clone();
        let resolved = self
            .jellyfin_resolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        match resolved {
            // Asked of the server, and never opened: the server ends its
            // session (and any transcode) and changes nothing of the
            // account's.
            Some(playback::ResolvedEntry {
                entry,
                result: Ok(playing),
                ..
            }) if entry == path => {
                session.report(
                    &playing.server_id,
                    &playing.user_id,
                    Report::Stopped(playing.stopped(0.0, true)),
                );
                None
            }
            Some(playback::ResolvedEntry {
                entry,
                result: Err(failure),
                client,
            }) if entry == path => {
                let server_id = session::parse_entry(&entry).map(|(server, _)| server.to_owned());
                let server = server_id.as_deref().and_then(|id| session.server(id));
                if let (
                    playback::Failure::Request(crate::jellyfin::api::Error::Unauthorized),
                    Some(id),
                    Some(failed_client),
                ) = (&failure, server_id.as_deref(), client.as_ref())
                {
                    session.unauthorized(id, failed_client);
                }
                if failure == playback::Failure::SignedOut
                    && let Some(id) = server_id.as_deref()
                {
                    self.sign_in_to_play(id, &entry);
                }
                Some(failure.message(server.map(|server| server.name).as_deref()))
            }
            _ => None,
        }
    }

    /// An entry didn't open for want of its server's sign-in: once the
    /// window is idle, the library asks for it, saying why, rather than
    /// leaving a message with nothing to do about it.
    fn sign_in_to_play(&self, server_id: &str, entry: &str) {
        let note = format!("Sign in to play {}.", self.display_name(entry));
        let server_id = server_id.to_owned();
        let weak = self.this.clone();
        Timer::single_shot(Duration::ZERO, move || {
            if let Some(this) = weak.upgrade()
                && this.is_idle()
                && let Some(library) = this.library()
            {
                library.sign_in_to(&server_id, &note);
            }
        });
    }

    /// The account the file playing comes from is being signed out (in
    /// another window): playback reports where it stopped, while the token
    /// still works, and stops, since nothing more of it would reach the
    /// server and what the playlist holds of it couldn't open. A load still
    /// asking that server stops too: it has no playback to report yet, and
    /// would start one as the user signing out.
    pub fn jellyfin_signing_out(&self, server_id: &str) {
        {
            let mut resolved = self
                .jellyfin_resolved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if resolved.as_ref().is_some_and(|entry| {
                session::parse_entry(&entry.entry).is_some_and(|(server, _)| server == server_id)
            }) {
                resolved.take();
            }
        }
        let playing = self
            .jellyfin
            .borrow()
            .as_ref()
            .is_some_and(|playing| playing.server_id == server_id);
        let loading = !playing
            && self.loading.get()
            && session::parse_entry(&self.state.borrow().path)
                .is_some_and(|(server, _)| server == server_id);
        if !playing && !loading {
            return;
        }
        if playing {
            self.jellyfin_ended();
        } else {
            self.jellyfin_tiles.borrow_mut().take();
            self.window.global::<Playback>().set_preview_ready(false);
        }
        self.player().command(&["stop"]);
        let name = self
            .app()
            .jellyfin()
            .server(server_id)
            .map(|server| server.name)
            .unwrap_or_default();
        self.show_message(&format!("Signed Out of {name}"), "", 3.0);
    }

    /// The library opened these entries, with what was chosen on their
    /// pages: a version chosen in this window's menu gives way to it.
    pub fn jellyfin_opened(&self, entries: &[String]) {
        let mut versions = self.jellyfin_versions.borrow_mut();
        for entry in entries {
            versions.remove(entry);
        }
    }

    /// The player's state, for a report.
    fn jellyfin_moment(&self) -> playback::Moment {
        let state = self.state.borrow();
        playback::Moment {
            position: self.jellyfin_position.get(),
            paused: state.paused,
            muted: state.muted,
            volume: state.volume,
            seekable: state.seekable,
            aid: state.aid,
            sid: state.sid,
            tracks: mpv_tracks(&state),
            loop_file: state.loop_file,
            loop_playlist: state.loop_playlist,
        }
    }

    /// Reports the playback's start, or its progress.
    fn jellyfin_report(&self, start: bool) {
        let Some(playing) = self.jellyfin.borrow().clone() else {
            return;
        };
        let progress = playing.progress(&self.jellyfin_moment());
        let report = if start {
            Report::Start(progress)
        } else {
            Report::Progress(progress)
        };
        self.app()
            .jellyfin()
            .report(&playing.server_id, &playing.user_id, report);
        self.jellyfin_pacer.borrow_mut().sent(Instant::now());
    }

    /// Something worth reporting changed (a pause, a seek, a track): its
    /// report goes now, or with the next tick when one went just now.
    /// Before the start has gone, the start says it.
    fn jellyfin_changed_now(&self) {
        if self.jellyfin.borrow().is_some()
            && !self.jellyfin_start_pending.get()
            && self.jellyfin_pacer.borrow_mut().change(Instant::now())
        {
            self.jellyfin_report(false);
        }
    }

    fn jellyfin_tick(&self) {
        if self.jellyfin.borrow().is_some()
            && !self.jellyfin_at_end.get()
            && !self.jellyfin_start_pending.get()
            && self.jellyfin_pacer.borrow().due(Instant::now())
        {
            self.jellyfin_report(false);
        }
    }

    /// A batch of mpv's changes while a Jellyfin file plays.
    fn jellyfin_changes(&self, changed: &HashSet<Prop>) {
        if self.jellyfin_tracks.get() && !self.state.borrow().tracks.is_empty() {
            self.select_jellyfin_tracks();
        }
        if changed.contains(&Prop::TimePos) {
            self.check_segments();
            self.follow_lyrics();
        }
        // mpv keeps a file open at its end, which for the server is where
        // playback stopped: it counts it watched (or not) from that. A seek
        // back from there plays on, as a new start.
        let at_end = self.state.borrow().eof;
        if changed.contains(&Prop::EofReached) && at_end != self.jellyfin_at_end.get() {
            self.jellyfin_at_end.set(at_end);
            if at_end {
                self.jellyfin_timer.stop();
                if let Some(playing) = self.jellyfin.borrow().clone() {
                    let position = self.jellyfin_position.get();
                    self.app().jellyfin().report(
                        &playing.server_id,
                        &playing.user_id,
                        Report::Stopped(playing.stopped(position, false)),
                    );
                }
                self.leave_finished_playlist();
            } else {
                self.jellyfin_started();
            }
            return;
        }
        if self.jellyfin_at_end.get() {
            return;
        }
        if [Prop::Pause, Prop::Aid, Prop::Sid]
            .iter()
            .any(|prop| changed.contains(prop))
        {
            self.jellyfin_changed_now();
        }
    }

    /// The last entry of the playlist reached its end: the window goes back
    /// to the library (or the welcome view) rather than staying on the last
    /// frame, which mpv keeps; the server has where it stopped. The library
    /// shows the server's progress once the server has taken the report.
    fn leave_finished_playlist(&self) {
        if self.on_last_entry() {
            self.jellyfin_stopping.set(true);
            self.player().command(&["stop"]);
        }
    }

    /// Whether what plays is the playlist's last, and nothing goes round.
    fn on_last_entry(&self) -> bool {
        let state = self.state.borrow();
        usize::try_from(state.playlist_pos).is_ok_and(|at| at + 1 >= state.playlist.len())
            && !state.loop_file
            && !state.loop_playlist
    }

    /// Selects the server's audio and subtitle among the tracks mpv found,
    /// once per file, where the hook's selection didn't: a subtitle file
    /// that failed to load moves the others' numbers, and mpv drops a
    /// choice made for another file's tracks. What is set here ends with
    /// the file, as the hook's own does.
    fn select_jellyfin_tracks(&self) {
        self.jellyfin_tracks.set(false);
        let (selection, planned, aid, sid) = {
            let state = self.state.borrow();
            let Some(playing) = self.jellyfin.borrow().clone() else {
                return;
            };
            (
                playing.selection(&mpv_tracks(&state)),
                playing.planned(),
                state.aid,
                state.sid,
            )
        };
        let wanted = |pick, planned, current: Option<i64>| match pick {
            playback::Pick::Track(id) => (current != Some(id)).then_some(pick),
            playback::Pick::Off => current.is_some().then_some(pick),
            // The hook asked for a track mpv doesn't have as the server
            // said: mpv chooses, rather than keep what that number names.
            playback::Pick::Auto => matches!(planned, playback::Pick::Track(_)).then_some(pick),
        };
        let player = self.player();
        if let Some(pick) = wanted(selection.aid, planned.aid, aid) {
            player.set("aid", pick.value());
        }
        if let Some(pick) = wanted(selection.sid, planned.sid, sid) {
            player.set("sid", pick.value());
        }
    }

    /// The Audio menu: mpv's tracks, and for a Jellyfin transcode, which
    /// carries one audio stream that mpv knows by no name, its name and the
    /// source's other audio streams, which the server transcodes instead
    /// when one is chosen. Those have negative ids, -1 for the server's
    /// stream 0.
    fn audio_track_model(&self, state: &PlaybackState) -> ModelRc<TrackItem> {
        let model = track_model(state, TrackKind::Audio, true, false);
        let jellyfin = self.jellyfin.borrow();
        let Some(playing) = jellyfin
            .as_ref()
            .filter(|playing| playing.method == crate::jellyfin::models::PlayMethod::Transcode)
        else {
            return model;
        };
        let mut items: Vec<TrackItem> = model.iter().collect();
        if let Some(label) = playing.audio.and_then(|index| playing.stream_label(index)) {
            for item in items.iter_mut().filter(|item| item.id == 1) {
                item.title = label.clone().into();
            }
        }
        items.extend(playing.other_audio().filter_map(|stream| {
            let id = encode_jellyfin_stream_id(stream.index)?;
            Some(TrackItem {
                id,
                title: playing
                    .stream_label(stream.index)
                    .unwrap_or_default()
                    .into(),
                detail: "transcoded by the server".into(),
                selected: false,
            })
        }));
        ModelRc::new(VecModel::from(items))
    }

    /// A choice of one of the source's audio streams a Jellyfin transcode
    /// doesn't carry: the server is asked for it, and the file loads again
    /// where it was.
    fn choose_jellyfin_audio(&self, index: i32) {
        let Some(playing) = self.jellyfin.borrow().clone() else {
            return;
        };
        let label = playing.stream_label(index).unwrap_or_default();
        self.reload_jellyfin(
            &playing,
            |reload| reload.audio = Some(index),
            "Audio",
            label,
        );
    }

    /// The Subtitles menu: mpv's tracks, and for a Jellyfin item also the
    /// subtitles only the server can show, by burning them in. Those have
    /// negative ids, -1 for the server's stream 0.
    fn sub_track_model(&self, state: &PlaybackState) -> ModelRc<TrackItem> {
        let model = track_model(state, TrackKind::Sub, true, false);
        let jellyfin = self.jellyfin.borrow();
        let Some(playing) = jellyfin.as_ref() else {
            return model;
        };
        let burned = playing.burned_in();
        let tracks = mpv_tracks(state);
        let mut items: Vec<TrackItem> = model.iter().collect();
        for item in &mut items {
            if burned.is_some() {
                item.selected = false;
            }
            // The server's subtitle files are named for what they hold.
            let file = tracks.iter().find(|track| {
                track.kind == StreamKind::Subtitle
                    && track.external
                    && track.id == i64::from(item.id)
            });
            if let Some(label) = file
                .and_then(|track| playing.stream_index(track))
                .and_then(|index| playing.stream_label(index))
            {
                item.title = label.into();
            }
        }
        items.extend(playing.burnable().filter_map(|stream| {
            let id = encode_jellyfin_stream_id(stream.index)?;
            Some(TrackItem {
                id,
                title: playing
                    .stream_label(stream.index)
                    .unwrap_or_default()
                    .into(),
                detail: "burned in by the server".into(),
                selected: burned == Some(stream.index),
            })
        }));
        ModelRc::new(VecModel::from(items))
    }

    /// A choice from the Subtitles menu while a Jellyfin item plays: one
    /// the server has to burn in, or any other while it burns one in, is
    /// asked of the server, and the file loads again where it was. False
    /// for a choice mpv makes by itself.
    fn choose_jellyfin_subtitle(&self, id: i32) -> bool {
        let Some(playing) = self.jellyfin.borrow().clone() else {
            return false;
        };
        let index = if id < 0 {
            let Some(index) = decode_jellyfin_stream_id(id) else {
                return false;
            };
            index
        } else if playing.burned_in().is_some() {
            // None, or one the user added, which mpv shows once the
            // server burns in nothing.
            let state = self.state.borrow();
            mpv_tracks(&state)
                .iter()
                .find(|track| track.kind == StreamKind::Subtitle && track.id == i64::from(id))
                .and_then(|track| playing.stream_index(track))
                .filter(|_| id > 0)
                .unwrap_or(-1)
        } else {
            return false;
        };
        if playing.burned_in() == Some(index) {
            return true;
        }
        let label = self
            .sub_track_model(&self.state.borrow())
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.title.to_string())
            .unwrap_or_else(|| "None".to_owned());
        self.reload_jellyfin(
            &playing,
            |reload| reload.subtitle = Some(index),
            "Subtitle",
            label,
        );
        true
    }

    /// Fills the Video Quality menu for a Jellyfin item: Automatic, which
    /// plays the file as it is, and the bitrates below the file's that the
    /// server can transcode it to (one above it would play the file as it
    /// is all the same). The item checked says which of the two plays.
    fn set_jellyfin_qualities(&self) {
        let Some(playing) = self.jellyfin.borrow().clone() else {
            return;
        };
        if playing.audio_only {
            return;
        }
        let chosen = self.jellyfin_quality.get();
        let how = match playing.method {
            crate::jellyfin::models::PlayMethod::Transcode => "transcoded",
            _ => "original",
        };
        let title = |label: &str, selected: bool| -> SharedString {
            if selected {
                format!("{label} ({how})").into()
            } else {
                label.into()
            }
        };
        let mut items = vec![QualityItem {
            key: "auto".into(),
            title: title("Automatic", chosen.is_none()),
            selected: chosen.is_none(),
        }];
        items.extend(
            JELLYFIN_QUALITIES
                .iter()
                // The one chosen stays, whatever this file's bitrate: it is
                // the window's, for every item.
                .filter(|(bitrate, _)| {
                    chosen == Some(*bitrate) || playing.bitrate.is_none_or(|own| *bitrate < own)
                })
                .map(|(bitrate, label)| QualityItem {
                    key: bitrate.to_string().into(),
                    title: title(label, chosen == Some(*bitrate)),
                    selected: chosen == Some(*bitrate),
                }),
        );
        let globals = self.window.global::<Media>();
        globals.set_video_qualities(ModelRc::new(VecModel::from(items)));
        globals.set_audio_qualities(ModelRc::new(VecModel::default()));
    }

    /// A choice from the Video Quality menu for a Jellyfin item: it holds
    /// for every item the window plays from now on, and this one loads
    /// again where it was.
    fn choose_jellyfin_quality(&self, key: &str) {
        let Some(playing) = self.jellyfin.borrow().clone() else {
            return;
        };
        let bitrate = key.parse::<i64>().ok();
        if bitrate == self.jellyfin_quality.get() {
            return;
        }
        self.jellyfin_quality.set(bitrate);
        let label = JELLYFIN_QUALITIES
            .iter()
            .find(|(rate, _)| Some(*rate) == bitrate)
            .map_or("Automatic", |(_, label)| label);
        self.reload_jellyfin(&playing, |_| {}, "Video Quality", label.to_owned());
    }

    /// Loads a Jellyfin item again where it was, with the streams playing
    /// (as `change` leaves them) for that load only.
    fn reload_jellyfin(
        &self,
        playing: &Playing,
        change: impl FnOnce(&mut playback::Reload),
        title: &'static str,
        label: String,
    ) {
        let mut reload = {
            let state = self.state.borrow();
            let (audio, subtitle) =
                playing.reported_streams(&mpv_tracks(&state), state.aid, state.sid);
            playback::Reload {
                at: state.position,
                audio,
                subtitle,
            }
        };
        change(&mut reload);
        *self.jellyfin_reload.borrow_mut() = Some((playing.entry.clone(), reload));
        *self.jellyfin_kept_segments.borrow_mut() = Some((
            playing.entry.clone(),
            self.jellyfin_segments.borrow().clone(),
        ));
        *self.quality_message.borrow_mut() = Some((playing.entry.clone(), title, label.clone()));
        self.player().command(&["playlist-play-index", "current"]);
        // The reload changes tracks, which isn't news.
        self.last_user_action.set(None);
        self.show_osd(title, &format!("{label}…"), None);
    }

    /// Fills the Version menu with the item's versions, when it has more
    /// than one.
    fn set_jellyfin_versions(&self) {
        let Some(playing) = self.jellyfin.borrow().clone() else {
            return;
        };
        let items: Vec<QualityItem> = playing
            .versions
            .iter()
            .map(|version| QualityItem {
                key: version.id.clone().into(),
                title: version.name.clone().into(),
                selected: version.id == playing.media_source_id,
            })
            .collect();
        self.window
            .global::<Media>()
            .set_video_versions(ModelRc::new(VecModel::from(items)));
    }

    /// A choice from the Version menu: the item loads again where it was,
    /// in that version, with the server's choice of its tracks (the
    /// tracks playing now are numbered as the old version numbers them).
    fn choose_jellyfin_version(&self, id: &str) {
        let Some(playing) = self.jellyfin.borrow().clone() else {
            return;
        };
        let Some(version) = playing
            .versions
            .iter()
            .find(|version| version.id == id && version.id != playing.media_source_id)
        else {
            return;
        };
        self.jellyfin_versions
            .borrow_mut()
            .insert(playing.entry.clone(), version.id.clone());
        self.reload_jellyfin(
            &playing,
            |reload| {
                reload.audio = None;
                reload.subtitle = None;
            },
            "Version",
            version.name.clone(),
        );
    }

    // ---- Jellyfin media segments ----------------------------------------

    fn reset_segments(&self) {
        *self.jellyfin_segments.borrow_mut() = Segments::default();
        self.offer_segment(None);
    }

    /// Asks the server for the Jellyfin file's media segments: whatever a
    /// plugin on it found. A video's only. `kept` are the segments of the
    /// playback this one reloads, whose spans skipped without asking stay
    /// skipped: one the user went back into isn't skipped again.
    fn fetch_segments(&self, kept: Option<Segments>) {
        let Some(playing) = self.jellyfin.borrow().clone() else {
            return;
        };
        let session = self.app().jellyfin();
        let Some(account) = session
            .account(&playing.server_id)
            .filter(|account| !playing.audio_only && account.server.user_id == playing.user_id)
        else {
            return;
        };
        let track = self.track.get();
        let weak = self.this.clone();
        let client = account.client;
        session::load(
            {
                let client = client.clone();
                let item_id = playing.item_id.clone();
                move || client.media_segments(&item_id)
            },
            move |result| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                // Another file (or the same again) has started since.
                if this.track.get() != track || this.jellyfin.borrow().is_none() {
                    return;
                }
                match result {
                    Ok(found) => {
                        let duration = playing.duration.or_else(|| {
                            let duration = this.state.borrow().duration;
                            (duration > 0.0).then_some(duration)
                        });
                        let mut segments = Segments::new(&found, duration);
                        if let Some(kept) = &kept {
                            segments.keep_skipped(kept);
                        }
                        *this.jellyfin_segments.borrow_mut() = segments;
                        this.check_segments();
                    }
                    Err(crate::jellyfin::api::Error::Unauthorized) => {
                        this.app()
                            .jellyfin()
                            .unauthorized(&playing.server_id, &client);
                    }
                    Err(error) => log::debug!("no media segments for {}: {error}", playing.entry),
                }
            },
        );
    }

    /// The position moved: a segment playing shows its Skip button, or is
    /// skipped, as the preferences say for its kind. Not before the file
    /// has started playing (mpv can't seek it yet), nor as it ends, when
    /// mpv no longer says where it is.
    fn check_segments(&self) {
        if self.jellyfin_segments.borrow().is_empty()
            || self.jellyfin_start_pending.get()
            || !self.position_known.get()
        {
            return;
        }
        let position = self.state.borrow().position;
        let prefs = self.app().prefs();
        let now = self
            .jellyfin_segments
            .borrow_mut()
            .at(position, |kind| segments::Action::of(&prefs, kind));
        match now {
            segments::Now::Nothing => self.offer_segment(None),
            segments::Now::Offer(span) => self.offer_segment(Some(span)),
            segments::Now::Skip(span) => {
                log::debug!("skipping {:?} to {:.1}", span.kind, span.end);
                self.offer_segment(None);
                self.seek_past(span);
            }
        }
    }

    fn offer_segment(&self, span: Option<Span>) {
        if self.jellyfin_offer.get() == span {
            return;
        }
        self.jellyfin_offer.set(span);
        let label = span.map_or("", |span| segments::button_label(span.kind));
        // The key that does what the button does, which nothing else shows.
        let key = span
            .and_then(|_| {
                self.app()
                    .bindings()
                    .iter()
                    .find(|(_, binding)| {
                        matches!(binding, Binding::Patina(action) if action == "skip-segment")
                    })
                    .map(|(combo, _)| combo.label())
            })
            .unwrap_or_default();
        let playback = self.window.global::<Playback>();
        playback.set_skip_key(key.into());
        playback.set_skip_label(label.into());
    }

    /// The Skip button, or a key bound to it: playback goes on at the end
    /// of the segment it offers.
    fn skip_segment(&self) {
        if let Some(span) = self.jellyfin_offer.get() {
            self.offer_segment(None);
            self.seek_past(span);
        }
    }

    /// Exact, since a seek to the keyframe before the end would land in
    /// the segment again. Credits that run to the end end the file, and the
    /// playlist plays on. The OSD says what was skipped, in the place of
    /// the seek's (the position before it, a key having been pressed just
    /// now) or the chapter's.
    fn seek_past(&self, span: Span) {
        self.last_user_action.set(None);
        self.player()
            .command_quiet(&["seek", &format!("{:.3}", span.end), "absolute+exact"]);
        self.show_osd(segments::skipped_label(span.kind), "", None);
    }

    // ---- Jellyfin lyrics -------------------------------------------------

    /// Empties the playlist's Lyrics tab, and with `keep_tab` leaves the
    /// tab, while the next file opens: between two songs with lyrics, the
    /// playlist would show for a moment in their place.
    fn clear_lyrics(&self, keep_tab: bool) {
        self.jellyfin_lyrics.borrow_mut().take();
        self.lyric_line.set(None);
        let media = self.window.global::<Media>();
        if media.get_lyrics().row_count() > 0 {
            media.set_lyrics(ModelRc::default());
        }
        media.set_lyric(-1);
        if !keep_tab {
            media.set_has_lyrics(false);
        }
    }

    /// Asks the server for the Jellyfin song's lyrics, when it has some.
    /// The Lyrics tab shows from now, its lines once they have come.
    fn fetch_lyrics(&self) {
        let Some(playing) = self.jellyfin.borrow().clone() else {
            return;
        };
        let session = self.app().jellyfin();
        let Some(account) = session
            .account(&playing.server_id)
            .filter(|account| playing.has_lyrics && account.server.user_id == playing.user_id)
        else {
            self.clear_lyrics(false);
            return;
        };
        self.window.global::<Media>().set_has_lyrics(true);
        let track = self.track.get();
        let weak = self.this.clone();
        let client = account.client;
        session::load(
            {
                let client = client.clone();
                let item_id = playing.item_id.clone();
                move || client.lyrics(&item_id)
            },
            move |result| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                // Another file (or the same again) has started since.
                if this.track.get() != track || this.jellyfin.borrow().is_none() {
                    return;
                }
                let lyrics = match result {
                    Ok(found) => found.as_ref().and_then(Lyrics::new),
                    Err(crate::jellyfin::api::Error::Unauthorized) => {
                        this.app()
                            .jellyfin()
                            .unauthorized(&playing.server_id, &client);
                        None
                    }
                    Err(error) => {
                        log::debug!("no lyrics for {}: {error}", playing.entry);
                        None
                    }
                };
                this.show_lyrics(lyrics);
            },
        );
    }

    fn show_lyrics(&self, lyrics: Option<Lyrics>) {
        let Some(lyrics) = lyrics else {
            self.clear_lyrics(false);
            return;
        };
        let lines: Vec<LyricItem> = lyrics
            .lines
            .iter()
            .enumerate()
            .map(|(index, line)| LyricItem {
                text: line.text.clone().into(),
                time: lyrics.plays_from(index).map_or(-1.0, |start| start as f32),
            })
            .collect();
        let media = self.window.global::<Media>();
        media.set_lyrics_timed(lyrics.timed);
        media.set_lyrics(ModelRc::new(VecModel::from(lines)));
        media.set_lyric(-1);
        media.set_has_lyrics(true);
        self.lyric_line.set(None);
        *self.jellyfin_lyrics.borrow_mut() = Some(lyrics);
        self.follow_lyrics();
    }

    /// The position moved: timed lyrics follow it to the line being sung.
    /// Not at the file's end, where mpv no longer says where it is.
    fn follow_lyrics(&self) {
        let line = match &*self.jellyfin_lyrics.borrow() {
            Some(lyrics) if self.position_known.get() => {
                lyrics.line_at(self.state.borrow().position)
            }
            _ => return,
        };
        if self.lyric_line.replace(line) != line {
            self.window
                .global::<Media>()
                .set_lyric(line.map_or(-1, |line| line as i32));
        }
    }

    /// Seek-bar previews from the server's trickplay images, when the
    /// server has them for the version playing and previews are on.
    fn start_trickplay(&self, playing: &Playing) {
        let prefs = self.app().prefs();
        if !prefs.thumbnails || playing.audio_only {
            return;
        }
        let Some(account) = self
            .app()
            .jellyfin()
            .account(&playing.server_id)
            .filter(|account| account.server.user_id == playing.user_id)
        else {
            return;
        };
        let width = prefs.thumbnail_width.clamp(40, 600) * 2;
        *self.jellyfin_tiles.borrow_mut() = trickplay::Tiles::new(account.client, playing, width);
    }

    // ---- Online video ---------------------------------------------------

    /// yt-dlp's title for the web video that has just loaded, for its
    /// History entry, which was recorded as it loaded and may have mpv's
    /// stand-in, its `filename`, for want of one: mpv 0.42's yt-dlp hook
    /// gives the title later than 0.41's did (player::give_ytdl_title
    /// gives mpv the title in time where it would have none at all). By the
    /// file's path, which still names it here: the reply comes before mpv
    /// says the next file has begun. A Jellyfin item's and a YouTube
    /// section video's titles are Patina's.
    fn title_from_ytdl(&self, title: &str) {
        if self.jellyfin.borrow().is_some() {
            return;
        }
        let state = self.state.borrow();
        if self.section_title(&state.path).is_some() {
            return;
        }
        let (path, filename) = (state.path.clone(), state.filename.clone());
        drop(state);
        // Deferred: the app may be borrowing its windows right now.
        if let Some(app) = self.app.upgrade() {
            let title = title.to_owned();
            Timer::single_shot(Duration::ZERO, move || {
                app.retitle_history(&path, &title, &filename)
            });
        }
    }

    /// Fills the Video Quality and Audio Quality menus for what yt-dlp said
    /// about the file (or empties them).
    fn set_online(&self, media: Option<Rc<ytdl::Media>>) {
        let globals = self.window.global::<Media>();
        let path = self.state.borrow().path.clone();
        let choice = self
            .qualities
            .borrow()
            .get(&path)
            .cloned()
            .unwrap_or_default();
        let item = |key: &str, title: String, selected: bool| QualityItem {
            key: key.into(),
            title: title.into(),
            selected,
        };
        let automatic = |playing: Option<&str>| match playing {
            Some(playing) => format!("Automatic ({playing})"),
            None => "Automatic".to_owned(),
        };
        let (video, audio) = match &media {
            Some(media) => {
                let mut video = Vec::new();
                if !media.video.is_empty() {
                    let playing = choice
                        .video
                        .is_none()
                        .then(|| media.playing_video.as_deref())
                        .flatten()
                        .and_then(|key| media.video_label(key));
                    video.push(item("auto", automatic(playing), choice.video.is_none()));
                    video.extend(media.video.iter().map(|quality| {
                        item(
                            &quality.key,
                            quality.label.clone(),
                            choice.video.as_deref() == Some(quality.key.as_str()),
                        )
                    }));
                }
                let mut audio = Vec::new();
                if !media.audio.is_empty() {
                    let playing = choice
                        .audio
                        .is_none()
                        .then(|| media.playing_audio.as_deref())
                        .flatten()
                        .and_then(|id| media.audio_label(id));
                    audio.push(item("auto", automatic(playing), choice.audio.is_none()));
                    audio.extend(media.audio.iter().map(|format| {
                        item(
                            &format.id,
                            format.label.clone(),
                            choice.audio.as_deref() == Some(format.id.as_str()),
                        )
                    }));
                }
                (video, audio)
            }
            None => (Vec::new(), Vec::new()),
        };
        globals.set_video_qualities(ModelRc::new(VecModel::from(video)));
        globals.set_audio_qualities(ModelRc::new(VecModel::from(audio)));
        globals.set_online(media.is_some());
        *self.online.borrow_mut() = media;
    }

    /// A choice from the Video Quality or Audio Quality menu ("auto" to
    /// leave it to the preferences): the file loads again with it, where it
    /// was.
    fn choose_quality(&self, video: Option<&str>, audio: Option<&str>) {
        if let Some(key) = video
            && self.jellyfin.borrow().is_some()
        {
            self.choose_jellyfin_quality(key);
            return;
        }
        let Some(media) = self.online.borrow().clone() else {
            return;
        };
        let (path, position) = {
            let state = self.state.borrow();
            (state.path.clone(), state.position)
        };
        let pick = |key: &str| (key != "auto").then(|| key.to_owned());
        let mut choices = self.qualities.borrow_mut();
        let old = choices.get(&path).cloned().unwrap_or_default();
        let mut choice = old.clone();
        if let Some(key) = video {
            choice.video = pick(key);
        }
        if let Some(id) = audio {
            choice.audio = pick(id);
        }
        choice.format = (choice.video.is_some() || choice.audio.is_some()).then(|| {
            media.format(
                choice.video.as_deref(),
                choice.audio.as_deref(),
                &if self.from_section.get() {
                    self.section_filter()
                } else {
                    self.app().prefs().ytdl_video_filter()
                },
            )
        });
        if choice == old {
            return;
        }
        let (title, label) = match (video, audio) {
            (Some(_), _) => (
                "Video Quality",
                choice
                    .video
                    .as_deref()
                    .and_then(|key| media.video_label(key))
                    .unwrap_or("Automatic"),
            ),
            _ => (
                "Audio Quality",
                choice
                    .audio
                    .as_deref()
                    .and_then(|id| media.audio_label(id))
                    .unwrap_or("Automatic"),
            ),
        };
        let label = label.to_owned();
        if choice == QualityChoice::default() {
            choices.remove(&path);
        } else {
            choices.insert(path.clone(), choice);
        }
        drop(choices);
        *self.resume_at.borrow_mut() = Some((path.clone(), position));
        *self.quality_message.borrow_mut() = Some((path, title, label.clone()));
        self.player().command(&["playlist-play-index", "current"]);
        // The reload changes tracks, which isn't news.
        self.last_user_action.set(None);
        self.show_osd(title, &format!("{label}…"), None);
    }

    /// Downloads what is playing, in the quality it plays in.
    fn download_video(&self) {
        let Some(media) = self.online.borrow().clone() else {
            return;
        };
        // One opened from the section goes as it does from there.
        let video = self
            .from_section
            .get()
            .then(|| VideoId::from_watch_url(&self.state.borrow().path))
            .flatten();
        // Only an `ffmpeg-location` of the user's matters here, and a video
        // from the section takes none of their options.
        let prefs = self.app().prefs();
        let raw = if video.is_some() {
            prefs.ytdl_options_for_section()
        } else {
            prefs.ytdl_raw_options.clone()
        };
        let ffmpeg = crate::downloads::Ffmpeg::for_options(&raw);
        // Refused as the section refuses it, though only for the package's
        // ffmpeg, which can't record one; the user's own may.
        if media.live && !ffmpeg.records_live() {
            log::info!("not downloading {}: a live stream", media.title);
            self.show_message(
                "Can't Download a Live Stream",
                "It can be downloaded once it has ended.",
                4.0,
            );
            return;
        }
        let request = crate::downloads::Request {
            url: if media.url.is_empty() {
                self.state.borrow().path.clone()
            } else {
                media.url.clone()
            },
            title: media.title.clone(),
            format: crate::downloads::download_format(media.format_id.as_deref(), &ffmpeg),
            video,
        };
        if self.app().download(request) {
            self.show_osd("Downloading", &media.title, None);
        }
    }

    // ---- The YouTube section's videos -----------------------------------

    fn section_title(&self, path: &str) -> Option<String> {
        if !self.from_section.get() {
            return None;
        }
        self.app().youtube().title_of(path)
    }

    /// The YouTube video playing, if it is one: by its one address however it
    /// was opened, and by its file when the section opened that.
    fn video_playing(&self, state: &PlaybackState) -> Option<VideoId> {
        if state.idle {
            return None;
        }
        VideoId::from_watch_url(&state.path).or_else(|| {
            self.from_section
                .get()
                .then(|| self.app().youtube().video_at(&state.path))
                .flatten()
        })
    }

    fn start_sitting(&self) {
        let video = self.video_playing(&self.state.borrow());
        *self.sitting.borrow_mut() = video.map(Sitting::new);
    }

    /// A video's time in the player is over: its mark and progress strip learn
    /// how it went.
    fn end_sitting(&self) {
        let seen = self.sitting.borrow_mut().take().and_then(Sitting::end);
        if let Some(seen) = seen {
            let app = self.app();
            app.youtube().note_watch(&app.prefs(), &seen);
        }
    }

    fn section_video_over(&self, changed: &HashSet<Prop>) -> bool {
        let live = self
            .online
            .borrow()
            .as_ref()
            .is_some_and(|media| media.live);
        video_over(&self.state.borrow(), changed, live)
    }

    /// One thing mpv's yt-dlp hook said went wrong. The first that says anything
    /// is what happened.
    fn hook_said(&self, text: &str) {
        let mut failure = self.hook_failure.borrow_mut();
        if failure.is_none() {
            *failure = crate::youtube::ytdlp::hook_failure(text);
        }
    }

    /// A video from the section didn't open. The section says why as it comes
    /// back. What is wrong with one video leaves the next in a list to try;
    /// what stops this one, a block or the network, stops those too, and there
    /// is no use in asking for each.
    fn section_video_failed(
        &self,
        name: &str,
        hook: Option<crate::youtube::Error>,
        mpv_said: Option<String>,
    ) {
        let stop = hook.as_ref().is_some_and(|hook| {
            !hook.kind.about_the_video() && hook.kind != crate::youtube::Failure::Failed
        });
        let detail = hook
            .map(|hook| hook.said())
            .or(mpv_said)
            .unwrap_or_default();
        // Opened from Recent, with no section here to say it.
        match self.youtube().filter(|youtube| youtube.is_shown()) {
            Some(youtube) => youtube.note(format!("Could not play {name}. {detail}")),
            None => self.show_load_error(format!("Could not open {name}\n{detail}")),
        }
        if stop {
            self.player().command(&["stop"]);
        } else if !self.on_last_entry() {
            self.show_osd("Could not play", name, None);
        }
    }

    /// The largest the section's default goes, for the screen the window is on
    /// now.
    fn section_filter(&self) -> String {
        let screen = self
            .window
            .window()
            .with_winit_window(|winit| {
                let size = winit.current_monitor()?.size();
                Some((size.width, size.height))
            })
            .flatten();
        playing::video_filter(&self.app().prefs().youtube_quality, screen)
    }

    /// The format a video from the section downloads in: the yt-dlp format
    /// preference, or else the quality it plays in. It always says, or yt-dlp
    /// would fetch every video at its largest.
    pub fn section_download_format(&self) -> String {
        let prefs = self.app().prefs();
        let own = prefs.ytdl_format.trim();
        if !own.is_empty() {
            return own.to_owned();
        }
        playing::download_format(
            &self.section_filter(),
            crate::downloads::Ffmpeg::for_options(&prefs.ytdl_options_for_section()).found(),
        )
    }

    /// What the load hook needs for an entry the section sent, gathered here
    /// on the interface thread, where the marks and the screen are.
    fn section_load(&self) -> Option<SectionLoad> {
        if !self.from_section.get() {
            return None;
        }
        let app = self.app();
        let prefs = app.prefs();
        let session = app.youtube();
        let entries = self
            .section_list
            .borrow()
            .iter()
            .map(|source| {
                let start = session
                    .video_at(source)
                    .and_then(|id| session.resume_from(&prefs, &id));
                (
                    source.clone(),
                    SectionEntry {
                        title: session.title_of(source),
                        start,
                    },
                )
            })
            .collect();
        Some(SectionLoad {
            format: prefs
                .ytdl_format
                .trim()
                .is_empty()
                .then(|| playing::play_format(&self.section_filter())),
            options: Secret(prefs.ytdl_options_for_section().as_str().into()),
            entries,
        })
    }

    /// Whether what plays is on Watch Later, for the menu's item.
    fn show_watch_later(&self, state: &PlaybackState) {
        let media = self.window.global::<Media>();
        let video = self.video_playing(state);
        media.set_youtube_video(video.is_some());
        media.set_on_watch_later(video.is_some_and(|video| self.app().youtube().is_saved(&video)));
    }

    /// The YouTube section's lists have changed.
    pub fn watch_later_changed(&self) {
        self.show_watch_later(&self.state.borrow());
    }

    /// File › Save to Watch Later, for the video playing, with what yt-dlp said
    /// of it.
    fn toggle_watch_later(&self) {
        let Some(id) = self.video_playing(&self.state.borrow()) else {
            return;
        };
        let session = self.app().youtube();
        let title = self.state.borrow().title.clone();
        if session.is_saved(&id) {
            session.unsave_video(&id);
            self.show_osd("Removed from Watch Later", &title, None);
            return;
        }
        let mut video = crate::youtube::Video::new(id);
        video.title = crate::youtube::clean_text(&title);
        if let Some(media) = self.online.borrow().as_ref() {
            video.channel = media
                .channel
                .as_deref()
                .map(crate::youtube::clean_text)
                .unwrap_or_default();
            video.channel_id = media
                .channel_id
                .as_deref()
                .and_then(crate::youtube::ChannelId::parse);
        }
        let duration = self.state.borrow().duration;
        if duration > 0.0 {
            video.duration = Some(duration as u64);
        }
        session.save_video(video);
        self.show_osd("Saved to Watch Later", &title, None);
    }

    // ---- Online subtitles -----------------------------------------------

    /// Subtitles › Find Online Subtitles: the dialog, searching at once for
    /// what plays.
    fn find_online_subtitles(self: &Rc<Self>) {
        let text = self.online_search_text();
        let online = self.window.global::<OnlineSubs>();
        online.set_query(text.clone().into());
        online.set_results(ModelRc::default());
        online.set_selected(-1);
        self.online_found.borrow_mut().clear();
        self.window.set_dialog("online-subtitles".into());
        self.search_online(text, false);
    }

    /// What to search for: a local file's name, or a stream's title.
    fn online_search_text(&self) -> String {
        let state = self.state.borrow();
        if state.path.is_empty() || util::is_url(&state.path) {
            return state.title.clone();
        }
        std::path::Path::new(&state.path)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| state.title.clone())
    }

    /// IINA's automatic search: when a local video of 20 minutes or more
    /// has no subtitles a moment after it opens (Patina's own matching has
    /// had its turn), a subtitle made for the very file is loaded.
    fn search_online_automatically(self: &Rc<Self>) {
        let prefs = self.app().prefs();
        if !prefs.online_sub_auto || prefs.opensubtitles_api_key.trim().is_empty() {
            return;
        }
        let path = self.state.borrow().path.clone();
        if path.is_empty() || util::is_url(&path) {
            return;
        }
        let weak = Rc::downgrade(self);
        Timer::single_shot(Duration::from_secs(1), move || {
            let Some(this) = weak.upgrade() else {
                return;
            };
            let wanted = {
                let state = this.state.borrow();
                state.path == path
                    && state.duration >= 20.0 * 60.0
                    && state.tracks(TrackKind::Sub).next().is_none()
            };
            if wanted {
                let text = this.online_search_text();
                this.search_online(text, true);
            }
        });
    }

    /// Searches OpenSubtitles on a thread of its own; the dialog shows what
    /// comes back, unless this is the automatic search.
    fn search_online(self: &Rc<Self>, text: String, automatic: bool) {
        let prefs = self.app().prefs();
        let (key, username) = (
            prefs.opensubtitles_api_key.clone(),
            prefs.opensubtitles_username.clone(),
        );
        let languages = sub_languages(&prefs);
        let path = self.state.borrow().path.clone();
        let request = self.online_request.get() + 1;
        self.online_request.set(request);
        if !automatic {
            let online = self.window.global::<OnlineSubs>();
            online.set_busy(true);
            online.set_failed(false);
            online.set_status("Searching…".into());
            online.set_results(ModelRc::default());
            online.set_selected(-1);
            self.online_found.borrow_mut().clear();
        }
        let local = (!path.is_empty() && !util::is_url(&path)).then(|| path.clone());
        let (sender, receiver) = async_channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name("opensubtitles".into())
            .spawn(move || {
                let result = opensubtitles::shared(&key, &username).and_then(|client| {
                    let hash = local.and_then(|path| {
                        opensubtitles::hash(std::path::Path::new(&path)).unwrap_or_else(|error| {
                            log::debug!("no OpenSubtitles hash for {path}: {error}");
                            None
                        })
                    });
                    client.search(&opensubtitles::Query {
                        languages,
                        hash,
                        text,
                    })
                });
                let _ = sender.send_blocking(result);
            });
        if let Err(error) = spawned {
            log::warn!("could not search for subtitles: {error}");
            if !automatic && self.online_request.get() == request {
                let online = self.window.global::<OnlineSubs>();
                online.set_busy(false);
                online.set_failed(true);
                online.set_status("Could not start subtitle search.".into());
            }
            return;
        }
        let weak = Rc::downgrade(self);
        let spawned = slint::spawn_local(async move {
            let received = receiver.recv().await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            if this.online_request.get() != request {
                return;
            }
            let Ok(result) = received else {
                if !automatic {
                    let online = this.window.global::<OnlineSubs>();
                    online.set_busy(false);
                    online.set_failed(true);
                    online.set_status("Subtitle search interrupted.".into());
                }
                return;
            };
            if automatic {
                // Only one made for this very file, and only if it still plays.
                let exact = result
                    .ok()
                    .and_then(|found| found.into_iter().find(|found| found.exact));
                if let Some(exact) = exact
                    && this.state.borrow().path == path
                {
                    this.download_online(exact, true);
                }
                return;
            }
            let online = this.window.global::<OnlineSubs>();
            online.set_busy(false);
            match result {
                Ok(found) => {
                    let rows: Vec<OnlineSubtitle> = found
                        .iter()
                        .map(|found| OnlineSubtitle {
                            title: found.file_name.clone().into(),
                            detail: describe_online(found).into(),
                            exact: found.exact,
                        })
                        .collect();
                    let exact = found.iter().filter(|found| found.exact).count();
                    online.set_status(
                        match (found.len(), exact) {
                            (1, 1) => "One found, made for this file.".to_owned(),
                            (1, _) => "One found.".to_owned(),
                            (count, 0) => format!("{count} found."),
                            (count, exact) => format!("{count} found, {exact} made for this file."),
                        }
                        .into(),
                    );
                    online.set_failed(false);
                    online.set_results(ModelRc::new(VecModel::from(rows)));
                    online.set_selected(0);
                    *this.online_found.borrow_mut() = found;
                }
                Err(error) => {
                    online.set_failed(error != opensubtitles::Error::NotFound);
                    online.set_status(error.to_string().into());
                }
            }
        });
        if let Err(error) = spawned {
            log::warn!("{error}");
            if !automatic && self.online_request.get() == request {
                let online = self.window.global::<OnlineSubs>();
                online.set_busy(false);
                online.set_failed(true);
                online.set_status("Could not wait for subtitle search.".into());
            }
        }
    }

    /// Downloads one subtitle on a thread of its own, into Patina's own
    /// folder, and loads it into what plays.
    fn download_online(self: &Rc<Self>, found: opensubtitles::Found, automatic: bool) {
        let app = self.app();
        let prefs = app.prefs();
        let (key, username) = (
            prefs.opensubtitles_api_key.clone(),
            prefs.opensubtitles_username.clone(),
        );
        let folder = app.paths().online_subtitles_dir();
        let path = self.state.borrow().path.clone();
        let request = self.online_request.get() + 1;
        self.online_request.set(request);
        if !automatic {
            let online = self.window.global::<OnlineSubs>();
            online.set_busy(true);
            online.set_failed(false);
            online.set_status(format!("Downloading {}…", found.file_name).into());
        }
        let file_id = found.file_id;
        let (sender, receiver) = async_channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name("opensubtitles".into())
            .spawn(move || {
                let result = opensubtitles::shared(&key, &username)
                    .and_then(|client| client.download(file_id))
                    .and_then(|downloaded| {
                        // Named for the file it is, so different videos'
                        // "English.srt" don't meet.
                        let saved = folder.join(format!(
                            "{file_id} {}",
                            safe_file_name(&downloaded.file_name)
                        ));
                        std::fs::create_dir_all(&folder)
                            .and_then(|()| std::fs::write(&saved, &downloaded.contents))
                            .map_err(|error| {
                                opensubtitles::Error::Network(format!(
                                    "could not save {}: {error}",
                                    saved.display()
                                ))
                            })?;
                        Ok((saved, downloaded.file_name, downloaded.remaining))
                    });
                let _ = sender.send_blocking(result);
            });
        if let Err(error) = spawned {
            log::warn!("could not download subtitles: {error}");
            if !automatic {
                self.window.global::<OnlineSubs>().set_busy(false);
            }
            return;
        }
        let weak = Rc::downgrade(self);
        let spawned = slint::spawn_local(async move {
            let Ok(result) = receiver.recv().await else {
                if let Some(this) = weak.upgrade()
                    && this.online_request.get() == request
                    && !automatic
                {
                    this.window.global::<OnlineSubs>().set_busy(false);
                }
                return;
            };
            let Some(this) = weak.upgrade() else {
                return;
            };
            let current = this.online_request.get() == request;
            if current && !automatic {
                this.window.global::<OnlineSubs>().set_busy(false);
            }
            match result {
                // For the file it was found for, if still current and playing.
                Ok((saved, name, remaining))
                    if (current || automatic)
                        && this.is_running()
                        && this.state.borrow().path == path =>
                {
                    let saved = saved.to_string_lossy().into_owned();
                    let language = found.language.clone();
                    this.player()
                        .command(&["sub-add", &saved, "select", &name, &language]);
                    if current && !automatic {
                        this.window.set_dialog(SharedString::new());
                    }
                    let detail = match remaining {
                        Some(1) => format!("{name} · 1 download left today"),
                        Some(left) if left >= 0 => format!("{name} · {left} downloads left today"),
                        _ => name,
                    };
                    this.show_osd("Subtitles Downloaded", &detail, None);
                }
                Ok(_) => {}
                Err(error) if automatic => log::info!("automatic subtitle download: {error}"),
                Err(error) => {
                    if current {
                        let online = this.window.global::<OnlineSubs>();
                        online.set_failed(true);
                        online.set_status(error.to_string().into());
                    }
                }
            }
        });
        if let Err(error) = spawned {
            log::warn!("{error}");
            if !automatic {
                self.window.global::<OnlineSubs>().set_busy(false);
            }
        }
    }

    /// The subtitle showing, when it is one downloaded from OpenSubtitles.
    fn downloaded_subtitle<'a>(&self, state: &'a PlaybackState) -> Option<&'a Track> {
        let folder = self.app.upgrade()?.paths().online_subtitles_dir();
        state.tracks(TrackKind::Sub).find(|track| {
            track.selected
                && track.main_selection == Some(0)
                && track.external
                && std::path::Path::new(&track.external_filename).starts_with(&folder)
        })
    }

    /// Subtitles › Save Downloaded Subtitle: copies it where the user
    /// chooses, beside the video to begin with, under its own name.
    fn save_downloaded_subtitle(self: &Rc<Self>) {
        let (source, name, folder) = {
            let state = self.state.borrow();
            let Some(track) = self.downloaded_subtitle(&state) else {
                return;
            };
            let name = if track.title.is_empty() {
                file_name(&track.external_filename)
            } else {
                track.title.clone()
            };
            let folder = (!util::is_url(&state.path))
                .then(|| {
                    std::path::Path::new(&state.path)
                        .parent()
                        .map(std::path::Path::to_path_buf)
                })
                .flatten();
            (
                std::path::PathBuf::from(&track.external_filename),
                name,
                folder,
            )
        };
        let mut dialog = self
            .app()
            .dialog_for(Some(self))
            .set_title("Save Downloaded Subtitle")
            .set_file_name(&name);
        if let Some(folder) = folder {
            dialog = dialog.set_directory(folder);
        }
        let weak = Rc::downgrade(self);
        let spawned = slint::spawn_local(async move {
            let Some(target) = dialog.save_file().await else {
                return;
            };
            let target = target.path().to_path_buf();
            let Some(this) = weak.upgrade() else {
                return;
            };
            match std::fs::copy(&source, &target) {
                Ok(_) => this.show_osd("Subtitle Saved", &target.to_string_lossy(), None),
                Err(error) => {
                    this.show_osd("Could not save the subtitle", &error.to_string(), None)
                }
            }
        });
        if let Err(error) = spawned {
            log::warn!("{error}");
        }
    }

    // ---- Seek-bar thumbnails --------------------------------------------

    fn reset_thumbnails(&self) {
        self.thumbnail_job.borrow_mut().take();
        self.thumbnails.borrow_mut().clear();
        self.thumbnail_path.borrow_mut().clear();
        self.jellyfin_tiles.borrow_mut().take();
        self.window.global::<Playback>().set_preview_ready(false);
    }

    /// Starts making thumbnails once a local video's duration and size are
    /// known, as IINA does (never for streams or audio). A Jellyfin item's
    /// come from the server, as its trickplay images (`start_trickplay`).
    fn maybe_start_thumbnails(&self, state: &PlaybackState) {
        let app = self.app();
        let prefs = app.prefs();
        let eligible = prefs.thumbnails
            && !state.idle
            && state.duration > 1.0
            && state.video.is_some()
            && !state.is_audio_only()
            && !state.path.is_empty()
            && !util::is_url(&state.path)
            && *self.thumbnail_path.borrow() != state.path;
        if !eligible {
            return;
        }
        *self.thumbnail_path.borrow_mut() = state.path.clone();
        *self.thumbnails.borrow_mut() = vec![None; thumbnails::COUNT];
        let (job, updates) = thumbnails::start(thumbnails::Request {
            path: state.path.clone().into(),
            duration: state.duration,
            width: prefs.thumbnail_width.clamp(40, 600) * 2,
            cache_dir: Some(app.paths().thumbnail_cache_dir()),
            cache_limit_bytes: prefs.thumbnail_cache_mb.saturating_mul(1 << 20),
        });
        *self.thumbnail_job.borrow_mut() = Some(job);
        let this = self.this.clone();
        let path = state.path.clone();
        let spawned = slint::spawn_local(async move {
            while let Ok(update) = updates.recv().await {
                let Some(this) = this.upgrade() else { break };
                if *this.thumbnail_path.borrow() != path {
                    break;
                }
                match update {
                    thumbnails::Update::Ready(index, thumbnail) => {
                        let buffer =
                            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                                &thumbnail.rgba,
                                thumbnail.width,
                                thumbnail.height,
                            );
                        if let Some(slot) = this.thumbnails.borrow_mut().get_mut(index) {
                            *slot = Some(slint::Image::from_rgba8(buffer));
                        }
                    }
                    thumbnails::Update::Finished => break,
                }
            }
        });
        if let Err(error) = spawned {
            log::warn!("could not receive thumbnails: {error}");
        }
    }

    /// Fills in the seek preview for `time`: the nearest thumbnail made so
    /// far and the chapter there.
    fn show_preview(&self, time: f64) {
        let state = self.state.borrow();
        let playback = self.window.global::<Playback>();
        let chapter = state
            .chapters
            .iter()
            .rev()
            .find(|chapter| chapter.time <= time)
            .map(|chapter| chapter.title.clone())
            .unwrap_or_default();
        playback.set_preview_chapter(chapter.into());

        self.preview_time.set(time);
        let tiles = self.jellyfin_tiles.borrow().clone();
        if let Some(tiles) = tiles {
            let weak = self.this.clone();
            let thumbnail = tiles.thumbnail(time, move || {
                if let Some(this) = weak.upgrade() {
                    this.show_preview(this.preview_time.get());
                }
            });
            match thumbnail {
                Some(image) => {
                    playback.set_preview_image(image);
                    playback.set_preview_ready(true);
                }
                None => playback.set_preview_ready(false),
            }
            return;
        }
        let thumbnails = self.thumbnails.borrow();
        if thumbnails.is_empty() || state.duration <= 0.0 {
            playback.set_preview_ready(false);
            return;
        }
        let wanted = ((time / state.duration) * thumbnails::COUNT as f64)
            .floor()
            .clamp(0.0, (thumbnails::COUNT - 1) as f64) as usize;
        // Use the closest thumbnail available while the rest are made.
        let nearest = (0..thumbnails::COUNT)
            .flat_map(|distance| [wanted.checked_sub(distance), Some(wanted + distance)])
            .flatten()
            .find_map(|index| thumbnails.get(index).cloned().flatten());
        match nearest {
            Some(image) => {
                playback.set_preview_image(image);
                playback.set_preview_ready(true);
            }
            None => playback.set_preview_ready(false),
        }
    }

    // ---- Recent files ---------------------------------------------------

    pub fn refresh_recent(&self) {
        let app = self.app();
        let (items, resume) = app.recent_items();
        let media = self.window.global::<Media>();
        let items: Vec<RecentItem> = items
            .into_iter()
            .map(|entry| RecentItem {
                detail: app.source_place(&entry.path).into(),
                title: entry.title.into(),
                path: entry.path.into(),
                kind: entry.kind.into(),
            })
            .collect();
        media.set_recent(ModelRc::new(VecModel::from(items)));
        media.set_resume_title(resume.title.into());
        media.set_resume_path(resume.path.into());
        media.set_resume_progress(resume.progress);
    }

    // ---- Shutdown -------------------------------------------------------

    /// Closes the window and shuts down its mpv core.
    pub fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        self.osd_timer.stop();
        self.error_timer.stop();
        self.eq_timer.stop();
        self.drop_timer.stop();
        self.music_snap_timer.stop();
        self.osd_fallback_timer.stop();
        self.jellyfin_timer.stop();
        self.end_sitting();
        {
            let state = self.state.borrow();
            // A file still opening keeps where History says it was, as at
            // its end.
            if !state.idle && !self.loading.get() {
                self.app().update_history(
                    &state.path,
                    self.last_position.get().get(),
                    state.duration,
                );
            }
            self.app().update_prefs(|prefs| prefs.volume = state.volume);
        }
        // The window's end is the playback's: mpv says nothing more once
        // it is shut down.
        self.jellyfin_ended();
        self.reset_thumbnails();
        self.library.borrow_mut().take();
        if let Some(youtube) = self.youtube.borrow_mut().take() {
            youtube.closed();
        }
        // Hiding the window tears down its renderer, which frees mpv's render
        // context while the GL context is still current; without OpenGL the
        // render thread frees its own.
        let _ = self.window.hide();
        self.software_video.borrow_mut().take();
        if let Some(mut player) = self.player.borrow_mut().take() {
            player.shutdown();
        }
        self.app().window_closed(self);
    }
}

/// The player window as music mode found it.
struct MusicRestore {
    /// None to fit the window to the video instead: it was full screen, or
    /// not shown yet.
    size: Option<slint::LogicalSize>,
    maximized: bool,
    /// The sidebar, which is music mode's drawer.
    sidebar_open: bool,
    sidebar_tab: SharedString,
}

/// Where a picture-in-picture request for an opening file stands.
#[derive(Clone, Copy, PartialEq)]
enum PipPending {
    No,
    /// Asked for; the file hasn't started.
    Asked,
    /// Its file has started: enter on its video, forget at its end.
    Opening,
}

/// The size the window goes back to when it is idle again. A video fits
/// the window to itself, and what comes back when it ends, the welcome
/// screen, the library or the YouTube section, would otherwise keep that
/// size: a Short's tall one, or one too small for the library's tabs.
/// IINA's welcome screen is a window of its own, whose size no video
/// changes; this window takes back the size it had before.
#[derive(Clone, Copy, Debug, PartialEq)]
enum IdleSize {
    /// Nothing to go back to: the window has gone back already, or has
    /// not left an idle screen yet.
    Kept,
    /// The window was full screen, maximized, in picture-in-picture or in
    /// music mode when it left the idle screen, which had no size of its
    /// own to note. Left by the user while something plays, the window
    /// is in one of its own again, at the idle screen's size from before,
    /// until a video fits or scales it (see `fitting`); staying so, it
    /// has nothing to go back to.
    Framed,
    /// The window opened straight into something to play, from the
    /// command line, a link or the system, so it never was idle at a size
    /// of its own: the size a window opens to.
    Opening,
    /// The idle screen's size as it left it.
    Size(slint::LogicalSize),
}

impl IdleSize {
    /// What there is to go back to as a window starts playing what it was
    /// opened with (`pending`): it has had no idle screen of its own to go
    /// back to, whatever size it is at now.
    fn opened_with(self, pending: bool) -> Self {
        if pending { Self::Opening } else { self }
    }

    /// What there is to go back to as a load starts in a window that is
    /// `idle` or not. Whatever the idle screen is, the welcome screen as
    /// much as the library or the YouTube section, a load into an idle
    /// window notes its size, appended to the playlist as much as in its
    /// place: appended sources start a playlist from the idle screen as
    /// surely (`append-play`), and fit the window to their video just the
    /// same. A load into a window already playing notes nothing.
    fn loaded(self, idle: bool, size: Option<slint::LogicalSize>) -> Self {
        if idle { self.left(size) } else { self }
    }

    /// What there is to go back to once a load has replaced the idle
    /// screen, whose size is `size` if the window is in a window of its
    /// own, and None otherwise. A size still to be gone back to stays: it
    /// is the idle screen's own, the window having not been at it again
    /// yet (full screen, or a load right as the window went idle).
    fn left(self, size: Option<slint::LogicalSize>) -> Self {
        match (self, size) {
            (Self::Kept | Self::Framed, Some(size)) => Self::Size(size),
            (Self::Kept, None) => Self::Framed,
            (kept, _) => kept,
        }
    }

    /// A video is about to fit or scale the window, whose size is `size`
    /// if the window is in a window of its own. After a load from a full
    /// screen or maximized idle screen, that is the first size of its own
    /// it has had since, and the last before the video changes it.
    fn fitting(self, size: Option<slint::LogicalSize>) -> Self {
        match (self, size) {
            (Self::Framed, Some(size)) => Self::Size(size),
            (kept, _) => kept,
        }
    }

    /// The window is idle again: the size for it now, if any, and what is
    /// left to go back to. Full screen, maximized, in picture-in-picture
    /// or in music mode (`framed`), the window is not resized, and the
    /// size waits for it to be in a window of its own again. `opening`
    /// is the size a window opens to on its screen.
    fn back(self, framed: bool, opening: slint::LogicalSize) -> (Option<slint::LogicalSize>, Self) {
        match self {
            Self::Kept | Self::Framed => (None, Self::Kept),
            waiting if framed => (None, waiting),
            Self::Opening => (Some(opening), Self::Kept),
            Self::Size(size) => (Some(size), Self::Kept),
        }
    }
}

/// Of `entries`, those that may open again elsewhere, copied, played in
/// another window or saved as a playlist (see PlaylistEntry::may_reopen).
/// Those of a link's playlist stay a link's wherever they open, so that
/// playlists they name are screened too.
fn reopenable_entries<'a>(
    entries: impl IntoIterator<Item = &'a PlaylistEntry>,
    links: &crate::scheme::LinkSources,
) -> Vec<&'a PlaylistEntry> {
    let entries: Vec<&PlaylistEntry> = entries.into_iter().collect();
    let kept: Vec<&PlaylistEntry> = entries
        .iter()
        .copied()
        .filter(|entry| entry.may_reopen(links))
        .collect();
    let kept_paths: HashSet<&str> = kept.iter().map(|entry| entry.filename.as_str()).collect();
    let linked: Vec<String> = entries
        .iter()
        .filter(|entry| {
            kept_paths.contains(entry.filename.as_str())
                && crate::scheme::from_link(links, &entry.playlist)
        })
        .map(|entry| entry.filename.clone())
        .collect();
    if !linked.is_empty() {
        crate::scheme::note_link_sources(links, &linked);
    }
    kept
}

/// DEFAULT_SIZE, shrunk in its shape to SCREEN_SHARE of a screen too small
/// for it, though not below the window's least (app.slint's min-width and
/// min-height). Unchanged when the screen isn't known.
fn fit_default(screen: Option<(f64, f64)>) -> (f64, f64) {
    let (width, height) = (DEFAULT_SIZE.width as f64, DEFAULT_SIZE.height as f64);
    let Some((screen_w, screen_h)) = screen.filter(|(w, h)| *w > 0.0 && *h > 0.0) else {
        return (width, height);
    };
    let factor = (screen_w * SCREEN_SHARE / width)
        .min(screen_h * SCREEN_SHARE / height)
        .min(1.0)
        .max((360.0 / width).max(220.0 / height));
    ((width * factor).round(), (height * factor).round())
}

/// Window size for a video of `video` pixels scaled by `scale` (with
/// `f64::INFINITY` filling the screen).
fn fit_video_size(
    video: (i64, i64),
    scale: f64,
    initial: bool,
    screen: Option<(f64, f64)>,
) -> Option<(f64, f64)> {
    const MIN_W: f64 = 360.0;
    const MIN_H: f64 = 220.0;
    const FALLBACK_MAX: f64 = 16384.0;

    let (w, h) = video;
    if w <= 0 || h <= 0 || scale.is_nan() || scale <= 0.0 {
        return None;
    }
    let (w, h) = (w as f64, h as f64);
    let screen =
        screen.filter(|(sw, sh)| sw.is_finite() && sh.is_finite() && *sw > 0.0 && *sh > 0.0);
    let (mut width, mut height, max_w, max_h) = if let Some((screen_w, screen_h)) = screen {
        // Leave room for panels; an initial fit uses at most 85% of the
        // screen, an explicit "fit to screen" all of it.
        let limit = if initial { SCREEN_SHARE } else { 1.0 };
        let cap_w = screen_w * limit;
        let cap_h = screen_h * limit;
        let max_factor = (cap_w / w).min(cap_h / h);
        let factor = scale.min(max_factor);
        (w * factor, h * factor, cap_w.max(MIN_W), cap_h.max(MIN_H))
    } else if scale.is_infinite() {
        return None;
    } else {
        let width = w * scale;
        let height = h * scale;
        if !width.is_finite() || !height.is_finite() {
            return None;
        }
        (width, height, FALLBACK_MAX, FALLBACK_MAX)
    };
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return None;
    }
    if width < MIN_W || height < MIN_H {
        let factor = (MIN_W / width).max(MIN_H / height);
        width *= factor;
        height *= factor;
    }
    Some((width.clamp(MIN_W, max_w), height.clamp(MIN_H, max_h)))
}

/// Picture-in-picture window size for a video of `video` pixels.
fn pip_size(video: (i64, i64), screen: Option<(f64, f64)>) -> (f32, f32) {
    const PIP_WIDTH: f64 = 400.0;
    const MIN_H: f64 = 220.0;
    const DEFAULT_MAX_H: f64 = 720.0;

    let (w, h) = if video.0 > 0 && video.1 > 0 {
        (video.0 as f64, video.1 as f64)
    } else {
        (16.0, 9.0)
    };
    let max_h = screen
        .filter(|(_, sh)| sh.is_finite() && *sh > 0.0)
        .map(|(_, sh)| (sh * SCREEN_SHARE).clamp(MIN_H, DEFAULT_MAX_H))
        .unwrap_or(DEFAULT_MAX_H);
    let height = (PIP_WIDTH * h / w).clamp(MIN_H, max_h);
    (PIP_WIDTH as f32, height as f32)
}

/// A rectangle on the desktop, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

/// Where a window `before` a resize to `size` goes, should the new size run
/// it past the bottom or right edge of its `screen`: moved up and left, or
/// None where it stays. Those edges keep a margin of half the room
/// SCREEN_SHARE leaves, for a taskbar or dock: a window fitted to
/// SCREEN_SHARE of the screen fits between the margins. Only the new size
/// moves a window, so one that ended within the margin before, which the
/// user put flush with an edge or above a taskbar, or past the edge, ends
/// no further out than it did. A window too big for the screen keeps its
/// top-left corner, and with it the title bar, on screen, as does one that
/// was off the top or left.
fn on_screen(before: Rect, size: (u32, u32), screen: Rect) -> Option<(i32, i32)> {
    let along = |place: i32, old: u32, length: u32, start: i32, room: u32| {
        let margin = (room as f64 * (1.0 - SCREEN_SHARE) / 2.0).round() as i64;
        let end = (start as i64 + room as i64 - margin).max(place as i64 + old as i64);
        let place = (place as i64).min(end - length as i64);
        place.max(start as i64) as i32
    };
    let x = along(before.x, before.width, size.0, screen.x, screen.width);
    let y = along(before.y, before.height, size.1, screen.y, screen.height);
    ((x, y) != (before.x, before.y)).then_some((x, y))
}

/// Music mode's cover, where mpv draws in it, in physical pixels; None for
/// the whole window. At least a pixel, so that video keeps playing while
/// the cover is hidden.
fn video_area(window: &PlayerWindow) -> Option<(u32, u32)> {
    if !window.get_music_mode() {
        return None;
    }
    let scale = window.window().scale_factor();
    let pixels = |length: f32| (length * scale).round().max(1.0) as u32;
    Some((
        pixels(window.get_video_width()),
        pixels(window.get_video_height()),
    ))
}

/// A video paused this close to its end has reached it.
const SECTION_END_MARGIN: f64 = 0.25;

/// Whether what plays has ended, mpv keeping its last frame. Seeking past the
/// end doesn't always say so: mpv can go back a step for a frame to show and
/// only pause there. A live stream is always that close to its end, so pausing
/// one is only pausing.
fn video_over(state: &PlaybackState, changed: &HashSet<Prop>, live: bool) -> bool {
    let ended = changed.contains(&Prop::EofReached) && state.eof;
    let stuck = (changed.contains(&Prop::Pause) || changed.contains(&Prop::TimePos))
        && !live
        && state.paused
        && state.duration > 0.0
        && state.position >= state.duration - SECTION_END_MARGIN;
    ended || stuck
}

/// Entry ids in playlist order, which the selection is kept by.
fn playlist_order(state: &PlaybackState) -> Vec<i64> {
    state.playlist.iter().map(|entry| entry.id).collect()
}

/// The current playlist entry's path when it is a local file of the user's own
/// (not a URL and not named by a network playlist).
fn current_local_path(state: &PlaybackState) -> Option<String> {
    usize::try_from(state.playlist_pos)
        .ok()
        .and_then(|index| state.playlist.get(index))
        .filter(|entry| !entry.filename.is_empty() && entry.is_local())
        .map(|entry| entry.filename.clone())
}

/// Joins reopenable playlist entries for clipboard copy, skipping any entry
/// containing CR or LF so a single entry cannot smuggle extra lines into paste.
fn format_copied_playlist(paths: &[String]) -> String {
    paths
        .iter()
        .filter(|path| !path.contains(['\r', '\n']))
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n")
}

/// From the load hook, before mpv's yt-dlp hook: the yt-dlp format chosen
/// for the file from the quality menus, and where to start it when it is
/// reloading for one.
fn apply_quality(
    mpv: &Mpv,
    qualities: &HashMap<String, QualityChoice>,
    resume_at: Option<(String, f64)>,
) {
    let Ok(path) = mpv.get_property("path") else {
        return;
    };
    let Some(path) = path.as_str() else {
        return;
    };
    if let Some(format) = qualities
        .get(path)
        .and_then(|choice| choice.format.as_deref())
        && let Err(error) = mpv.set_property("file-local-options/ytdl-format", format)
    {
        log::warn!("{error}");
    }
    if let Some((resume_path, at)) = resume_at
        && resume_path == path
        && at > 0.5
        && let Err(error) =
            mpv.set_property("file-local-options/start", format!("{at:.3}").as_str())
    {
        log::warn!("{error}");
    }
}

/// From the load hook, before mpv's yt-dlp hook, for a YouTube video: its
/// streams are fetched a part at a time (`playing::REQUEST_SIZE`), which the
/// yt-dlp hook keeps as it adds its own stream options. A part size in the
/// user's own stream options wins, where FFmpeg opens the streams: with
/// mpv 0.42's libcurl the hook's part size counts.
fn stream_in_parts(mpv: &Mpv) {
    let mut options = playback::key_values(mpv, "file-local-options/stream-lavf-o");
    if options.iter().any(|(name, _)| name == "request_size") {
        return;
    }
    options.push(("request_size".into(), playing::REQUEST_SIZE.into()));
    let options = crate::mpv::Value::Map(options);
    if let Err(error) = mpv.set_property("file-local-options/stream-lavf-o", options) {
        log::warn!("{error}");
    }
}

/// What the load hook gives entries the YouTube section sent.
struct SectionLoad {
    /// None when the yt-dlp format preference takes the place of a quality.
    format: Option<String>,
    /// Secret, as it can hold a proxy's password.
    options: Secret,
    entries: HashMap<String, SectionEntry>,
}

struct SectionEntry {
    title: Option<String>,
    /// Where it was left, to pick up from.
    start: Option<f64>,
}

/// From the load hook, before mpv's yt-dlp hook: how an entry of the section's
/// opens. All of it lasts as long as the file. A choice from the quality menus
/// goes on top of this (`apply_quality`).
fn apply_section(mpv: &Mpv, path: &str, section: &SectionLoad) {
    let Some(entry) = section.entries.get(path) else {
        return;
    };
    let set = |name: &str, value: &str| {
        if let Err(error) = mpv.set_property(name, value) {
            log::warn!("{error}");
        }
    };
    // mpv's hook leaves a title it finds there, which then shows from the start
    // rather than an address until yt-dlp has answered.
    if let Some(title) = &entry.title {
        set("file-local-options/force-media-title", title);
    }
    if let Some(start) = entry.start {
        set("file-local-options/start", &format!("{start:.3}"));
    }
    // Nor does mpv write a watch-later file for it, as it would on a quit
    // or a replace (`save-position-on-quit`, which Resume Playback sets):
    // read before the load hook the next time it opens, it would win over
    // the section's own mark, or its starting the video over.
    set("file-local-options/save-position-on-quit", "no");
    if util::is_url(path) {
        if let Err(error) =
            mpv.set_property_secret("file-local-options/ytdl-raw-options", &section.options)
        {
            log::warn!("{error}");
            set("stream-open-filename", "null://");
            return;
        }
        if let Some(format) = &section.format {
            set("file-local-options/ytdl-format", format);
        }
    } else {
        // A downloaded video is one of the list, not the first of a folder.
        set("file-local-options/autocreate-playlist", "no");
    }
}

/// One line about a subtitle found online: its language, year, frame rate,
/// downloads and date, and whether it is for the hard of hearing or
/// machine-translated.
fn describe_online(found: &opensubtitles::Found) -> String {
    let mut parts = vec![
        crate::player::state::language_name(&found.language)
            .map(str::to_owned)
            .unwrap_or_else(|| found.language.clone()),
    ];
    if let Some(year) = found.year {
        parts.push(year.to_string());
    }
    if let Some(fps) = found.fps {
        parts.push(format!("{} fps", (fps * 1000.0).round() / 1000.0));
    }
    parts.push(match found.downloads {
        1 => "1 download".to_owned(),
        count => format!("{count} downloads"),
    });
    if !found.uploaded.is_empty() {
        parts.push(found.uploaded.clone());
    }
    if found.hearing_impaired {
        parts.push("hearing impaired".to_owned());
    }
    if found.machine_translated {
        parts.push("machine translated".to_owned());
    }
    parts.join(" · ")
}

/// A file name from elsewhere made safe to save: no folders, nothing the
/// file systems refuse.
fn safe_file_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = name.trim().trim_start_matches('.').to_owned();
    if name.is_empty() {
        "subtitle.srt".to_owned()
    } else {
        name
    }
}

/// The preferred subtitle languages, most preferred first.
fn sub_languages(prefs: &crate::settings::Preferences) -> Vec<String> {
    prefs
        .sub_language
        .split(',')
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Where `PlayerController::open_at` puts sources in mpv's playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    /// In place of the playlist, from the first.
    Replace,
    /// In place of the playlist, from the one at this index, with Shuffle
    /// off.
    InOrder(usize),
    /// The same for what the YouTube section sends, which it comes back to.
    Section(usize),
    /// In place of the playlist, shuffled, with Shuffle on.
    Shuffled,
    /// At the end, playing if nothing does.
    Append,
}

/// How `count` sources go into mpv's playlist, as (source, `loadfile`
/// mode, index). Appended, at the end, playing if nothing does. In place of
/// the playlist, from the one at `start`: it replaces the playlist, and
/// those before it go in ahead of it, so that mpv, which takes them all
/// before it opens anything, starts loading no other. To be shuffled: at
/// the end of a playlist cleared before, in their order, none playing.
fn load_steps(count: usize, placement: Placement) -> Vec<(usize, &'static str, Option<usize>)> {
    let start = match placement {
        Placement::Append => {
            return (0..count)
                .map(|index| (index, "append-play", None))
                .collect();
        }
        Placement::Shuffled => return (0..count).map(|index| (index, "append", None)).collect(),
        Placement::Replace => 0,
        Placement::InOrder(start) | Placement::Section(start) => start,
    };
    let Some(last) = count.checked_sub(1) else {
        return Vec::new();
    };
    let start = start.min(last);
    let mut steps = vec![(start, "replace", None)];
    steps.extend((0..start).map(|index| (index, "insert-at", Some(index))));
    steps.extend((start + 1..count).map(|index| (index, "append", None)));
    steps
}

/// How Play Next (`next`) and Add to Queue add to a window's playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Queueing {
    /// As a new playlist, as if played.
    Open,
    /// Right after the entry at this index.
    After(usize),
    /// At the end.
    End,
}

/// How what is queued goes into a window's playlist, whose entry playing is
/// at `playing`. A window with nothing to play (`idle`) opens it as a new
/// playlist, as Play would: added to the end of what ended, it would start
/// paused when that was stopped paused, and the library would come back at
/// the size the window was fitted to for it rather than its own.
fn queueing(idle: bool, next: bool, playing: Option<usize>) -> Queueing {
    match playing {
        _ if idle => Queueing::Open,
        Some(at) if next => Queueing::After(at),
        _ => Queueing::End,
    }
}

/// How `count` sources go in after the entry playing, at `at`, in their
/// order: Play Next.
fn queue_steps(count: usize, at: usize) -> Vec<(usize, &'static str, Option<usize>)> {
    (0..count)
        .map(|index| (index, "insert-at", Some(at + 1 + index)))
        .collect()
}

/// Queues `loadfile` for one source, at `index` for the modes that take
/// one. Folders are read recursively, every media file inside, as IINA
/// opens them.
fn loadfile(player: &Player, source: &str, mode: &str, index: Option<usize>) {
    let index = index.map_or_else(|| "-1".to_owned(), |index| index.to_string());
    if !util::is_url(source) && std::path::Path::new(source).is_dir() {
        player.command(&["loadfile", source, mode, &index, "directory-mode=recursive"]);
    } else {
        player.command(&["loadfile", source, mode, &index]);
    }
}

fn is_command_prefix(arg: &str) -> bool {
    matches!(
        arg,
        "no-osd"
            | "osd-bar"
            | "osd-msg"
            | "osd-msg-bar"
            | "osd-auto"
            | "raw"
            | "expand-properties"
            | "repeatable"
            | "nonrepeatable"
            | "async"
            | "sync"
    )
}

fn track_osd(kind: &str, track: Option<&Track>) -> (String, String, Option<f64>) {
    match track {
        Some(track) => (format!("{kind}: {}", track.label()), track.detail(), None),
        None => (format!("{kind}: None"), String::new(), None),
    }
}

/// Escape as bound by default, which only leaves full screen.
fn leaves_full_screen(combo: &KeyCombo, binding: &Binding) -> bool {
    combo.mods == 0
        && combo.key == "ESC"
        && matches!(binding, Binding::Mpv(commands)
            if commands == &[vec!["set".to_owned(), "fullscreen".to_owned(), "no".to_owned()]])
}

/// Encodes a non-negative Jellyfin stream index as a negative TrackItem id
/// (`0 -> -1`, `1 -> -2`, ...), rejecting negative indices and `i32::MAX`.
fn encode_jellyfin_stream_id(index: i32) -> Option<i32> {
    (index >= 0)
        .then(|| index.checked_add(1).and_then(i32::checked_neg))
        .flatten()
}

/// Decodes a negative TrackItem id back to a Jellyfin stream index,
/// rejecting non-negative ids and `i32::MIN`.
fn decode_jellyfin_stream_id(id: i32) -> Option<i32> {
    (id < 0)
        .then(|| id.checked_neg().and_then(|value| value.checked_sub(1)))
        .flatten()
}

/// mpv's tracks, as a Jellyfin playback maps them to the server's streams.
fn mpv_tracks(state: &PlaybackState) -> Vec<playback::MpvTrack> {
    state
        .tracks
        .iter()
        .map(|track| playback::MpvTrack {
            kind: match track.kind {
                TrackKind::Video => StreamKind::Video,
                TrackKind::Audio => StreamKind::Audio,
                TrackKind::Sub => StreamKind::Subtitle,
            },
            id: track.id,
            external: track.external,
            filename: track
                .external
                .then(|| track.external_filename.clone())
                .filter(|name| !name.is_empty()),
        })
        .collect()
}

fn track_model(
    state: &PlaybackState,
    kind: TrackKind,
    with_none: bool,
    secondary: bool,
) -> ModelRc<TrackItem> {
    let selected = if secondary {
        state.secondary_sid
    } else {
        match kind {
            TrackKind::Video => state.vid,
            TrackKind::Audio => state.aid,
            TrackKind::Sub => state.sid,
        }
    };
    let mut items = Vec::new();
    if with_none {
        items.push(TrackItem {
            id: 0,
            title: "None".into(),
            detail: SharedString::new(),
            selected: selected.is_none(),
        });
    }
    items.extend(state.tracks(kind).map(|track| TrackItem {
        id: track.id as i32,
        title: track.label().into(),
        detail: track.detail().into(),
        selected: selected == Some(track.id),
    }));
    ModelRc::new(VecModel::from(items))
}

/// The aspect menu entry for a ratio: 0 for none, -1 for a custom ratio.
fn aspect_index(ratio: f64) -> i32 {
    if ratio <= 0.0 {
        return 0;
    }
    CROPS
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, (w, h))| (w / h - ratio).abs() < 0.01)
        .map_or(-1, |(index, _)| index as i32)
}

/// The labelled audio filter for the 10-band equalizer, or None when flat.
fn eq_filter(gains: &[f32; 10]) -> Option<String> {
    let bands: Vec<String> = EQ_BANDS
        .iter()
        .zip(gains)
        .filter(|(_, gain)| **gain != 0.0)
        .map(|(frequency, gain)| format!("equalizer=f={frequency}:t=o:w=1:g={gain}"))
        .collect();
    (!bands.is_empty()).then(|| format!("@patina-eq:lavfi=[{}]", bands.join(",")))
}

fn video_info(state: &PlaybackState) -> String {
    let Some(video) = &state.video else {
        return String::new();
    };
    let mut parts = vec![format!("{}×{}", video.width, video.height)];
    if !state.video_codec.is_empty() {
        parts.push(
            state
                .video_codec
                .split(' ')
                .next()
                .unwrap_or_default()
                .to_uppercase(),
        );
    }
    let fps = if state.estimated_fps > 0.0 {
        state.estimated_fps
    } else {
        state.container_fps
    };
    if fps > 0.0 {
        parts.push(format!("{fps:.3} fps").replace(".000", ""));
    }
    if !video.pixel_format.is_empty() {
        parts.push(video.pixel_format.clone());
    }
    if video.is_hdr() {
        parts.push(format!("HDR ({})", video.gamma.to_uppercase()));
    }
    parts.join(" · ")
}

fn audio_info(state: &PlaybackState) -> String {
    let mut parts = Vec::new();
    if !state.audio_codec.is_empty() {
        parts.push(state.audio_codec.to_uppercase());
    }
    if state.audio_samplerate > 0 {
        parts.push(format!("{} kHz", state.audio_samplerate as f64 / 1000.0));
    }
    if !state.audio_channels.is_empty() {
        parts.push(state.audio_channels.clone());
    }
    parts.join(" · ")
}

fn string_model(values: &[String]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        values.iter().map(SharedString::from).collect::<Vec<_>>(),
    ))
}

pub fn is_subtitle(path: &str) -> bool {
    const EXTENSIONS: [&str; 11] = [
        "ass", "ssa", "srt", "sub", "idx", "vtt", "sup", "smi", "lrc", "mks", "pgs",
    ];
    std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// Compares strings with runs of digits ordered numerically ("2" < "10").
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |chars: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut digits = String::new();
                    while let Some(c) = chars.peek().copied().filter(char::is_ascii_digit) {
                        digits.push(c);
                        chars.next();
                    }
                    digits
                };
                let (da, db) = (take(&mut a), take(&mut b));
                let (ta, tb) = (da.trim_start_matches('0'), db.trim_start_matches('0'));
                let ordering = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
            }
            (Some(x), Some(y)) => {
                let ordering = x.to_lowercase().cmp(y.to_lowercase());
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
                a.next();
                b.next();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpv::Node;
    use crate::{Library, YouTube};

    #[test]
    fn a_video_is_over_at_its_end_however_it_got_there() {
        let changed = |props: &[Prop]| props.iter().copied().collect::<HashSet<Prop>>();
        let mut state = PlaybackState {
            duration: 20.0,
            position: 10.0,
            ..Default::default()
        };
        assert!(!video_over(&state, &changed(&[Prop::TimePos]), false));
        // Paused anywhere else is only paused.
        state.paused = true;
        assert!(!video_over(&state, &changed(&[Prop::Pause]), false));
        // Sought past the end, when mpv pauses there without saying it ended.
        state.position = 20.0;
        assert!(video_over(&state, &changed(&[Prop::Pause]), false));
        assert!(video_over(&state, &changed(&[Prop::TimePos]), false));
        assert!(!video_over(&state, &changed(&[Prop::Volume]), false));
        // A live stream is always at its end.
        assert!(!video_over(&state, &changed(&[Prop::Pause]), true));
        // Played to the end.
        state.eof = true;
        assert!(video_over(&state, &changed(&[Prop::EofReached]), true));
        // Nothing is known of how long it is.
        let unknown = PlaybackState {
            paused: true,
            ..Default::default()
        };
        assert!(!video_over(&unknown, &changed(&[Prop::Pause]), false));
    }

    /// A list from the YouTube section goes in as one from the library does.
    #[test]
    fn a_list_from_the_section_keeps_its_order() {
        assert_eq!(
            load_steps(5, Placement::Section(2)),
            load_steps(5, Placement::InOrder(2))
        );
    }

    #[test]
    fn a_new_window_fits_a_small_screen_in_its_shape() {
        assert_eq!(fit_default(None), (1280.0, 720.0));
        assert_eq!(fit_default(Some((1920.0, 1080.0))), (1280.0, 720.0));
        // 85% of 1366 by 768 is 653 tall, which sets the width.
        assert_eq!(fit_default(Some((1366.0, 768.0))), (1161.0, 653.0));
        assert_eq!(fit_default(Some((1024.0, 1280.0))), (870.0, 490.0));
        // Never below the window's least size.
        assert_eq!(fit_default(Some((320.0, 240.0))), (391.0, 220.0));
        assert_eq!(fit_default(Some((0.0, 0.0))), (1280.0, 720.0));
    }

    #[test]
    fn fit_video_and_pip_sizes_are_finite_and_bounded() {
        let screen = Some((1920.0, 1080.0));
        let (w, h) = fit_video_size((1920, 1080), f64::INFINITY, false, screen)
            .expect("fit-to-screen should produce a size");
        assert!(w.is_finite() && h.is_finite(), "got ({w}, {h})");
        assert!((w - 1920.0).abs() < 1e-6 && (h - 1080.0).abs() < 1e-6);

        let (w, h) = fit_video_size((1920, 1080), f64::INFINITY, true, screen)
            .expect("initial fit should produce a size");
        assert!((w - 1632.0).abs() < 1e-6 && (h - 918.0).abs() < 1e-6);

        assert_eq!(fit_video_size((1920, 1080), 0.0, false, screen), None);
        assert_eq!(fit_video_size((1920, 1080), -1.0, false, screen), None);
        assert_eq!(fit_video_size((1920, 1080), f64::NAN, false, screen), None);

        let (w, h) = fit_video_size((1, 16384), 1.0, false, screen).unwrap();
        assert!(w.is_finite() && h.is_finite());
        assert!((360.0..=1920.0).contains(&w), "width out of bounds: {w}");
        assert!((220.0..=1080.0).contains(&h), "height out of bounds: {h}");

        let (w, h) = fit_video_size((16384, 1), 1.0, false, screen).unwrap();
        assert!(w.is_finite() && h.is_finite());
        assert!((360.0..=1920.0).contains(&w), "width out of bounds: {w}");
        assert!((220.0..=1080.0).contains(&h), "height out of bounds: {h}");

        let (pw, ph) = pip_size((1, 16384), screen);
        assert!(pw.is_finite() && ph.is_finite());
        assert!(
            (220.0..=720.0).contains(&ph),
            "pip height out of bounds: {ph}"
        );

        let (pw, ph) = pip_size((16384, 1), screen);
        assert!(pw.is_finite() && ph.is_finite());
        assert!(
            (220.0..=720.0).contains(&ph),
            "pip height out of bounds: {ph}"
        );

        let (pw, ph) = pip_size((1920, 1080), screen);
        assert_eq!((pw, ph), (400.0, 225.0));
    }

    fn controller_for_test(
        tag: &str,
    ) -> Option<(Rc<App>, Rc<PlayerController>, std::path::PathBuf)> {
        i_slint_backend_testing::init_no_event_loop();
        let root = std::env::temp_dir().join(format!(
            "patina-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let paths = crate::settings::Paths {
            config: root.join("config"),
            data: root.join("data"),
        };
        let app = App::new(paths.clone(), false, Vec::new());
        let options = crate::player::CoreOptions {
            watch_later_dir: paths.watch_later_dir(),
            options: vec![("ao".to_owned(), "null".to_owned())],
            ..Default::default()
        };
        let (player, _events) = match Player::start(&options) {
            Ok(started) => started,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&root);
                crate::mpv::testing::skip("PATINA_TEST_REQUIRE_MPV", &error);
                return None;
            }
        };
        let window = PlayerWindow::new().unwrap();
        let mpv = player.mpv().clone();
        let controller = Rc::new_cyclic(|this| PlayerController {
            this: this.clone(),
            osd_fallback: Cell::new(None),
            osd_fallback_timer: Timer::default(),
            wanted_size: Cell::new(None),
            resizes: Cell::new(0),
            screen_fit_tries: Cell::new(SCREEN_FIT_TRIES),
            thumbnails: RefCell::new(Vec::new()),
            thumbnail_job: RefCell::new(None),
            thumbnail_path: RefCell::new(String::new()),
            playlist_model: Rc::new(VecModel::default()),
            playlist_snapshot: RefCell::new(Vec::new()),
            playlist_by_path: RefCell::new(HashMap::new()),
            playlist_durations: RefCell::new(PlaylistDurationSummary::default()),
            ytdl_request: RefCell::new(None),
            software_video: RefCell::new(None),
            online: RefCell::new(None),
            qualities: RefCell::new(HashMap::new()),
            resume_at: RefCell::new(None),
            quality_message: RefCell::new(None),
            online_found: RefCell::new(Vec::new()),
            online_request: Cell::new(0),
            #[cfg(target_os = "macos")]
            titlebar_styled: Cell::new(false),
            #[cfg(all(unix, not(target_os = "macos")))]
            window_system_known: Cell::new(false),
            playlist_selection: RefCell::new(Default::default()),
            series_prefixes: RefCell::new(Vec::new()),
            library: RefCell::new(None),
            from_section: Cell::new(false),
            section_list: RefCell::new(Vec::new()),
            sitting: RefCell::new(None),
            hook_failure: RefCell::new(None),
            youtube: RefCell::new(None),
            opens: Cell::new(0),
            jellyfin: RefCell::new(None),
            jellyfin_resolved: playback::Resolved::default(),
            jellyfin_versions: RefCell::new(HashMap::new()),
            jellyfin_quality: Cell::new(None),
            jellyfin_reload: RefCell::new(None),
            jellyfin_kept_segments: RefCell::new(None),
            jellyfin_pacer: RefCell::new(playback::Pacer::default()),
            jellyfin_timer: Timer::default(),
            jellyfin_position: Cell::new(0.0),
            jellyfin_tracks: Cell::new(false),
            jellyfin_seeked: Cell::new(false),
            jellyfin_start_pending: Cell::new(false),
            position_known: Cell::new(false),
            last_position: Cell::new(LastPosition::default()),
            jellyfin_at_end: Cell::new(false),
            jellyfin_stopping: Cell::new(false),
            jellyfin_segments: RefCell::new(Segments::default()),
            jellyfin_offer: Cell::new(None),
            jellyfin_tiles: RefCell::new(None),
            jellyfin_lyrics: RefCell::new(None),
            lyric_line: Cell::new(None),
            preview_time: Cell::new(0.0),
            idle_size: Cell::new(IdleSize::Kept),
            maximizing: Cell::new(false),
            focus_serial: Cell::new(0),
            app: Rc::downgrade(&app),
            window,
            player: RefCell::new(Some(player)),
            mpv,
            state: RefCell::new(PlaybackState::default()),
            ready: Cell::new(false),
            pending_open: RefCell::new(Vec::new()),
            pending_raise: RefCell::new(None),
            pip_pending: Cell::new(PipPending::No),
            load_asked: Cell::new(false),
            own_options: Cell::new(false),
            lists_audio_devices: false,
            closed: Cell::new(false),
            osd_timer: Timer::default(),
            error_timer: Timer::default(),
            last_user_action: Cell::new(None),
            loading: Cell::new(false),
            fit_pending: Cell::new(false),
            has_fitted: Cell::new(false),
            crop_index: Cell::new(0),
            track: Cell::new(0),
            eq_gains: RefCell::new([0.0; 10]),
            eq_timer: Timer::default(),
            drops: RefCell::new(Vec::new()),
            drop_timer: Timer::default(),
            wheel: Cell::new((0.0, 0.0)),
            pip_restore: Cell::new(None),
            music_restore: RefCell::new(None),
            music_override: Cell::new(false),
            music_drawer: Cell::new(MUSIC_DRAWER),
            music_snap_timer: Timer::default(),
        });
        Some((app, controller, root))
    }

    #[test]
    fn post_close_commands_and_timers_do_not_panic() {
        let Some((_app, controller, root)) = controller_for_test("post-close-test") else {
            return;
        };

        controller
            .eq_timer
            .start(TimerMode::SingleShot, Duration::from_secs(10), || {});
        controller
            .osd_timer
            .start(TimerMode::SingleShot, Duration::from_secs(10), || {});

        // Chained binding like `quit; cycle pause`: quit closes the player,
        // and the trailing command must not panic on `self.player()`.
        controller.run_mpv(&["quit".to_owned()]);
        controller.run_mpv(&["cycle".to_owned(), "pause".to_owned()]);
        controller.reapply_audio_filters();
        controller.open_dropped(vec!["sub.srt".to_owned()]);
        assert!(!controller.eq_timer.running());
        assert!(!controller.drop_timer.running());
        assert!(!controller.osd_timer.running());
        assert!(!controller.jellyfin_timer.running());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn jellyfin_ended_and_sign_out_release_trickplay_tiles() {
        let Some((_app, controller, root)) = controller_for_test("jellyfin-tiles-test") else {
            return;
        };
        let make_tiles = || {
            let client = crate::jellyfin::api::Client::new(
                url::Url::parse("https://jellyfin.example").unwrap(),
                crate::jellyfin::auth::Identity::new("Patina", "dev-1"),
                None,
            )
            .unwrap()
            .with_session("secret-token", "user-1");
            let playing = playback::Playing {
                entry: session::entry_url("srv1", "item1").unwrap(),
                server_id: "srv1".into(),
                user_id: "user1".into(),
                item_id: "item1".into(),
                title: "Movie".into(),
                audio_only: false,
                has_lyrics: false,
                play_session_id: None,
                media_source_id: "src-1".into(),
                live_stream_id: None,
                method: crate::jellyfin::models::PlayMethod::DirectPlay,
                streams: Vec::new(),
                external: Vec::new(),
                audio: None,
                subtitle: None,
                start: 0.0,
                shown: playback::Shown::default(),
                versions: Vec::new(),
                trickplay: vec![crate::jellyfin::models::TrickplayInfo {
                    width: 320,
                    height: 180,
                    tile_width: 10,
                    tile_height: 10,
                    thumbnail_count: 10,
                    interval: 10_000,
                    bandwidth: 1000,
                }],
                duration: Some(100.0),
                bitrate: None,
            };
            let tiles = trickplay::Tiles::new(client, &playing, 320).unwrap();
            (playing, tiles)
        };

        let (playing, tiles) = make_tiles();
        let weak_tiles = Rc::downgrade(&tiles);
        *controller.jellyfin.borrow_mut() = Some(playing);
        *controller.jellyfin_tiles.borrow_mut() = Some(tiles);
        controller.jellyfin_ended();
        assert!(
            controller.jellyfin_tiles.borrow().is_none(),
            "jellyfin_ended must clear trickplay tiles"
        );
        assert!(
            weak_tiles.upgrade().is_none(),
            "trickplay tiles and client token must be dropped on jellyfin_ended"
        );

        let (_playing, tiles) = make_tiles();
        let weak_tiles = Rc::downgrade(&tiles);
        controller.loading.set(true);
        controller.state.borrow_mut().path = session::entry_url("srv1", "item1").unwrap();
        *controller.jellyfin_tiles.borrow_mut() = Some(tiles);
        controller.jellyfin_signing_out("srv1");
        assert!(
            controller.jellyfin_tiles.borrow().is_none(),
            "jellyfin_signing_out must clear trickplay tiles while loading"
        );
        assert!(
            weak_tiles.upgrade().is_none(),
            "trickplay tiles and client token must be dropped on sign-out"
        );

        controller.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn osd_timeout_and_jellyfin_stream_ids_handle_extreme_values() {
        let Some((_app, controller, root)) = controller_for_test("rv019-test") else {
            return;
        };

        // Non-finite or huge OSD timeouts must not panic Duration::from_secs_f32.
        controller.show_osd_for("Test", "", None, f32::INFINITY);
        controller.show_osd_for("Test", "", None, f32::NAN);
        controller.show_osd_for("Test", "", None, 1e30);

        // Extreme or negative Jellyfin stream indices must not overflow or collide
        // with positive mpv track ids.
        let playing = playback::Playing {
            entry: session::entry_url("srv1", "item1").unwrap(),
            server_id: "srv1".into(),
            user_id: "user1".into(),
            item_id: "item1".into(),
            title: "Movie".into(),
            audio_only: false,
            has_lyrics: false,
            play_session_id: None,
            media_source_id: "src-1".into(),
            live_stream_id: None,
            method: crate::jellyfin::models::PlayMethod::Transcode,
            streams: vec![
                crate::jellyfin::models::MediaStream {
                    kind: StreamKind::Audio,
                    index: i32::MAX,
                    ..Default::default()
                },
                crate::jellyfin::models::MediaStream {
                    kind: StreamKind::Audio,
                    index: -5,
                    ..Default::default()
                },
                crate::jellyfin::models::MediaStream {
                    kind: StreamKind::Subtitle,
                    index: i32::MAX,
                    delivery_method: Some(crate::jellyfin::models::DeliveryMethod::Encode),
                    ..Default::default()
                },
            ],
            external: Vec::new(),
            audio: Some(1),
            subtitle: None,
            start: 0.0,
            shown: playback::Shown::default(),
            versions: Vec::new(),
            trickplay: Vec::new(),
            duration: Some(100.0),
            bitrate: None,
        };
        *controller.jellyfin.borrow_mut() = Some(playing);
        let state = controller.state.borrow();
        let audio = controller.audio_track_model(&state);
        assert!(audio.iter().all(|item| item.id <= 0));
        let subs = controller.sub_track_model(&state);
        assert!(subs.iter().all(|item| item.id <= 0));
        drop(state);

        assert!(!controller.choose_jellyfin_subtitle(i32::MIN));

        controller.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// A portrait video fitted on a 1280 by 800 screen with a 48 pixel
    /// taskbar: 680 tall, and 39 more for the title bar and border, the
    /// window's bottom went past the taskbar's top at 752.
    #[test]
    fn a_window_fitted_past_the_bottom_of_the_screen_moves_up_onto_it() {
        let screen = rect(0, 0, 1280, 800);
        // The bottom keeps 60 pixels, half of what 85% leaves.
        assert_eq!(
            on_screen(rect(78, 78, 1088, 651), (399, 719), screen),
            Some((78, 21))
        );
        assert_eq!(
            on_screen(rect(78, 300, 640, 399), (399, 719), screen),
            Some((78, 21))
        );
        // Right, the same, by 96 of 1280.
        assert_eq!(
            on_screen(rect(800, 100, 360, 259), (600, 400), screen),
            Some((584, 100))
        );
    }

    #[test]
    fn a_window_on_the_screen_stays_where_it_is() {
        let screen = rect(0, 0, 1280, 800);
        assert_eq!(on_screen(rect(78, 78, 640, 399), (399, 600), screen), None);
        // Close to the top and left edges is on screen too.
        assert_eq!(on_screen(rect(0, 0, 640, 399), (1088, 612), screen), None);
        assert_eq!(on_screen(rect(5, 10, 640, 399), (1088, 700), screen), None);
    }

    /// The margin is for a window the new size would take past an edge: one
    /// the user put flush with the screen's corner, or above a taskbar, or
    /// partly off the bottom, and that keeps its size, stays where it is.
    /// One that grows moves no further than to where it ended before.
    #[test]
    fn a_window_within_the_margin_moves_only_as_far_as_it_grows() {
        let screen = rect(0, 0, 1280, 800);
        assert_eq!(
            on_screen(rect(640, 440, 640, 360), (640, 360), screen),
            None
        );
        assert_eq!(
            on_screen(rect(600, 353, 640, 399), (640, 399), screen),
            None
        );
        assert_eq!(
            on_screen(rect(100, 600, 640, 399), (640, 399), screen),
            None
        );
        assert_eq!(
            on_screen(rect(600, 353, 640, 399), (640, 500), screen),
            Some((600, 252))
        );
    }

    /// A window too big for the room between the margins, as one fitted to
    /// the whole screen is, keeps its title bar on screen.
    #[test]
    fn a_window_bigger_than_the_screen_keeps_its_top_left_on_it() {
        let screen = rect(0, 0, 1280, 800);
        assert_eq!(
            on_screen(rect(40, 40, 1088, 651), (1296, 839), screen),
            Some((0, 0))
        );
        assert_eq!(
            on_screen(rect(-30, -20, 400, 300), (400, 300), screen),
            Some((0, 0))
        );
    }

    /// The screen's place on the desktop counts: one to the right of
    /// another, or above it.
    #[test]
    fn a_window_stays_on_its_own_screen_of_several() {
        let right = rect(1920, 0, 1280, 800);
        assert_eq!(
            on_screen(rect(2000, 300, 640, 399), (399, 719), right),
            Some((2000, 21))
        );
        assert_eq!(on_screen(rect(2000, 50, 640, 399), (399, 600), right), None);
        let above = rect(0, -1080, 1920, 1080);
        assert_eq!(
            on_screen(rect(100, -500, 600, 300), (600, 800), above),
            Some((100, -881))
        );
    }

    const WELCOME: slint::LogicalSize = slint::LogicalSize::new(1000.0, 700.0);
    const SHORT: slint::LogicalSize = slint::LogicalSize::new(748.0, 1331.0);
    const OPENING: slint::LogicalSize = slint::LogicalSize::new(1161.0, 653.0);

    /// A file opened from the welcome screen fitted the window to a Short,
    /// and the welcome screen came back that tall when it ended.
    #[test]
    fn the_welcome_screen_takes_back_its_size_when_a_video_ends() {
        let left = IdleSize::Kept.left(Some(WELCOME));
        assert_eq!(left, IdleSize::Size(WELCOME));
        assert_eq!(left.back(false, OPENING), (Some(WELCOME), IdleSize::Kept));
        // Once only: the next load notes the welcome screen's size afresh.
        assert_eq!(IdleSize::Kept.back(false, OPENING), (None, IdleSize::Kept));
    }

    /// From the command line, a link or the system, the window never showed
    /// an idle screen of its own: idle, it has the size a window opens to.
    #[test]
    fn a_window_opened_straight_into_a_file_goes_back_to_its_opening_size() {
        assert_eq!(
            IdleSize::Opening.back(false, OPENING),
            (Some(OPENING), IdleSize::Kept)
        );
        // Another file replacing the first while it plays changes nothing.
        assert_eq!(IdleSize::Opening.left(Some(SHORT)), IdleSize::Opening);
    }

    /// Full screen, maximized or in picture-in-picture as it goes idle, the
    /// window stays so, and takes back the idle screen's size once it is in
    /// a window of its own again: Home leaves full screen as it stops.
    #[test]
    fn a_full_screen_or_maximized_window_is_not_resized_when_idle() {
        let left = IdleSize::Kept.left(Some(WELCOME));
        let (now, waiting) = left.back(true, OPENING);
        assert_eq!(now, None);
        assert_eq!(waiting, IdleSize::Size(WELCOME));
        assert_eq!(
            waiting.back(false, OPENING),
            (Some(WELCOME), IdleSize::Kept)
        );
        let (now, waiting) = IdleSize::Opening.back(true, OPENING);
        assert_eq!((now, waiting), (None, IdleSize::Opening));
        // Another file opened meanwhile keeps the size for its own end.
        assert_eq!(waiting.left(None), IdleSize::Opening);
        assert_eq!(left.left(Some(SHORT)), IdleSize::Size(WELCOME));
    }

    /// The welcome screen, not only the library or the YouTube section,
    /// notes its size as a load replaces it: a Short opened from it made it
    /// that tall once the Short ended.
    #[test]
    fn a_load_from_the_welcome_screen_notes_its_size() {
        assert_eq!(
            IdleSize::Kept.loaded(true, Some(WELCOME)),
            IdleSize::Size(WELCOME)
        );
    }

    /// Appended to the playlist of an idle window (`patina -e`, a link's
    /// enqueue, Add URL), a file starts playing from the idle screen as
    /// surely as one opened in its place, and the idle screen's size is
    /// noted the same. Loaded while something plays, appended or not, a
    /// file replaces no idle screen, and the size the window has then is
    /// the video's, not one to go back to.
    #[test]
    fn only_a_load_into_an_idle_window_notes_its_size() {
        let appended = IdleSize::Kept.loaded(true, Some(WELCOME));
        assert_eq!(
            appended.back(false, OPENING),
            (Some(WELCOME), IdleSize::Kept)
        );
        assert_eq!(IdleSize::Kept.loaded(false, Some(SHORT)), IdleSize::Kept);
        assert_eq!(
            IdleSize::Size(WELCOME).loaded(false, Some(SHORT)),
            IdleSize::Size(WELCOME)
        );
    }

    /// What a window opens with leaves it nothing idle to go back to but
    /// the size a window opens to; a window opened empty keeps what it has.
    #[test]
    fn a_window_that_opens_with_something_to_play_goes_back_to_its_opening_size() {
        assert_eq!(IdleSize::Kept.opened_with(true), IdleSize::Opening);
        assert_eq!(IdleSize::Kept.opened_with(false), IdleSize::Kept);
        // The load of what it opened with notes nothing over that.
        assert_eq!(
            IdleSize::Opening.loaded(true, Some(SHORT)),
            IdleSize::Opening
        );
    }

    /// Left full screen, maximized or in music mode, the idle screen had
    /// no size of its own to note, and each of those has its own way back.
    #[test]
    fn an_idle_screen_left_full_screen_or_maximized_keeps_its_size() {
        let left = IdleSize::Kept.left(None);
        assert_eq!(left, IdleSize::Framed);
        assert_eq!(left.back(false, OPENING), (None, IdleSize::Kept));
        assert_eq!(left.back(true, OPENING), (None, IdleSize::Kept));
        // Still full screen or maximized, a fit is skipped and notes nothing.
        assert_eq!(left.fitting(None), IdleSize::Framed);
    }

    /// A maximized welcome screen played a file, the window was taken out
    /// of maximized while it played and the next file fitted it to a
    /// Short: the welcome screen came back that tall.
    #[test]
    fn a_window_taken_out_of_maximized_while_playing_goes_back_to_its_size() {
        let left = IdleSize::Kept.left(None).fitting(Some(WELCOME));
        assert_eq!(left, IdleSize::Size(WELCOME));
        // Only the first fit notes a size: the next is the Short's.
        assert_eq!(left.fitting(Some(SHORT)), IdleSize::Size(WELCOME));
        assert_eq!(left.back(false, OPENING), (Some(WELCOME), IdleSize::Kept));
        // Nothing else notes a size at a fit.
        assert_eq!(IdleSize::Kept.fitting(Some(SHORT)), IdleSize::Kept);
        assert_eq!(IdleSize::Opening.fitting(Some(SHORT)), IdleSize::Opening);
    }

    #[test]
    fn aspect_ratios_map_to_menu_entries() {
        assert_eq!(aspect_index(0.0), 0);
        assert_eq!(aspect_index(16.0 / 9.0), 2);
        assert_eq!(aspect_index(1.777778), 2);
        assert_eq!(aspect_index(2.35), -1);
    }

    #[test]
    fn equalizer_filters_are_accepted_by_mpv() {
        let mut gains = [0.0; 10];
        assert_eq!(eq_filter(&gains), None);
        gains[0] = 3.0;
        gains[9] = -4.5;
        let filter = eq_filter(&gains).unwrap();
        assert_eq!(
            filter,
            "@patina-eq:lavfi=[equalizer=f=32:t=o:w=1:g=3,equalizer=f=16000:t=o:w=1:g=-4.5]"
        );

        // While audio plays, mpv builds the graph inside `af add` and fails
        // the command if lavfi rejects it; a bogus graph is the control.
        let Some(mpv) = crate::mpv::testing::headless() else {
            return;
        };
        mpv.command(&["loadfile", "av://lavfi:sine=frequency=440:duration=30"])
            .unwrap();
        crate::mpv::testing::wait_for(&mpv, |event| matches!(event, Event::PlaybackRestart));
        assert!(
            mpv.command(&["af", "add", "@patina-eq:lavfi=[equalizer=nonsense=1]"])
                .is_err()
        );
        mpv.command(&["af", "add", &filter]).unwrap();
        let chain = mpv.get_property("af").unwrap();
        let labels: Vec<_> = chain
            .as_array()
            .iter()
            .map(|f| f.str_or_default("label"))
            .collect();
        assert_eq!(labels, ["patina-eq"]);
    }

    /// A video the YouTube section sent has mpv write no watch-later file
    /// for it while it plays, Resume Playback on: on a replace or a quit mpv
    /// would, and read before the load hook it would win over the section's
    /// own mark or its starting the video over. Anything else keeps it.
    #[test]
    fn a_section_video_leaves_no_watch_later_file() {
        let Some(mpv) = crate::mpv::testing::headless() else {
            return;
        };
        mpv.hook_add(1, "on_load", -50).unwrap();
        // As Resume Playback has it.
        mpv.set_property("save-position-on-quit", true).unwrap();
        const SECTION: &str = "av://lavfi:sine=frequency=440";
        let section = SectionLoad {
            format: None,
            options: Secret("".into()),
            entries: HashMap::from([(
                SECTION.to_owned(),
                SectionEntry {
                    title: None,
                    start: None,
                },
            )]),
        };
        for (path, saves) in [(SECTION, false), ("av://lavfi:sine=frequency=880", true)] {
            mpv.command(&["loadfile", path]).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let id = loop {
                assert!(Instant::now() < deadline, "{path}: no load hook");
                if let Some(Event::Hook { id, .. }) = mpv.wait_event(0.5) {
                    break id;
                }
            };
            apply_section(&mpv, path, &section);
            mpv.hook_continue(id).unwrap();
            crate::mpv::testing::wait_for(&mpv, |event| matches!(event, Event::PlaybackRestart));
            assert_eq!(
                mpv.get_property("save-position-on-quit").unwrap(),
                Node::Flag(saves),
                "{path}"
            );
            mpv.command(&["stop"]).unwrap();
            crate::mpv::testing::wait_for(&mpv, |event| matches!(event, Event::EndFile { .. }));
            // For that file only.
            assert_eq!(
                mpv.get_property("save-position-on-quit").unwrap(),
                Node::Flag(true),
                "{path}"
            );
        }
    }

    #[test]
    fn escape_bound_by_default_only_leaves_full_screen() {
        let bindings = crate::input::Bindings::parse(&crate::input::default_conf());
        let escape = KeyCombo::parse("ESC").unwrap();
        assert!(leaves_full_screen(&escape, bindings.get(&escape).unwrap()));
        // Bound otherwise, it keeps doing what the user asked.
        let quit = Binding::Mpv(vec![vec!["quit".to_owned()]]);
        assert!(!leaves_full_screen(&escape, &quit));
        let enter = KeyCombo::parse("ENTER").unwrap();
        assert!(!leaves_full_screen(&enter, bindings.get(&enter).unwrap()));
    }

    /// The library takes the keyboard's focus as it shows. Once it has gone,
    /// for the welcome screen or for a file, the window's shortcuts still
    /// reach the window: after signing out they reached nothing, Ctrl+Q
    /// included, until Tab gave the focus back.
    #[test]
    fn shortcuts_reach_the_window_after_the_library_goes() {
        use slint::platform::{Key, WindowEvent};
        i_slint_backend_testing::init_no_event_loop();
        let window = PlayerWindow::new().unwrap();
        let quits = Rc::new(Cell::new(0));
        let counted = quits.clone();
        window
            .global::<Actions>()
            .on_key(move |text, _, ctrl, _, _, _| {
                if text == "q" && ctrl {
                    counted.set(counted.get() + 1);
                }
                true
            });
        window.show().unwrap();
        let ctrl_q = || {
            let control = SharedString::from(Key::Control);
            let q = SharedString::from("q");
            for text in [&control, &q] {
                let text = text.clone();
                window
                    .window()
                    .dispatch_event(WindowEvent::KeyPressed { text });
            }
            for text in [q, control] {
                window
                    .window()
                    .dispatch_event(WindowEvent::KeyReleased { text });
            }
        };
        for how in ["signed out", "a file opened"] {
            window.global::<Playback>().set_has_media(false);
            window.global::<Library>().set_shown(true);
            let before = quits.get();
            ctrl_q();
            assert_eq!(quits.get(), before + 1, "in the library, before {how}");
            if how == "signed out" {
                window.global::<Library>().set_shown(false);
            } else {
                window.global::<Playback>().set_has_media(true);
            }
            ctrl_q();
            assert_eq!(quits.get(), before + 2, "after the library went: {how}");
        }
    }

    /// The YouTube section takes the keyboard as it shows, from the welcome
    /// screen or from the library. However it goes, and whatever comes in its
    /// place, the window's shortcuts still reach the window.
    #[test]
    fn shortcuts_reach_the_window_as_the_youtube_section_comes_and_goes() {
        use slint::platform::{Key, WindowEvent};
        i_slint_backend_testing::init_no_event_loop();
        let window = PlayerWindow::new().unwrap();
        let quits = Rc::new(Cell::new(0));
        let counted = quits.clone();
        window
            .global::<Actions>()
            .on_key(move |text, _, ctrl, _, _, _| {
                let quit = text == "q" && ctrl;
                if quit {
                    counted.set(counted.get() + 1);
                }
                quit
            });
        window.show().unwrap();
        let ctrl_q = || {
            let keys = [SharedString::from(Key::Control), SharedString::from("q")];
            for text in &keys {
                let text = text.clone();
                window
                    .window()
                    .dispatch_event(WindowEvent::KeyPressed { text });
            }
            for text in keys.iter().rev() {
                let text = text.clone();
                window
                    .window()
                    .dispatch_event(WindowEvent::KeyReleased { text });
            }
        };
        let works = |how: &str| {
            let before = quits.get();
            ctrl_q();
            assert_eq!(quits.get(), before + 1, "{how}");
        };
        let youtube = window.global::<YouTube>();
        let library = window.global::<Library>();
        youtube.set_page("feed".into());
        works("on the welcome screen");

        youtube.set_shown(true);
        works("in the section");
        youtube.set_shown(false);
        works("back on the welcome screen");

        youtube.set_shown(true);
        window.global::<Playback>().set_has_media(true);
        works("a video opened from the section");
        window.global::<Playback>().set_has_media(false);
        works("back in the section after the video");

        // Over the library, which comes back as it was.
        youtube.set_shown(false);
        library.set_page("home".into());
        library.set_shown(true);
        works("in the library");
        youtube.set_shown(true);
        works("in the section, over the library");
        for page in ["search", "saved", "channels", "feed", "channel"] {
            youtube.set_page(page.into());
            works(page);
        }
        youtube.set_page("feed".into());
        youtube.set_shown(false);
        works("back in the library");
        library.set_shown(false);
        works("on the welcome screen again");
    }

    /// A page of the section that loads again, or a list that loses lines as an
    /// update ends, makes its cards again. Slint would leave the keyboard's
    /// focus on a gone card, which keep_keyboard finds. A field being typed in
    /// keeps it through all that, and a dialog over the section keeps it too.
    #[test]
    fn shortcuts_reach_the_window_after_the_section_makes_its_cards_again() {
        use crate::{YouTubeCard, YouTubeLine};
        use slint::platform::Key;
        i_slint_backend_testing::init_no_event_loop();
        let window = PlayerWindow::new().unwrap();
        let resize = |width| {
            window
                .window()
                .set_size(slint::PhysicalSize::new(width, 720))
        };
        resize(1280);
        let press = |keys: &[SharedString]| press_keys(&window, keys);
        let ctrl_q = [SharedString::from(Key::Control), "q".into()];
        let quits = Rc::new(Cell::new(0));
        let counted = quits.clone();
        window
            .global::<Actions>()
            .on_key(move |text, _, ctrl, _, _, _| {
                let quit = text == "q" && ctrl;
                if quit {
                    counted.set(counted.get() + 1);
                }
                quit
            });
        let youtube = window.global::<YouTube>();
        let played = Rc::new(Cell::new(0));
        let counted = played.clone();
        youtube.on_play(move |_| counted.set(counted.get() + 1));
        let line = || {
            let card = YouTubeCard {
                id: "aaaaaaaaaaa".into(),
                title: "A Video".into(),
                progress: -1.0,
                ..Default::default()
            };
            YouTubeLine {
                id: "videos-0".into(),
                kind: "videos".into(),
                cards: ModelRc::new(VecModel::from(vec![card; 3])),
                ..Default::default()
            }
        };
        let lines = Rc::new(VecModel::from(vec![line()]));
        set_youtube_lines(&youtube, lines.clone().into());
        // As the controller does, the lines are made again for other columns.
        let remade = lines.clone();
        youtube.on_layout(move |_, _| remade.set_vec(vec![line()]));
        youtube.set_page("feed".into());
        youtube.set_shown(true);
        window.show().unwrap();

        for how in ["loaded again", "resized", "lost lines"] {
            resize(1280);
            // Tab until a card has the focus, which Enter on it shows.
            let before = played.get();
            for _ in 0..12 {
                press(&[Key::Tab.into()]);
                press(&[Key::Return.into()]);
                if played.get() > before {
                    break;
                }
            }
            assert_eq!(played.get(), before + 1, "no card took the focus: {how}");
            match how {
                "loaded again" => {
                    lines.set_vec(vec![line()]);
                    youtube.set_loads(youtube.get_loads() + 1);
                }
                "resized" => resize(700),
                _ => lines.set_vec(vec![line()]),
            }
            let before = quits.get();
            press(&ctrl_q);
            assert_eq!(quits.get(), before + 1, "once made again: {how}");
        }

        // Search has its field take the keyboard, which results don't move.
        youtube.set_page("search".into());
        press(&["x".into()]);
        assert_eq!(youtube.get_search_text(), "x", "the field has the focus");
        lines.set_vec(vec![line()]);
        youtube.set_loads(youtube.get_loads() + 1);
        press(&["y".into()]);
        assert_eq!(youtube.get_search_text(), "xy", "after the results");

        // A list changing behind the Channels page's field leaves it the keys.
        youtube.set_wants_field(true);
        youtube.set_page("channels".into());
        press(&["a".into()]);
        press(&["b".into()]);
        lines.set_vec(vec![line()]);
        press(&["c".into()]);
        assert_eq!(
            youtube.get_channel_text(),
            "abc",
            "the field kept the focus"
        );

        // A dialog over the section keeps the keyboard through a load.
        youtube.set_page("feed".into());
        window.set_dialog("open-url".into());
        window.set_dialog_text(SharedString::new());
        press(&["a".into()]);
        lines.set_vec(vec![line()]);
        youtube.set_loads(youtube.get_loads() + 1);
        press(&["b".into()]);
        assert_eq!(window.get_dialog_text(), "ab", "the dialog kept the focus");
    }

    /// The mouse's back button goes back in the section, and leaves the library
    /// under it as it was: a press that went back in the library, from its Home
    /// to the welcome screen, would go unseen. With the section gone it goes
    /// back in the library, and so do Backspace and the bar's Back, enabled on
    /// Home. The window's shortcuts work on once the library has gone.
    #[test]
    fn the_back_button_goes_back_in_what_shows() {
        use slint::platform::{PointerEventButton, WindowEvent};
        i_slint_backend_testing::init_no_event_loop();
        let window = PlayerWindow::new().unwrap();
        window
            .window()
            .set_size(slint::PhysicalSize::new(1280, 720));
        window.show().unwrap();
        let library = window.global::<Library>();
        let youtube = window.global::<YouTube>();
        let library_backs = Rc::new(Cell::new(0));
        let counted = library_backs.clone();
        library.on_back(move || counted.set(counted.get() + 1));
        let youtube_backs = Rc::new(Cell::new(0));
        let counted = youtube_backs.clone();
        youtube.on_back(move || counted.set(counted.get() + 1));
        let back = || {
            let position = slint::LogicalPosition::new(600.0, 500.0);
            let button = PointerEventButton::Back;
            window
                .window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            window
                .window()
                .dispatch_event(WindowEvent::PointerPressed { position, button });
            window
                .window()
                .dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        library.set_page("home".into());
        library.set_can_go_back(true);
        library.set_shown(true);
        youtube.set_page("feed".into());
        youtube.set_shown(true);
        back();
        assert_eq!((library_backs.get(), youtube_backs.get()), (0, 1));
        youtube.set_shown(false);
        back();
        assert_eq!((library_backs.get(), youtube_backs.get()), (1, 1));

        i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
        press_key(&window, slint::platform::Key::Backspace);
        assert_eq!(library_backs.get(), 2, "Backspace");
        // The bar's Back, first in the library's bar: under the title bar,
        // past the bar's padding.
        click(&window, 16.0 + 14.0, 32.0 + 6.0 + 2.0 + 14.0);
        assert_eq!(library_backs.get(), 3, "the bar's Back");

        // The controller lets the library go, for the welcome screen.
        let keys = keys_reaching_the_window(&window);
        library.set_shown(false);
        assert!(press_ctrl_q(&window, &keys), "on the welcome screen");
    }

    /// Search left from its field, by each way of going back, leaves the keys
    /// with the page that shows next: Backspace there goes back again, rather
    /// than to the window's shortcuts (where it is a speed). The field went
    /// with the keyboard's focus on it, and the view takes it back.
    #[test]
    fn backspace_goes_back_again_after_search_is_left() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let library = window.global::<Library>();
        let youtube = window.global::<YouTube>();
        // As the controllers do: back from Search shows the first page, a
        // load of its own, and back from there is counted.
        let left = Rc::new(Cell::new(0));
        let counted = left.clone();
        let weak = window.as_weak();
        library.on_back(move || {
            let window = weak.unwrap();
            let library = window.global::<Library>();
            if library.get_page() == "search" {
                library.set_page("home".into());
                library.set_loads(library.get_loads() + 1);
            } else {
                counted.set(counted.get() + 1);
            }
        });
        let counted = left.clone();
        let weak = window.as_weak();
        youtube.on_back(move || {
            let window = weak.unwrap();
            let youtube = window.global::<YouTube>();
            if youtube.get_page() == "search" {
                youtube.set_page("feed".into());
                youtube.set_loads(youtube.get_loads() + 1);
            } else {
                counted.set(counted.get() + 1);
            }
        });
        library.set_can_go_back(true);
        // A pass of the event loop: changes' handlers, then what the pages
        // make and take away.
        let pass = || {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(50));
            i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
        };
        for view in ["library", "youtube"] {
            for how in ["escape", "backspace", "bar", "mouse"] {
                show_page(&window, view, "search");
                pass();
                match how {
                    "escape" => press_key(&window, Key::Escape),
                    "backspace" => press_key(&window, Key::Backspace),
                    // The bar's Back, under the title bar past the bar's
                    // padding, and the mouse's back button over the page.
                    "bar" => click(&window, 16.0 + 14.0, 32.0 + 6.0 + 2.0 + 14.0),
                    _ => {
                        let position = slint::LogicalPosition::new(600.0, 500.0);
                        let button = PointerEventButton::Back;
                        let window = window.window();
                        window.dispatch_event(WindowEvent::PointerMoved { position });
                        window.dispatch_event(WindowEvent::PointerPressed { position, button });
                        window.dispatch_event(WindowEvent::PointerReleased { position, button });
                    }
                }
                let first = if view == "library" { "home" } else { "feed" };
                let page = if view == "library" {
                    library.get_page()
                } else {
                    youtube.get_page()
                };
                assert_eq!(page, first, "{view} {how}");
                left.set(0);
                keys.borrow_mut().clear();
                pass();
                press_key(&window, Key::Backspace);
                assert_eq!(left.get(), 1, "{view} {how}: Backspace went back");
                assert!(
                    keys.borrow().is_empty(),
                    "{view} {how}: {:?}",
                    keys.borrow()
                );
                assert!(press_ctrl_q(&window, &keys), "{view} {how}");
            }
        }
    }

    /// The sign-in card is in the middle of the space under the library's
    /// bar, as a dialog is in the window, however tall or wide the window;
    /// in the smallest, which it doesn't fit, it scrolls both ways. Found by
    /// where clicks press its Cancel button, on the card's last row.
    #[test]
    fn the_sign_in_card_is_in_the_middle_under_the_bar() {
        use slint::platform::WindowEvent;
        let window = window_for_keys();
        let library = window.global::<Library>();
        let cancels = Rc::new(Cell::new(0));
        let counted = cancels.clone();
        library.on_cancel_sign_in(move || counted.set(counted.get() + 1));
        library.set_sign_in(crate::LibrarySignIn {
            step: "address".into(),
            ..Default::default()
        });
        show_page(&window, "library", "sign-in");
        let presses = |x: f32, y: f32| {
            let before = cancels.get();
            click(&window, x, y);
            cancels.get() > before
        };
        let resize = |width: u32, height: u32| {
            window
                .window()
                .set_size(slint::PhysicalSize::new(width, height));
            i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
        };
        // Cancel's box: the first point pressing it of a grid of clicks
        // between `left` and `right`, then its edges, from there outwards.
        let find = |left: f32, right: f32, height: f32| {
            let (x, y) = (76..height as i32).step_by(8).find_map(|y| {
                (left as i32..right as i32)
                    .step_by(12)
                    .find(|x| presses(*x as f32, y as f32))
                    .map(|x| (x as f32, y as f32))
            })?;
            let edge = |step: (f32, f32)| {
                let mut at = (x, y);
                while presses(at.0 + step.0, at.1 + step.1) {
                    at = (at.0 + step.0, at.1 + step.1);
                }
                at
            };
            Some((
                edge((-1.0, 0.0)).0,
                edge((0.0, -1.0)).1,
                edge((1.0, 0.0)).0,
                edge((0.0, 1.0)).1,
            ))
        };
        let mut boxes = Vec::new();
        for (width, height) in [(1280, 720), (1280, 920), (960, 720)] {
            resize(width, height);
            // In the right half of a card 440 wide in the window's middle.
            let middle = width as f32 / 2.0;
            boxes.push(find(middle, middle + 220.0, height as f32).expect("no Cancel"));
        }
        // 200 px taller moves the card down by half that, and 320 px narrower
        // moves it left by half that, as the middle does.
        assert!((boxes[1].1 - boxes[0].1 - 100.0).abs() <= 1.0, "{boxes:?}");
        assert!((boxes[0].0 - boxes[2].0 - 160.0).abs() <= 1.0, "{boxes:?}");

        // The smallest window: scrolling down and then across moves the card.
        resize(360, 220);
        let position = slint::LogicalPosition::new(180.0, 150.0);
        let scroll = |delta_x: f32, delta_y: f32| {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position,
                    delta_x,
                    delta_y,
                });
        };
        scroll(0.0, -1000.0);
        let (left, _, _, bottom) = find(0.0, 360.0, 220.0).expect("no Cancel at the bottom");
        assert!(bottom < 220.0);
        scroll(-1000.0, 0.0);
        let (left_after, ..) = find(0.0, 360.0, 220.0).expect("no Cancel across");
        assert!(left_after < left, "{left} to {left_after}");
    }

    /// What appears in a step while it shows grows the card downwards: the
    /// field being typed in stays where it is, so Cancel, below the message
    /// that Enter brings, moves down by all of the message's height rather
    /// than half of it. A step arriving centres the card again.
    #[test]
    fn a_note_appearing_grows_the_sign_in_card_downwards() {
        let window = window_for_keys();
        let library = window.global::<Library>();
        let cancels = Rc::new(Cell::new(0));
        let counted = cancels.clone();
        library.on_cancel_sign_in(move || counted.set(counted.get() + 1));
        library.set_sign_in(crate::LibrarySignIn {
            step: "address".into(),
            ..Default::default()
        });
        let pass = || {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(50));
            i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
        };
        show_page(&window, "library", "sign-in");
        window
            .window()
            .set_size(slint::PhysicalSize::new(1280, 720));
        // The step is put in place, then measured a moment later.
        pass();
        pass();
        let presses = |x: f32, y: f32| {
            let before = cancels.get();
            click(&window, x, y);
            cancels.get() > before
        };
        // The top of Cancel, in the right half of the card.
        let cancel_top = || {
            (76..720)
                .find(|y| (640..860).step_by(6).any(|x| presses(x as f32, *y as f32)))
                .expect("no Cancel") as f32
        };
        let before = cancel_top();
        // A message after Enter.
        let message: SharedString = "Couldn't reach the server: connection refused.".into();
        library.set_sign_in(crate::LibrarySignIn {
            step: "address".into(),
            message: message.clone(),
            ..Default::default()
        });
        pass();
        let grown = cancel_top() - before;
        // Its line and the step's spacing above it are more than 30 px;
        // centring the card again would move Cancel by half.
        assert!(grown > 30.0, "Cancel moved down by {grown}");

        // Through the password step and back with the same message, the
        // card is centred with it: Cancel moves by half as much.
        library.set_sign_in(crate::LibrarySignIn {
            step: "password".into(),
            ..Default::default()
        });
        pass();
        pass();
        library.set_sign_in(crate::LibrarySignIn {
            step: "address".into(),
            message,
            ..Default::default()
        });
        pass();
        pass();
        let centred = cancel_top() - before;
        assert!(
            (centred - grown / 2.0).abs() <= 1.0,
            "{centred} after {grown}"
        );
    }

    /// The YouTube search field tells the controller what it holds as it is
    /// typed in, which stops a search on its way once it is empty
    /// (src/youtube/view.rs). Backspace on the empty field still goes back,
    /// and Ctrl+Q still quits from it.
    #[test]
    fn the_youtube_search_field_says_when_it_is_emptied() {
        use slint::platform::Key;
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let youtube = window.global::<YouTube>();
        let edits = Rc::new(RefCell::new(Vec::<String>::new()));
        let heard = edits.clone();
        youtube.on_search_edited(move |text| heard.borrow_mut().push(text.into()));
        let backs = Rc::new(Cell::new(0));
        let counted = backs.clone();
        youtube.on_back(move || counted.set(counted.get() + 1));
        youtube.set_search_text(SharedString::new());
        show_page(&window, "youtube", "search");
        press_key(&window, "a");
        press_key(&window, "b");
        press_key(&window, Key::Backspace);
        press_key(&window, Key::Backspace);
        assert_eq!(*edits.borrow(), ["a", "ab", "a", ""]);
        assert_eq!(backs.get(), 0, "Backspace deleted");
        press_key(&window, Key::Backspace);
        assert_eq!(backs.get(), 1, "Backspace on the empty field");
        assert_eq!(edits.borrow().len(), 4, "nothing more was edited");
        assert!(keys.borrow().is_empty(), "{:?}", keys.borrow());
        assert!(press_ctrl_q(&window, &keys));
    }

    /// The title bar's Home shows over the library, the YouTube section and a
    /// file playing, not on the welcome screen or in music mode, and asks for
    /// the welcome screen. The keys work on as the view goes for it.
    #[test]
    fn the_title_bar_goes_home_from_the_library_the_section_and_a_file() {
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let actions: Rc<RefCell<Vec<String>>> = Rc::default();
        let seen = actions.clone();
        window
            .global::<Actions>()
            .on_patina(move |action| seen.borrow_mut().push(action.to_string()));
        for (view, page, shown) in [
            ("welcome", "", false),
            ("library", "home", true),
            ("library", "sign-in", true),
            ("youtube", "feed", true),
            ("player", "", true),
            ("music", "", false),
        ] {
            show_page(&window, view, page);
            assert_eq!(window.get_can_go_home(), shown, "{view} {page}");
        }

        // Over a file playing too, which the window then stops.
        show_page(&window, "player", "");
        actions.borrow_mut().clear();
        window.set_controls_visible(true);
        click(&window, 1280.0 - 124.0 - 3.0 * 34.0 + 14.0, 2.0 + 14.0);
        assert_eq!(*actions.borrow(), ["welcome"], "player");

        for view in ["library", "youtube"] {
            show_page(
                &window,
                view,
                if view == "library" { "home" } else { "feed" },
            );
            actions.borrow_mut().clear();
            // Clicked as the mouse does. The title bar ends in the window's
            // buttons, 40px each after 4px, then Float on Top and Picture in
            // Picture, 28px each after 6px; Home is before them.
            click(&window, 1280.0 - 124.0 - 3.0 * 34.0 + 14.0, 2.0 + 14.0);
            assert_eq!(*actions.borrow(), ["welcome"], "{view}");
            // As the window does with it.
            window.global::<Library>().set_shown(false);
            window.global::<YouTube>().set_shown(false);
            assert!(!window.get_can_go_home(), "{view}: on the welcome screen");
            assert!(
                press_ctrl_q(&window, &keys),
                "{view}: on the welcome screen"
            );
        }
    }

    /// The Patina actions the window is asked for.
    fn actions_asked(window: &PlayerWindow) -> Rc<RefCell<Vec<String>>> {
        let actions: Rc<RefCell<Vec<String>>> = Rc::default();
        let seen = actions.clone();
        window
            .global::<Actions>()
            .on_patina(move |action| seen.borrow_mut().push(action.to_string()));
        actions
    }

    /// The pointer at `x`, `y` for long enough that what it brings up has
    /// faded in.
    fn hover(window: &PlayerWindow, x: f32, y: f32) {
        use slint::platform::WindowEvent;
        let position = slint::LogicalPosition::new(x, y);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
    }

    /// Home is there in every view that plays but picture in picture: in
    /// the title bar, on the controller bar where Patina's title bar isn't
    /// over the video (full screen, the system's title bar), and with music
    /// mode's buttons.
    #[test]
    fn home_is_there_wherever_something_plays() {
        let window = window_for_keys();
        let actions = actions_asked(&window);
        let platform = window.global::<Platform>();
        let press = |x: f32, y: f32| {
            hover(&window, x, y);
            actions.borrow_mut().clear();
            click(&window, x, y);
            actions.borrow().clone()
        };
        // The title bar ends in the window's buttons, 40px each after 4px,
        // then Float on Top and Picture in Picture, 28px each after 6px; Home
        // is before them.
        let title_bar = (1280.0 - 124.0 - 3.0 * 34.0 + 14.0, 2.0 + 14.0);
        // The controller is 460 wide at the bottom's middle, 24px up; its
        // toolbar ends 10px in and 8px down, in buttons 24px wide and 28px
        // tall 2px apart, and Home leads it before the four by default.
        let controller = (
            (1280.0 - 460.0) / 2.0 + 460.0 - 10.0 - (5.0 * 24.0 + 4.0 * 2.0) + 12.0,
            720.0 - 24.0 - 74.0 + 8.0 + 14.0,
        );

        show_page(&window, "player", "");
        assert_eq!(press(title_bar.0, title_bar.1), ["welcome"], "a window");
        assert_ne!(press(controller.0, controller.1), ["welcome"], "a window");

        // The system's title bar: Patina's isn't drawn.
        platform.set_overlay_titlebar(false);
        show_page(&window, "player", "");
        assert_eq!(
            press(controller.0, controller.1),
            ["welcome"],
            "the system's title bar"
        );
        platform.set_overlay_titlebar(true);

        // Music mode's buttons, at the top on the left: close, back, and
        // home, 13px each, 5px apart, inside 3px.
        show_page(&window, "music", "");
        assert_eq!(
            press(8.0 + 3.0 + 6.0, 6.0 + 3.0 + 2.0 * 18.0 + 6.0),
            ["welcome"],
            "music mode"
        );

        // Without the cover they are 12px each, 2px apart, inside 2px, from
        // 2px down, and end above the strip's elapsed time, whose digits
        // begin 49px down: a click there reaches none of them.
        window.set_music_art(false);
        show_page(&window, "music", "");
        assert_eq!(
            press(8.0 + 2.0 + 6.0, 2.0 + 2.0 + 2.0 * 14.0 + 6.0),
            ["welcome"],
            "music mode without the cover"
        );
        assert!(
            press(8.0 + 2.0 + 6.0, 50.0).is_empty(),
            "the elapsed time under them"
        );
    }

    /// The controller's toolbar stays clear of the transport buttons: five
    /// fit at its full width (fewer in a narrow window), and past that the
    /// chosen buttons last in the list give way, while Home and a music
    /// button for audio stay.
    #[test]
    fn the_toolbar_gives_way_to_the_transport_buttons() {
        let window = window_for_keys();
        let actions = actions_asked(&window);
        let playback = window.global::<Playback>();
        let prefs = window.global::<Prefs>();
        let platform = window.global::<Platform>();
        // The controller is 460 wide at the bottom's middle, 24px up; its
        // toolbar ends 10px in and 8px down, in buttons 24px wide and 28px
        // tall 2px apart, counted here from the end. Fast-forward is 34px
        // wide and ends 69px right of the middle, at the same height.
        let left = (1280.0 - 460.0) / 2.0;
        let y = 720.0 - 24.0 - 74.0 + 8.0 + 14.0;
        let slot = |from_end: f32| left + 460.0 - 10.0 - 12.0 - 26.0 * from_end;
        let fast_forward = left + 230.0 + 69.0 - 17.0;
        let press = |x: f32| {
            hover(&window, x, y);
            actions.borrow_mut().clear();
            click(&window, x, y);
            actions.borrow().clone()
        };
        let choose = |buttons: &[&str]| {
            let buttons: Vec<SharedString> = buttons.iter().map(|&b| b.into()).collect();
            prefs.set_toolbar_music(buttons.iter().any(|b| b == "music"));
            prefs.set_toolbar_buttons(ModelRc::new(VecModel::from(buttons)));
        };
        let all = [
            "pip",
            "playlist",
            "settings",
            "subtitles",
            "screenshot",
            "fullscreen",
            "music",
        ];

        choose(&all);
        show_page(&window, "player", "");
        assert_eq!(press(slot(0.0)), ["toolbar screenshot"], "a window");
        assert_eq!(press(slot(4.0)), ["toolbar pip"], "a window");
        assert_eq!(press(fast_forward), ["osc-right"], "a window");

        // The system's title bar: Home comes first, and four of them.
        platform.set_overlay_titlebar(false);
        show_page(&window, "player", "");
        assert_eq!(press(slot(0.0)), ["toolbar subtitles"], "with Home");
        assert_eq!(press(slot(4.0)), ["welcome"], "with Home");
        assert_eq!(press(fast_forward), ["osc-right"], "with Home");

        // Audio keeps a music button, the toolbar's own or the one after the
        // others, and three of the rest.
        playback.set_audio_only(true);
        for (buttons, which) in [(&all[..], "its own"), (&all[..6], "the one after")] {
            choose(buttons);
            assert_eq!(press(slot(0.0)), ["toolbar music"], "audio, {which}");
            assert_eq!(press(slot(1.0)), ["toolbar settings"], "audio, {which}");
            assert_eq!(press(slot(4.0)), ["welcome"], "audio, {which}");
            assert_eq!(press(fast_forward), ["osc-right"], "audio, {which}");
        }
    }

    /// Audio played out of music mode has a button back into it in the
    /// controller, after the toolbar's, unless the toolbar has its own. The
    /// keys work on in music mode and out of it again.
    #[test]
    fn audio_out_of_music_mode_has_a_way_back() {
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let actions = actions_asked(&window);
        let playback = window.global::<Playback>();
        let prefs = window.global::<Prefs>();
        show_page(&window, "player", "");
        // The controller's last button: the controller is 460 wide at the
        // bottom's middle, 24px up, and its toolbar ends 10px in, 8px down,
        // in buttons 24px wide and 28px tall.
        let (x, y) = (
            (1280.0 - 460.0) / 2.0 + 460.0 - 10.0 - 12.0,
            720.0 - 24.0 - 74.0 + 8.0 + 14.0,
        );
        let button_at = |from_end: f32| {
            let bx = x - 26.0 * from_end;
            hover(&window, bx, y);
            actions.borrow_mut().clear();
            click(&window, bx, y);
            actions.borrow().clone()
        };
        let last_button = || button_at(0.0);
        assert_eq!(last_button(), ["toolbar settings"], "a video");
        assert_eq!(button_at(1.0), ["toolbar media-info"], "media info slot");
        assert_eq!(button_at(2.0), ["toolbar playlist"], "playlist slot");
        playback.set_audio_only(true);
        assert_eq!(last_button(), ["toolbar music"], "audio");
        // Only once: the toolbar's own is where the preference put it.
        prefs.set_toolbar_buttons(ModelRc::new(VecModel::from(vec![
            SharedString::from("music"),
            "pip".into(),
        ])));
        prefs.set_toolbar_music(true);
        assert_eq!(last_button(), ["toolbar pip"], "audio, with its own");

        // As the window does with it.
        window.set_music_mode(true);
        assert!(press_ctrl_q(&window, &keys), "in music mode");
        window.set_music_mode(false);
        assert!(press_ctrl_q(&window, &keys), "out of music mode");
    }

    /// The playlist's Clear asks for the playlist to go with one entry in it,
    /// the one playing, and the keys work on where the window goes back to
    /// once it has stopped, after a row of the playlist had them.
    #[test]
    fn the_playlist_clears_with_only_what_plays_in_it() {
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let actions = actions_asked(&window);
        show_page(&window, "player", "");
        let entry = PlaylistItem {
            title: "A Song".into(),
            current: true,
            progress: -1.0,
            ..Default::default()
        };
        window
            .global::<Media>()
            .set_playlist(ModelRc::new(VecModel::from(vec![entry])));
        window.set_sidebar_tab("playlist".into());
        window.set_sidebar_open(true);
        i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
        // The row, which gives the playlist's keys the focus: the sidebar is
        // 340 wide under the title bar, and its list starts under the tabs
        // and the playlist's own buttons.
        hover(&window, 1100.0, 140.0);
        click(&window, 1100.0, 140.0);
        // Clear, last in the bottom row, 12px in from the corner.
        actions.borrow_mut().clear();
        click(&window, 1280.0 - 12.0 - 20.0, 720.0 - 12.0 - 14.0);
        assert_eq!(*actions.borrow(), ["clear-playlist"]);

        // As the window does once mpv has stopped.
        window.set_sidebar_open(false);
        for (view, page) in [("welcome", ""), ("library", "home"), ("youtube", "feed")] {
            show_page(&window, view, page);
            assert!(press_ctrl_q(&window, &keys), "{view}");
        }
    }

    /// A page that loads again in place (a server switched to, Home or a
    /// tab picked again) makes its cards again, and so does a grid split
    /// into lines anew for another width. Slint left the keyboard's focus
    /// on the card that had it, gone, and every key went nowhere, Ctrl+Q's
    /// too, until Tab gave the focus back. keep_keyboard has the library take
    /// it back, and Search gives it to its field.
    #[test]
    fn shortcuts_reach_the_window_after_a_page_makes_its_cards_again() {
        use crate::{LibraryCard, LibraryRow};
        use slint::platform::Key;
        i_slint_backend_testing::init_no_event_loop();
        let window = PlayerWindow::new().unwrap();
        let resize = |width| {
            window
                .window()
                .set_size(slint::PhysicalSize::new(width, 720))
        };
        resize(1280);
        let press = |keys: &[SharedString]| press_keys(&window, keys);
        let ctrl_q = [SharedString::from(Key::Control), "q".into()];
        let quits = Rc::new(Cell::new(0));
        let counted = quits.clone();
        window
            .global::<Actions>()
            .on_key(move |text, _, ctrl, _, _, _| {
                let quit = text == "q" && ctrl;
                if quit {
                    counted.set(counted.get() + 1);
                }
                quit
            });
        let library = window.global::<Library>();
        let opened = Rc::new(Cell::new(0));
        let counted = opened.clone();
        library.on_open(move |_, _| counted.set(counted.get() + 1));
        let row = || {
            let card = LibraryCard {
                id: "show".into(),
                kind: "series".into(),
                title: "A Show".into(),
                aspect: 2.0 / 3.0,
                progress: -1.0,
                ..Default::default()
            };
            LibraryRow {
                id: "row".into(),
                title: "Shows".into(),
                cards: ModelRc::new(VecModel::from(vec![card; 3])),
            }
        };
        let rows = Rc::new(VecModel::from(vec![row()]));
        library.set_rows(rows.clone().into());
        // As the controller does, a grid's lines are made again for
        // another number of columns.
        let lines = rows.clone();
        library.on_columns(move |_| lines.set_vec(vec![row()]));
        library.set_shown(true);
        window.show().unwrap();

        for how in ["home", "grid", "grid resized", "search"] {
            resize(1280);
            let page = how.split(' ').next().unwrap();
            library.set_page(page.into());
            library.set_loads(library.get_loads() + 1);
            // Tab until a card has the focus, which Enter on it shows.
            let before = opened.get();
            for _ in 0..8 {
                press(&[Key::Tab.into()]);
                press(&[Key::Return.into()]);
                if opened.get() > before {
                    break;
                }
            }
            assert_eq!(opened.get(), before + 1, "no card took the focus: {how}");
            if how == "grid resized" {
                resize(700);
            } else {
                rows.set_vec(vec![row()]);
                library.set_loads(library.get_loads() + 1);
            }
            let before = quits.get();
            press(&ctrl_q);
            assert_eq!(quits.get(), before + 1, "once made again: {how}");
            if how == "search" {
                library.set_search_text(SharedString::new());
                press(&["x".into()]);
                assert_eq!(library.get_search_text(), "x", "the field has the focus");
            }
        }

        // A dialog over the library keeps the keyboard through a load.
        library.set_page("home".into());
        window.set_dialog("open-url".into());
        window.set_dialog_text(SharedString::new());
        press(&["a".into()]);
        rows.set_vec(vec![row()]);
        library.set_loads(library.get_loads() + 1);
        press(&["b".into()]);
        assert_eq!(window.get_dialog_text(), "ab", "the dialog kept the focus");
    }

    /// The section's History page asks the window to make sure before it
    /// clears, from the keyboard as from the mouse; Escape leaves it be. The
    /// button the keyboard pressed goes with the videos, and the keys work on.
    #[test]
    fn the_youtube_history_clears_once_a_dialog_has_made_sure() {
        use slint::platform::Key;
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let youtube = window.global::<YouTube>();
        let cleared = Rc::new(Cell::new(0));
        let counted = cleared.clone();
        youtube.on_clear_history(move || counted.set(counted.get() + 1));
        let backs = Rc::new(Cell::new(0));
        let counted = backs.clone();
        youtube.on_back(move || counted.set(counted.get() + 1));
        show_page(&window, "youtube", "history");
        assert!(press_ctrl_q(&window, &keys), "on the page");

        // Tab reaches Clear History… after the bar's entries, which go
        // nowhere here as nothing answers them.
        let tab_to_clear = || {
            for _ in 0..12 {
                press_key(&window, Key::Tab);
                press_key(&window, Key::Return);
                if window.get_dialog() != "" {
                    return;
                }
            }
            panic!("Clear History… took no focus");
        };
        tab_to_clear();
        assert_eq!(window.get_dialog(), "clear-youtube-history");
        press_key(&window, Key::Escape);
        assert_eq!(window.get_dialog(), "");
        assert_eq!(cleared.get(), 0, "Escape cleared it");

        tab_to_clear();
        press_key(&window, Key::Return);
        assert_eq!(window.get_dialog(), "");
        assert_eq!(cleared.get(), 1);
        // As the controller does: the page has nothing left, and the button
        // that had the keyboard has gone.
        set_youtube_lines(&youtube, youtube_lines(0));
        youtube.set_loads(youtube.get_loads() + 1);
        i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
        assert!(press_ctrl_q(&window, &keys), "once cleared");
        let before = backs.get();
        press_key(&window, Key::Backspace);
        assert_eq!(backs.get(), before + 1, "Backspace once cleared");
    }

    /// A card's menu has Copy Link, which names the card's video; the keys
    /// work on after it, as after any choice from a menu.
    #[test]
    fn a_cards_menu_copies_its_link() {
        use slint::platform::Key;
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let youtube = window.global::<YouTube>();
        let plays = Rc::new(Cell::new(0));
        let counted = plays.clone();
        youtube.on_play(move |_| counted.set(counted.get() + 1));
        let copied: Rc<RefCell<Vec<String>>> = Rc::default();
        let seen = copied.clone();
        youtube.on_copy_link(move |id| seen.borrow_mut().push(id.to_string()));
        show_page(&window, "youtube", "feed");
        let before = plays.get();
        for _ in 0..12 {
            press_key(&window, Key::Tab);
            press_key(&window, Key::Return);
            if plays.get() > before {
                break;
            }
        }
        assert_eq!(plays.get(), before + 1, "no card took the focus");
        press_key(&window, Key::Menu);
        // Play, Play From Here, Save to Watch Later, Download, Mark as
        // Watched, then Copy Link past the separator, which the arrows skip.
        for _ in 0..6 {
            press_key(&window, Key::DownArrow);
        }
        press_key(&window, Key::Return);
        assert_eq!(*copied.borrow(), ["aaaaaaaaaaa"]);
        assert!(press_ctrl_q(&window, &keys), "after the menu");
    }

    /// A card's menu acts on the video it was opened on, though an update
    /// refills the lines in place under it and puts another video in that
    /// card.
    #[test]
    fn a_cards_menu_keeps_its_video_through_a_refill() {
        use slint::platform::Key;
        let window = window_for_keys();
        let youtube = window.global::<YouTube>();
        let played: Rc<RefCell<Vec<String>>> = Rc::default();
        let seen = played.clone();
        youtube.on_play(move |id| seen.borrow_mut().push(id.to_string()));
        let copied: Rc<RefCell<Vec<String>>> = Rc::default();
        let seen = copied.clone();
        youtube.on_copy_link(move |id| seen.borrow_mut().push(id.to_string()));
        show_page(&window, "youtube", "feed");
        for _ in 0..12 {
            press_key(&window, Key::Tab);
            press_key(&window, Key::Return);
            if !played.borrow().is_empty() {
                break;
            }
        }
        assert_eq!(played.borrow().len(), 1, "no card took the focus");
        let refill = |id: &str| {
            // As fill does in place: the same lines, their cards' data replaced.
            let lines = youtube.get_lines();
            for l in 0..lines.row_count() {
                let cards = lines.row_data(l).unwrap().cards;
                for c in 0..cards.row_count() {
                    let mut card = cards.row_data(c).unwrap();
                    card.id = id.into();
                    cards.set_row_data(c, card);
                }
            }
            i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
        };
        press_key(&window, Key::Menu);
        refill("bbbbbbbbbbb");
        // Copy Link, past the separator, as in a_cards_menu_copies_its_link.
        for _ in 0..6 {
            press_key(&window, Key::DownArrow);
        }
        press_key(&window, Key::Return);
        assert_eq!(*copied.borrow(), ["aaaaaaaaaaa"]);
        // Play, the first item, on a card refilled again under its menu.
        press_key(&window, Key::Menu);
        refill("ccccccccccc");
        press_key(&window, Key::DownArrow);
        press_key(&window, Key::Return);
        assert_eq!(played.borrow().last().unwrap(), "bbbbbbbbbbb");
    }

    /// The Channels page tells the controller what of its list is in sight,
    /// with the heights its lines have, so that pictures reach the channels
    /// far down it: a channel's line is a third as tall as a line of videos.
    #[test]
    fn the_channels_page_says_what_of_it_is_in_sight() {
        use slint::platform::WindowEvent;
        let window = window_for_keys();
        let youtube = window.global::<YouTube>();
        let said: Rc<RefCell<Option<crate::YouTubeSight>>> = Rc::default();
        let seen = said.clone();
        youtube.on_lines_shown(move |sight| *seen.borrow_mut() = Some(sight));
        let channel = crate::YouTubeLine {
            id: "channel".into(),
            kind: "channel".into(),
            ..Default::default()
        };
        let mut channels = vec![channel; 60];
        crate::youtube::lines::place_lines(&mut channels);
        set_youtube_lines(&youtube, ModelRc::new(VecModel::from(channels)));
        youtube.set_page("channels".into());
        youtube.set_loads(youtube.get_loads() + 1);
        youtube.set_shown(true);
        i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
        let sight = said.borrow().clone().expect("nothing was said");
        assert_eq!(sight.top, 0.0);
        assert_eq!((sight.channel, sight.heading), (66.0, 34.0));
        assert!(sight.videos > 3.0 * sight.channel, "{sight:?}");
        let height = sight.bottom - sight.top;
        assert!(height > 400.0, "{sight:?}");

        let position = slint::LogicalPosition::new(600.0, 500.0);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position,
                delta_x: 0.0,
                delta_y: -1200.0,
            });
        let sight = said.borrow().clone().unwrap();
        assert!(sight.top >= 1000.0, "{sight:?}");
        assert_eq!(sight.bottom - sight.top, height);
    }

    /// Presses keys as a window's event hook has them reach Slint: each after
    /// keep_keyboard, as winit's are.
    fn press_keys(window: &PlayerWindow, keys: &[SharedString]) {
        use slint::platform::WindowEvent;
        for text in keys {
            keep_keyboard(window, true);
            let text = text.clone();
            window
                .window()
                .dispatch_event(WindowEvent::KeyPressed { text });
        }
        for text in keys.iter().rev() {
            keep_keyboard(window, true);
            let text = text.clone();
            window
                .window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        }
    }

    /// The mpv commands, with their arguments, and the Patina actions the
    /// window is asked for, in order.
    fn commands_asked(window: &PlayerWindow) -> Rc<RefCell<Vec<String>>> {
        let asked: Rc<RefCell<Vec<String>>> = Rc::default();
        let actions = window.global::<Actions>();
        let seen = asked.clone();
        actions.on_mpv(move |args| {
            let args: Vec<_> = args.iter().map(|arg| arg.to_string()).collect();
            seen.borrow_mut().push(args.join(" "));
        });
        let seen = asked.clone();
        actions.on_patina(move |action| seen.borrow_mut().push(action.to_string()));
        asked
    }

    /// A click on the video pauses or resumes at once, though a double click
    /// has an action to wait for: the second click of a double click takes
    /// the first one's pause back, and then the window goes full screen.
    #[test]
    fn a_click_on_the_video_pauses_at_once() {
        let window = window_for_keys();
        let asked = commands_asked(&window);
        let prefs = window.global::<Prefs>();
        // Long enough that the next click starts no double click.
        let wait = || i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
        let asked_after = |clicks: usize| {
            asked.borrow_mut().clear();
            for _ in 0..clicks {
                click(&window, 640.0, 300.0);
            }
            let at_once = asked.borrow().clone();
            wait();
            assert_eq!(*asked.borrow(), at_once, "nothing comes later");
            at_once
        };
        show_page(&window, "player", "");
        assert_eq!(prefs.get_single_click(), "pause", "by default");
        assert_eq!(prefs.get_double_click(), "fullscreen", "by default");
        assert_eq!(asked_after(1), ["cycle pause"]);
        assert_eq!(asked_after(1), ["cycle pause"], "and resumes");
        assert_eq!(
            asked_after(2),
            ["cycle pause", "cycle pause", "toggle-fullscreen"],
            "a double click"
        );

        // A drag of the video moves the window, and pauses nothing.
        {
            use slint::platform::{PointerEventButton, WindowEvent};
            asked.borrow_mut().clear();
            let button = PointerEventButton::Left;
            let window = window.window();
            let from = slint::LogicalPosition::new(640.0, 300.0);
            let to = slint::LogicalPosition::new(700.0, 340.0);
            window.dispatch_event(WindowEvent::PointerMoved { position: from });
            window.dispatch_event(WindowEvent::PointerPressed {
                position: from,
                button,
            });
            window.dispatch_event(WindowEvent::PointerMoved { position: to });
            window.dispatch_event(WindowEvent::PointerReleased {
                position: to,
                button,
            });
            wait();
            assert!(asked.borrow().is_empty(), "a drag: {:?}", asked.borrow());
        }

        // Nothing on the controller reaches the video: its toolbar's first
        // button, and its panel beside the buttons.
        hover(&window, 640.0, 650.0);
        let toolbar = (
            (1280.0 - 460.0) / 2.0 + 460.0 - 10.0 - (4.0 * 24.0 + 3.0 * 2.0) + 12.0,
            720.0 - 24.0 - 74.0 + 8.0 + 14.0,
        );
        for (x, y) in [toolbar, ((1280.0 - 460.0) / 2.0 + 4.0, 720.0 - 24.0 - 4.0)] {
            asked.borrow_mut().clear();
            click(&window, x, y);
            wait();
            assert!(
                !asked
                    .borrow()
                    .iter()
                    .any(|command| command == "cycle pause"),
                "the controller at {x}, {y}: {:?}",
                asked.borrow()
            );
        }

        // Without media the click does nothing, the welcome screen's own
        // controls apart.
        show_page(&window, "welcome", "");
        asked.borrow_mut().clear();
        click(&window, 640.0, 40.0);
        wait();
        assert!(asked.borrow().is_empty(), "{:?}", asked.borrow());
    }

    /// The click waits as before where pausing at once wouldn't fit: for
    /// another action, while a double click would wait out, and where the
    /// double click pauses too, which would undo it. Without a double-click
    /// action, and in music mode, which has none but pausing, it never
    /// waited.
    #[test]
    fn other_clicks_wait_for_a_double_click_as_before() {
        let window = window_for_keys();
        let asked = commands_asked(&window);
        let prefs = window.global::<Prefs>();
        show_page(&window, "player", "");
        // Over the video, and over music mode's cover, which is 300px tall.
        let asked_after = |clicks: usize, wait_ms: u64| {
            asked.borrow_mut().clear();
            for _ in 0..clicks {
                click(&window, 640.0, 150.0);
            }
            let at_once = asked.borrow().clone();
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(wait_ms));
            (at_once, asked.borrow().clone())
        };
        let none: Vec<String> = Vec::new();

        prefs.set_single_click("pip".into());
        assert_eq!(
            asked_after(1, 600),
            (none.clone(), vec!["toggle-pip".into()])
        );
        assert_eq!(
            asked_after(2, 600),
            (
                vec!["toggle-fullscreen".into()],
                vec!["toggle-fullscreen".into()]
            ),
            "a double click"
        );

        prefs.set_single_click("pause".into());
        prefs.set_double_click("pause".into());
        assert_eq!(
            asked_after(1, 600),
            (none.clone(), vec!["cycle pause".into()])
        );
        assert_eq!(
            asked_after(2, 600),
            (vec!["cycle pause".into()], vec!["cycle pause".into()]),
            "a double click pauses once"
        );

        prefs.set_double_click("none".into());
        assert_eq!(
            asked_after(1, 600),
            (vec!["cycle pause".into()], vec!["cycle pause".into()])
        );

        prefs.set_double_click("fullscreen".into());
        show_page(&window, "music", "");
        assert_eq!(
            asked_after(1, 600),
            (vec!["cycle pause".into()], vec!["cycle pause".into()]),
            "music mode"
        );
    }

    /// The click that closes the application menu only closes it: the
    /// menu opened by right-clicking the video, and from the title bar.
    #[test]
    fn a_click_that_closes_the_menu_pauses_nothing() {
        use slint::platform::{PointerEventButton, WindowEvent};
        let window = window_for_keys();
        let asked = commands_asked(&window);
        let wait = || i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
        let pauses = |asked: &Rc<RefCell<Vec<String>>>| {
            asked
                .borrow()
                .iter()
                .filter(|command| *command == "cycle pause")
                .count()
        };
        // Where the menu shows, if it does.
        let menu_at = || {
            use i_slint_core::window::{PopupWindowLocation, WindowInner};
            let popups = WindowInner::from_pub(window.window()).active_popups();
            popups.last().map(|popup| match popup.location {
                PopupWindowLocation::ChildWindow(at) => (at.x, at.y),
                PopupWindowLocation::TopLevel(_) => (f32::NAN, f32::NAN),
            })
        };
        show_page(&window, "player", "");
        let right_click = |x: f32, y: f32| {
            let position = slint::LogicalPosition::new(x, y);
            let button = PointerEventButton::Right;
            let window = window.window();
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        for open in ["right click", "show-menu-at"] {
            wait();
            asked.borrow_mut().clear();
            if open == "right click" {
                right_click(300.0, 100.0);
                assert_eq!(menu_at(), Some((300.0, 100.0)), "where it was opened");
            } else {
                window.invoke_show_menu_at(10.0, 10.0);
                assert_eq!(menu_at(), Some((10.0, 10.0)), "where it was opened");
            }
            click(&window, 900.0, 200.0);
            assert_eq!(menu_at(), None, "{open}: the click closes the menu");
            wait();
            assert_eq!(pauses(&asked), 0, "{open}: {:?}", asked.borrow());
            // The next click pauses as before.
            asked.borrow_mut().clear();
            click(&window, 900.0, 200.0);
            wait();
            assert_eq!(pauses(&asked), 1, "{open}, then: {:?}", asked.borrow());
            click(&window, 900.0, 200.0);
        }
    }

    /// A click of the left button at `x`, `y`.
    fn click(window: &PlayerWindow, x: f32, y: f32) {
        use slint::platform::{PointerEventButton, WindowEvent};
        let position = slint::LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        let window = window.window();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
    }

    fn press_key(window: &PlayerWindow, key: impl Into<SharedString>) {
        press_keys(window, &[key.into()]);
    }

    /// What reaches the window's own keys, each with " ctrl" if it was held.
    fn keys_reaching_the_window(window: &PlayerWindow) -> Rc<RefCell<Vec<String>>> {
        let keys: Rc<RefCell<Vec<String>>> = Rc::default();
        let seen = keys.clone();
        window
            .global::<Actions>()
            .on_key(move |text, _, ctrl, _, _, _| {
                // Tab goes on to move the focus, which is no shortcut.
                if text == "\t" {
                    return false;
                }
                seen.borrow_mut()
                    .push(format!("{text}{}", if ctrl { " ctrl" } else { "" }));
                true
            });
        keys
    }

    /// Ctrl+Q, which has to reach the window's keys wherever the focus is.
    fn press_ctrl_q(window: &PlayerWindow, keys: &Rc<RefCell<Vec<String>>>) -> bool {
        keys.borrow_mut().clear();
        press_keys(
            window,
            &[
                SharedString::from(slint::platform::Key::Control),
                "q".into(),
            ],
        );
        keys.borrow_mut().drain(..).any(|key| key == "q ctrl")
    }

    /// Lines of a library's page, a row or a grid's line of cards.
    fn library_rows(count: usize) -> ModelRc<crate::LibraryRow> {
        let card = crate::LibraryCard {
            id: "show".into(),
            kind: "series".into(),
            title: "A Show".into(),
            aspect: 2.0 / 3.0,
            progress: -1.0,
            ..Default::default()
        };
        let row = crate::LibraryRow {
            id: "row".into(),
            title: "Shows".into(),
            cards: ModelRc::new(VecModel::from(vec![card; 3])),
        };
        ModelRc::new(VecModel::from(vec![row; count]))
    }

    /// Lines of a page of the YouTube section.
    fn youtube_lines(count: usize) -> ModelRc<crate::YouTubeLine> {
        let card = crate::YouTubeCard {
            id: "aaaaaaaaaaa".into(),
            title: "A Video".into(),
            progress: -1.0,
            ..Default::default()
        };
        let line = crate::YouTubeLine {
            id: "videos".into(),
            kind: "videos".into(),
            cards: ModelRc::new(VecModel::from(vec![card; 3])),
            ..Default::default()
        };
        let mut lines = vec![line; count];
        crate::youtube::lines::place_lines(&mut lines);
        ModelRc::new(VecModel::from(lines))
    }

    /// Gives the YouTube section these lines, every one of them made, which
    /// the controller does only for those near the sight.
    fn set_youtube_lines(youtube: &YouTube, lines: ModelRc<crate::YouTubeLine>) {
        youtube.set_near_lines(lines.clone());
        youtube.set_lines(lines);
    }

    /// A page of the library or of the YouTube section, or what shows without
    /// one, to look for the keyboard on.
    fn show_page(window: &PlayerWindow, view: &str, page: &str) {
        let library = window.global::<Library>();
        let youtube = window.global::<YouTube>();
        let playback = window.global::<Playback>();
        youtube.set_shown(false);
        library.set_shown(false);
        playback.set_has_media(false);
        window.set_music_mode(false);
        match view {
            "library" => {
                library.set_rows(library_rows(40));
                library.set_page(page.into());
                library.set_loads(library.get_loads() + 1);
                library.set_shown(true);
            }
            "youtube" => {
                set_youtube_lines(&youtube, youtube_lines(40));
                youtube.set_page(page.into());
                youtube.set_loads(youtube.get_loads() + 1);
                youtube.set_shown(true);
            }
            "player" => playback.set_has_media(true),
            "music" => {
                playback.set_has_media(true);
                window.set_music_mode(true);
            }
            _ => {}
        }
        // Each page's keys take the focus as they are made.
        i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
    }

    fn window_for_keys() -> PlayerWindow {
        i_slint_backend_testing::init_no_event_loop();
        let window = PlayerWindow::new().unwrap();
        window
            .window()
            .set_size(slint::PhysicalSize::new(1280, 720));
        window.show().unwrap();
        window
    }

    /// Chooses Subtitles, then Bigger, from the application menu, as the mouse
    /// does: a submenu's item, which leaves the focus on an item of a closed
    /// menu.
    fn choose_from_a_submenu(window: &PlayerWindow) {
        use slint::platform::Key;
        let chosen = Rc::new(Cell::new(false));
        let seen = chosen.clone();
        window.global::<Actions>().on_mpv(move |args| {
            seen.set(args.iter().any(|arg| arg == "sub-scale"));
        });
        window.invoke_show_menu_at(10.0, 10.0);
        for _ in 0..5 {
            press_key(window, Key::DownArrow);
        }
        press_key(window, Key::RightArrow);
        // Past the separator, which the arrows skip.
        for _ in 0..10 {
            press_key(window, Key::DownArrow);
        }
        press_key(window, Key::Return);
        assert!(chosen.get(), "the menu's item wasn't chosen");
    }

    /// Open Recent opens the file its row shows, though a file loading while
    /// the menu is open moves the history on under it.
    #[test]
    fn open_recent_opens_the_row_chosen_after_history_moves_on() {
        use slint::platform::Key;
        let window = window_for_keys();
        let opened: Rc<RefCell<Vec<String>>> = Rc::default();
        let seen = opened.clone();
        window
            .global::<Actions>()
            .on_open_recent(move |chosen| seen.borrow_mut().push(chosen.to_string()));
        let recent = |paths: &[&str]| {
            let items: Vec<RecentItem> = paths
                .iter()
                .map(|path| RecentItem {
                    title: path.trim_start_matches('/').into(),
                    path: (*path).into(),
                    ..Default::default()
                })
                .collect();
            window
                .global::<Media>()
                .set_recent(ModelRc::new(VecModel::from(items)));
        };
        show_page(&window, "player", "");
        recent(&["/a.mkv", "/b.mkv"]);
        window.invoke_show_menu_at(10.0, 10.0);
        // b.mkv loads in another window: the history has it first now.
        recent(&["/b.mkv", "/a.mkv"]);
        // File, its sixth entry (Open Recent), and that menu's first.
        press_key(&window, Key::DownArrow);
        press_key(&window, Key::RightArrow);
        for _ in 0..6 {
            press_key(&window, Key::DownArrow);
        }
        press_key(&window, Key::RightArrow);
        press_key(&window, Key::DownArrow);
        press_key(&window, Key::Return);
        assert_eq!(*opened.borrow(), ["/a.mkv"]);
    }

    /// Hovering a recent row on the welcome screen reveals its remove button,
    /// which removes only that item without opening it; right-clicking offers
    /// the same removal for the row that was clicked, by path.
    #[test]
    fn welcome_recent_row_removes_single_item_via_button_and_context_menu() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        let window = window_for_keys();
        let opened: Rc<RefCell<Vec<String>>> = Rc::default();
        let removed: Rc<RefCell<Vec<String>>> = Rc::default();
        let seen_open = opened.clone();
        let seen_remove = removed.clone();
        window
            .global::<Actions>()
            .on_open_recent(move |chosen| seen_open.borrow_mut().push(chosen.to_string()));
        window
            .global::<Actions>()
            .on_remove_recent(move |chosen| seen_remove.borrow_mut().push(chosen.to_string()));
        let recent = |paths: &[&str]| {
            let items: Vec<RecentItem> = paths
                .iter()
                .map(|path| RecentItem {
                    title: path.trim_start_matches('/').into(),
                    detail: "/videos".into(),
                    path: (*path).into(),
                    kind: "video".into(),
                })
                .collect();
            window
                .global::<Media>()
                .set_recent(ModelRc::new(VecModel::from(items)));
        };
        show_page(&window, "welcome", "");
        recent(&["/a.mkv", "/b.mkv"]);
        i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();

        let click = |pos: slint::LogicalPosition, button: PointerEventButton| {
            let w = window.window();
            w.dispatch_event(WindowEvent::PointerMoved { position: pos });
            w.dispatch_event(WindowEvent::PointerPressed {
                position: pos,
                button,
            });
            w.dispatch_event(WindowEvent::PointerReleased {
                position: pos,
                button,
            });
        };

        // Clicking the row body opens the item without removing it.
        let row0 = slint::LogicalPosition::new(500.0, 135.0);
        click(row0, PointerEventButton::Left);
        assert_eq!(*opened.borrow(), ["/a.mkv"]);
        assert!(removed.borrow().is_empty());

        // Hovering row 0 reveals its remove button at the right edge of the
        // card (1280 - 28 outer - 14 card - 8 row padding - 12 half button);
        // clicking it removes only that item without opening it.
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: row0 });
        let remove0 = slint::LogicalPosition::new(1218.0, 135.0);
        click(remove0, PointerEventButton::Left);
        assert_eq!(*removed.borrow(), ["/a.mkv"]);
        assert_eq!(*opened.borrow(), ["/a.mkv"]);

        // Right-clicking row 1 remembers its path even if the list changes
        // while the context menu is open.
        let row1 = slint::LogicalPosition::new(500.0, 183.0);
        click(row1, PointerEventButton::Right);
        recent(&["/b.mkv", "/a.mkv"]);
        // Open, then Remove from Recent (skipping the separator).
        press_key(&window, Key::DownArrow);
        press_key(&window, Key::DownArrow);
        press_key(&window, Key::Return);
        assert_eq!(*removed.borrow(), ["/a.mkv", "/b.mkv"]);
        assert_eq!(*opened.borrow(), ["/a.mkv"]);
    }

    /// Every key but Tab reached nothing after a choice from a submenu, in the
    /// views' keys: Slint leaves the focus on an item of a closed menu.
    #[test]
    fn keys_work_after_a_choice_from_a_submenu() {
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        for (view, page) in [
            ("library", "home"),
            ("library", "grid"),
            ("youtube", "feed"),
            ("youtube", "saved"),
            ("youtube", "history"),
            ("youtube", "channel"),
            ("welcome", ""),
            ("player", ""),
            ("music", ""),
        ] {
            show_page(&window, view, page);
            assert!(press_ctrl_q(&window, &keys), "before: {view} {page}");
            choose_from_a_submenu(&window);
            assert!(press_ctrl_q(&window, &keys), "after: {view} {page}");
        }
    }

    /// A field goes on being typed in after a choice from a submenu.
    #[test]
    fn a_field_keeps_the_typing_after_a_choice_from_a_submenu() {
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let library = window.global::<Library>();
        let youtube = window.global::<YouTube>();

        show_page(&window, "library", "search");
        press_key(&window, "a");
        choose_from_a_submenu(&window);
        press_key(&window, "q");
        assert_eq!(library.get_search_text(), "aq");

        show_page(&window, "youtube", "search");
        press_key(&window, "a");
        choose_from_a_submenu(&window);
        press_key(&window, "q");
        assert_eq!(youtube.get_search_text(), "aq");

        youtube.set_wants_field(true);
        show_page(&window, "youtube", "channels");
        press_key(&window, "a");
        choose_from_a_submenu(&window);
        press_key(&window, "q");
        assert_eq!(youtube.get_channel_text(), "aq");
        assert!(keys.borrow().is_empty(), "{:?}", keys.borrow());
    }

    /// A focused card scrolled out of a list: its row is destroyed, and every
    /// key went nowhere until Tab. The view takes the keyboard, and Tab goes
    /// on from there.
    #[test]
    fn keys_work_after_a_focused_card_is_scrolled_out_of_its_list() {
        use slint::platform::{Key, WindowEvent};
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let opened = Rc::new(Cell::new(0));
        let library = window.global::<Library>();
        let counted = opened.clone();
        library.on_open(move |_, _| counted.set(counted.get() + 1));
        let youtube = window.global::<YouTube>();
        let counted = opened.clone();
        youtube.on_play(move |_| counted.set(counted.get() + 1));
        let backs = Rc::new(Cell::new(0));
        let counted = backs.clone();
        library.on_back(move || counted.set(counted.get() + 1));
        library.set_can_go_back(true);
        let counted = backs.clone();
        youtube.on_back(move || counted.set(counted.get() + 1));
        let position = slint::LogicalPosition::new(600.0, 500.0);
        let tab_to_a_card = || {
            let before = opened.get();
            for _ in 0..24 {
                press_key(&window, Key::Tab);
                press_key(&window, Key::Return);
                if opened.get() > before {
                    return;
                }
            }
            panic!("no card took the focus");
        };
        for (view, page) in [
            ("library", "home"),
            ("library", "grid"),
            ("library", "search"),
            ("youtube", "feed"),
            ("youtube", "search"),
            ("youtube", "saved"),
            ("youtube", "channel"),
        ] {
            show_page(&window, view, page);
            tab_to_a_card();
            window
                .window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            for _ in 0..40 {
                window
                    .window()
                    .dispatch_event(WindowEvent::PointerScrolled {
                        position,
                        delta_x: 0.0,
                        delta_y: -120.0,
                    });
            }
            assert!(press_ctrl_q(&window, &keys), "Ctrl+Q: {view} {page}");
            // The view has it, where Enter stops and Backspace goes back; on
            // Search, the field would take the Backspace.
            let before = (opened.get(), backs.get());
            press_key(&window, Key::Return);
            press_key(&window, Key::Backspace);
            assert_eq!(opened.get(), before.0, "the card kept it: {view} {page}");
            assert_eq!(
                backs.get(),
                before.1 + 1,
                "the view hasn't it: {view} {page}"
            );
            assert!(keys.borrow().is_empty(), "{:?}", keys.borrow());
            tab_to_a_card();
        }
    }

    /// A control scrolled off a page that keeps it, out of sight: Slint drops
    /// the focus, and the key that finds it there.
    #[test]
    fn keys_work_after_a_focused_control_is_clipped_out_of_its_page() {
        use slint::platform::{Key, WindowEvent};
        let window = window_for_keys();
        window
            .window()
            .set_size(slint::PhysicalSize::new(1280, 300));
        let keys = keys_reaching_the_window(&window);
        let library = window.global::<Library>();
        let plays = Rc::new(Cell::new(0));
        let counted = plays.clone();
        library.on_play(move |_, _| counted.set(counted.get() + 1));
        library.set_detail(crate::LibraryDetail {
            id: "film".into(),
            kind: "movie".into(),
            title: "A Film".into(),
            loaded: true,
            can_play: true,
            ..Default::default()
        });
        show_page(&window, "library", "detail");
        let before = plays.get();
        press_key(&window, Key::Tab);
        press_key(&window, Key::Return);
        assert_eq!(plays.get(), before + 1, "Play took no focus");
        let position = slint::LogicalPosition::new(600.0, 250.0);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position,
                delta_x: 0.0,
                delta_y: -2000.0,
            });
        // One key on its own: of Ctrl+Q, Slint would only drop the Ctrl.
        press_key(&window, "f");
        assert_eq!(*keys.borrow(), ["f"], "after scrolling");
    }

    /// Closing a dialog gave the keyboard to the window's keys, wherever it
    /// had been: on Search, "q" then quit Patina, and Backspace reset the
    /// player's speed. A field being typed in has it back, and otherwise the
    /// view.
    #[test]
    fn a_view_has_the_keyboard_back_when_a_dialog_closes() {
        use slint::platform::Key;
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let library = window.global::<Library>();
        let youtube = window.global::<YouTube>();
        let backs = Rc::new(Cell::new(0));
        let counted = backs.clone();
        library.on_back(move || counted.set(counted.get() + 1));
        library.set_can_go_back(true);
        let counted = backs.clone();
        youtube.on_back(move || counted.set(counted.get() + 1));
        let cover = |dialog: &str| {
            window.set_dialog(dialog.into());
            window.set_dialog_text(SharedString::new());
            i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
        };
        // Each way out of a dialog, each ending in the same place.
        let close = |dialog: &str| match dialog {
            "jump-to" => {
                press_key(&window, "1");
                press_key(&window, Key::Return);
            }
            "clear-recent" | "clear-youtube-history" => press_key(&window, Key::Return),
            _ => press_key(&window, Key::Escape),
        };
        for dialog in [
            "shortcuts",
            "about",
            "open-url",
            "jump-to",
            "clear-recent",
            "clear-youtube-history",
        ] {
            // In a field: typing goes on in it.
            show_page(&window, "library", "search");
            library.set_search_text(SharedString::new());
            press_key(&window, "a");
            cover(dialog);
            close(dialog);
            assert_eq!(window.get_dialog(), "", "{dialog}");
            press_key(&window, "q");
            assert_eq!(library.get_search_text(), "aq", "library search: {dialog}");
            press_key(&window, Key::Backspace);
            assert_eq!(library.get_search_text(), "a", "library search: {dialog}");

            show_page(&window, "youtube", "search");
            youtube.set_search_text(SharedString::new());
            press_key(&window, "a");
            cover(dialog);
            close(dialog);
            press_key(&window, "q");
            assert_eq!(youtube.get_search_text(), "aq", "youtube search: {dialog}");
            press_key(&window, Key::Backspace);
            assert_eq!(youtube.get_search_text(), "a", "youtube search: {dialog}");

            youtube.set_channel_text(SharedString::new());
            youtube.set_wants_field(true);
            show_page(&window, "youtube", "channels");
            press_key(&window, "a");
            cover(dialog);
            close(dialog);
            press_key(&window, "q");
            assert_eq!(youtube.get_channel_text(), "aq", "channels: {dialog}");
            assert!(keys.borrow().is_empty(), "{dialog}: {:?}", keys.borrow());

            // Not in one: Backspace goes back and Enter stops at the view, and
            // what the view doesn't take goes on to the window.
            for (view, page) in [("library", "home"), ("youtube", "feed")] {
                show_page(&window, view, page);
                cover(dialog);
                close(dialog);
                keys.borrow_mut().clear();
                let before = backs.get();
                press_key(&window, Key::Backspace);
                assert_eq!(backs.get(), before + 1, "{view}: {dialog}");
                press_key(&window, Key::Return);
                assert!(keys.borrow().is_empty(), "{dialog}: {:?}", keys.borrow());
                press_key(&window, "f");
                assert_eq!(*keys.borrow(), ["f"], "{view}: {dialog}");
                keys.borrow_mut().clear();
            }

            // Tabbed out of the field: it hasn't it back, and "q" is the
            // window's again.
            show_page(&window, "library", "search");
            library.set_search_text(SharedString::new());
            press_key(&window, Key::Tab);
            cover(dialog);
            close(dialog);
            press_key(&window, "q");
            assert_eq!(library.get_search_text(), "", "tabbed out: {dialog}");
            assert_eq!(*keys.borrow(), ["q"], "tabbed out: {dialog}");
            keys.borrow_mut().clear();

            show_page(&window, "youtube", "search");
            youtube.set_search_text(SharedString::new());
            press_key(&window, Key::Tab);
            cover(dialog);
            close(dialog);
            press_key(&window, "q");
            assert_eq!(youtube.get_search_text(), "", "tabbed out: {dialog}");
            assert_eq!(*keys.borrow(), ["q"], "tabbed out: {dialog}");
            keys.borrow_mut().clear();
        }

        // Signing in, a step's field has it back.
        let signed = Rc::new(RefCell::new(String::new()));
        let seen = signed.clone();
        library.on_connect(move |text| *seen.borrow_mut() = text.to_string());
        library.set_sign_in(crate::LibrarySignIn {
            step: "address".into(),
            ..Default::default()
        });
        show_page(&window, "library", "sign-in");
        press_key(&window, "a");
        cover("shortcuts");
        press_key(&window, Key::Escape);
        press_key(&window, "b");
        press_key(&window, Key::Return);
        assert_eq!(*signed.borrow(), "ab");
    }

    /// A dialog keeps the keyboard while it is open: a choice from a submenu
    /// that opens one doesn't leave it dead, and nothing takes the keyboard
    /// from one through keep_keyboard.
    #[test]
    fn a_dialog_opened_from_a_submenu_has_the_keyboard() {
        use slint::platform::Key;
        let window = window_for_keys();
        let weak = window.as_weak();
        window.global::<Actions>().on_patina(move |name| {
            if name == "open-url" {
                weak.unwrap().set_dialog("open-url".into());
            }
        });
        show_page(&window, "youtube", "feed");
        window.invoke_show_menu_at(10.0, 10.0);
        press_key(&window, Key::DownArrow);
        press_key(&window, Key::RightArrow);
        // File: Open, then Open URL.
        press_key(&window, Key::DownArrow);
        press_key(&window, Key::DownArrow);
        press_key(&window, Key::Return);
        assert_eq!(window.get_dialog(), "open-url");
        press_key(&window, "a");
        keep_keyboard(&window, true);
        press_key(&window, "b");
        assert_eq!(window.get_dialog_text(), "ab");
        press_key(&window, Key::Escape);
        assert_eq!(window.get_dialog(), "");
    }

    /// Opens a dialog with a field, and types into it.
    fn open_a_prompt(window: &PlayerWindow) {
        window.set_dialog("open-url".into());
        window.set_dialog_text(SharedString::new());
        i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
        press_key(window, "a");
    }

    /// What arrives under a dialog leaves it the keyboard: the dialog goes on
    /// being typed in and Escape still closes it, with nothing reaching the
    /// window's shortcuts behind it. Once it has closed, what arrived has the
    /// keyboard: a field, or else the view, where Backspace goes back.
    #[test]
    fn a_dialog_keeps_the_keyboard_from_what_arrives_under_it() {
        use slint::platform::Key;
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let library = window.global::<Library>();
        let youtube = window.global::<YouTube>();
        let backs = Rc::new(Cell::new(0));
        let counted = backs.clone();
        library.on_back(move || counted.set(counted.get() + 1));
        library.set_can_go_back(true);
        let counted = backs.clone();
        youtube.on_back(move || counted.set(counted.get() + 1));
        let sent = Rc::new(RefCell::new(String::new()));
        let seen = sent.clone();
        library.on_connect(move |text| *seen.borrow_mut() = text.to_string());
        let seen = sent.clone();
        library.on_pick_user(move |text| *seen.borrow_mut() = text.to_string());
        let seen = sent.clone();
        library.on_sign_in_with_password(move |_, text| *seen.borrow_mut() = text.to_string());
        let step = |step: &str, working: bool, message: &str| {
            library.set_sign_in(crate::LibrarySignIn {
                step: step.into(),
                working,
                message: message.into(),
                ..Default::default()
            });
        };
        // Types on in the dialog with `arrived` come, and closes it.
        let check_and_close = |what: &str| {
            i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated();
            press_key(&window, "b");
            assert_eq!(window.get_dialog_text(), "ab", "{what}");
            press_key(&window, "q");
            assert_eq!(window.get_dialog_text(), "abq", "{what}");
            press_key(&window, Key::Escape);
            assert_eq!(window.get_dialog(), "", "{what}");
            assert!(keys.borrow().is_empty(), "{what}: {:?}", keys.borrow());
        };
        // Pages of a view, none with a field.
        for (view, page) in [
            ("library", "home"),
            ("library", "grid"),
            ("library", "detail"),
            ("youtube", "feed"),
            ("youtube", "saved"),
            ("youtube", "channel"),
        ] {
            let what = format!("{view} {page}");
            show_page(
                &window,
                view,
                if view == "library" { "search" } else { "feed" },
            );
            open_a_prompt(&window);
            if view == "library" {
                library.set_page(page.into());
            } else {
                youtube.set_page(page.into());
            }
            check_and_close(&what);
            let before = backs.get();
            press_key(&window, Key::Backspace);
            assert_eq!(backs.get(), before + 1, "the view hasn't it: {what}");
        }
        // Each view as it comes, under the dialog.
        for (view, page) in [("library", "home"), ("youtube", "feed")] {
            let what = format!("{view} made");
            show_page(&window, "welcome", "");
            open_a_prompt(&window);
            show_page(&window, view, page);
            check_and_close(&what);
            let before = backs.get();
            press_key(&window, Key::Backspace);
            assert_eq!(backs.get(), before + 1, "the view hasn't it: {what}");
        }
        // An error in the library's place.
        show_page(&window, "library", "home");
        open_a_prompt(&window);
        library.set_error("It went wrong".into());
        check_and_close("library failed");
        library.set_error(SharedString::new());

        // A field, which has the keyboard once the dialog closes.
        show_page(&window, "library", "home");
        library.set_search_text(SharedString::new());
        open_a_prompt(&window);
        library.set_page("search".into());
        check_and_close("library search");
        press_key(&window, "q");
        assert_eq!(library.get_search_text(), "q", "library search");

        show_page(&window, "youtube", "feed");
        youtube.set_search_text(SharedString::new());
        open_a_prompt(&window);
        youtube.set_page("search".into());
        check_and_close("youtube search");
        press_key(&window, "q");
        assert_eq!(youtube.get_search_text(), "q", "youtube search");

        show_page(&window, "youtube", "feed");
        youtube.set_channel_text(SharedString::new());
        youtube.set_wants_field(true);
        open_a_prompt(&window);
        youtube.set_page("channels".into());
        check_and_close("channels");
        press_key(&window, "q");
        assert_eq!(youtube.get_channel_text(), "q", "channels");

        // Signing in, each step with a field as it comes.
        for name in ["address", "users", "password"] {
            step("address", true, "");
            show_page(&window, "library", "sign-in");
            open_a_prompt(&window);
            step(name, false, "");
            check_and_close(name);
            press_key(&window, "q");
            press_key(&window, Key::Return);
            assert_eq!(*sent.borrow(), "q", "{name}");
            sent.borrow_mut().clear();
        }
        // And what a step does as an answer comes: signing in ends, or a
        // password is refused.
        for (name, message) in [("address", ""), ("password", ""), ("password", "No")] {
            let what = format!("{name} answered: {message}");
            step(name, false, "");
            show_page(&window, "library", "sign-in");
            press_key(&window, Key::Tab);
            step(name, true, "");
            open_a_prompt(&window);
            step(name, false, message);
            check_and_close(&what);
            press_key(&window, "q");
            press_key(&window, Key::Return);
            assert_eq!(*sent.borrow(), "q", "{what}");
            sent.borrow_mut().clear();
        }
    }

    /// A field disabled while its page works ignores keys, which then went on
    /// to the window's shortcuts, "q" quitting Patina, and a dialog closed over
    /// it left it without the keyboard for good. What is typed stops at the view
    /// until the field can take it, and Backspace doesn't go back.
    #[test]
    fn a_field_has_the_keyboard_back_after_waiting() {
        use slint::platform::Key;
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let library = window.global::<Library>();
        let youtube = window.global::<YouTube>();
        let backs = Rc::new(Cell::new(0));
        let counted = backs.clone();
        youtube.on_back(move || counted.set(counted.get() + 1));
        let weak = window.as_weak();
        youtube.on_add_channel(move |_| weak.unwrap().global::<YouTube>().set_adding(true));
        let settle = || {
            i_slint_core::window::WindowInner::from_pub(window.window()).ensure_tree_instantiated()
        };
        let start = || {
            youtube.set_adding(false);
            youtube.set_channel_text(SharedString::new());
            youtube.set_wants_field(true);
            // The page is made again, and takes the keyboard as it comes.
            show_page(&window, "welcome", "");
            show_page(&window, "youtube", "channels");
            press_key(&window, "a");
            press_key(&window, Key::Return);
            assert!(youtube.get_adding(), "the channel wasn't added");
        };
        let typed_stops = |what: &str| {
            press_key(&window, "q");
            press_key(&window, Key::Backspace);
            press_key(&window, " ");
            press_key(&window, Key::Return);
            assert!(keys.borrow().is_empty(), "{what}: {:?}", keys.borrow());
            assert_eq!(backs.get(), 0, "{what}");
            assert_eq!(youtube.get_channel_text(), "a", "{what}");
        };

        // The keys while adding, and the field's afterwards. A modifier's still
        // reach the window.
        start();
        typed_stops("adding");
        assert!(press_ctrl_q(&window, &keys), "Ctrl+Q while adding");
        youtube.set_adding(false);
        settle();
        press_key(&window, "b");
        assert_eq!(youtube.get_channel_text(), "ab", "added");

        // A dialog closed while adding, then the add ending.
        start();
        for dialog in ["shortcuts", "open-url"] {
            window.set_dialog(dialog.into());
            settle();
            press_key(&window, Key::Escape);
            assert_eq!(window.get_dialog(), "", "{dialog}");
            typed_stops("a dialog closed while adding");
        }
        youtube.set_adding(false);
        settle();
        press_key(&window, "b");
        assert_eq!(youtube.get_channel_text(), "ab", "closed while adding");

        // The add ending under a dialog, which keeps the keyboard until it closes.
        start();
        open_a_prompt(&window);
        youtube.set_adding(false);
        settle();
        press_key(&window, "b");
        assert_eq!(window.get_dialog_text(), "ab", "ended under a dialog");
        press_key(&window, Key::Escape);
        press_key(&window, "b");
        assert_eq!(youtube.get_channel_text(), "ab", "ended under a dialog");
        assert!(keys.borrow().is_empty(), "{:?}", keys.borrow());

        // Moved on from the field: the window's keys work, and the add's end
        // doesn't bring the keyboard back.
        start();
        press_key(&window, Key::Tab);
        press_key(&window, "q");
        assert_eq!(*keys.borrow(), ["q"], "tabbed out");
        keys.borrow_mut().clear();
        youtube.set_adding(false);
        settle();
        press_key(&window, "q");
        assert_eq!(*keys.borrow(), ["q"], "tabbed out, added");
        keys.borrow_mut().clear();
        assert_eq!(youtube.get_channel_text(), "a", "tabbed out, added");

        // Another page: an add going on behind it takes nothing from it.
        start();
        youtube.set_page("feed".into());
        settle();
        press_key(&window, "q");
        assert_eq!(*keys.borrow(), ["q"], "another page");
        keys.borrow_mut().clear();
        // Nor from another page's field, which passes on what it doesn't take.
        youtube.set_page("search".into());
        settle();
        press_key(&window, Key::F1);
        assert_eq!(keys.borrow().len(), 1, "another page's field");
        keys.borrow_mut().clear();
        youtube.set_adding(false);

        // Signing in: a dialog closed while a step's field waits, then the
        // answer leaving the step as it was.
        let sent = Rc::new(RefCell::new(String::new()));
        let seen = sent.clone();
        library.on_connect(move |text| *seen.borrow_mut() = text.to_string());
        let seen = sent.clone();
        library.on_pick_user(move |text| *seen.borrow_mut() = text.to_string());
        let seen = sent.clone();
        library.on_sign_in_with_password(move |_, text| *seen.borrow_mut() = text.to_string());
        let cancelled = Rc::new(Cell::new(false));
        let seen = cancelled.clone();
        library.on_cancel_sign_in(move || seen.set(true));
        // Back goes a step back, stopping the one working.
        let gone_back = Rc::new(Cell::new(false));
        let seen = gone_back.clone();
        library.on_back(move || seen.set(true));
        library.set_can_go_back(true);
        for name in ["address", "users", "password"] {
            let step = |working: bool| {
                library.set_sign_in(crate::LibrarySignIn {
                    step: name.into(),
                    working,
                    ..Default::default()
                });
            };
            step(false);
            show_page(&window, "library", "sign-in");
            press_key(&window, "a");
            step(true);
            settle();
            window.set_dialog("shortcuts".into());
            settle();
            press_key(&window, Key::Escape);
            assert_eq!(window.get_dialog(), "", "{name}");
            // The keyboard stays off the buttons, or Enter would cancel.
            press_key(&window, "q");
            press_key(&window, Key::Backspace);
            press_key(&window, Key::Return);
            assert!(!cancelled.get(), "{name}");
            assert!(!gone_back.get(), "{name}");
            assert!(keys.borrow().is_empty(), "{name}: {:?}", keys.borrow());
            step(false);
            settle();
            press_key(&window, "b");
            press_key(&window, Key::Return);
            assert_eq!(*sent.borrow(), "ab", "{name}");
            sent.borrow_mut().clear();
        }
    }

    /// A chip that loads the page again keeps the keyboard. The view used to
    /// take it from what had it on each load, so Space only pressed the chip
    /// once and the next one went elsewhere.
    #[test]
    fn a_chip_keeps_the_keyboard_as_it_loads_the_page_again() {
        use slint::platform::Key;
        let window = window_for_keys();
        let keys = keys_reaching_the_window(&window);
        let library = window.global::<Library>();
        let youtube = window.global::<YouTube>();

        let toggles = Rc::new(Cell::new(0));
        let counted = toggles.clone();
        let weak = window.as_weak();
        // Fewer lines, or more made again.
        youtube.on_set_shorts(move |show| {
            let window = weak.unwrap();
            let youtube = window.global::<YouTube>();
            counted.set(counted.get() + 1);
            youtube.set_show_shorts(show);
            set_youtube_lines(&youtube, youtube_lines(if show { 40 } else { 2 }));
            youtube.set_loads(youtube.get_loads() + 1);
        });
        let counted = toggles.clone();
        let weak = window.as_weak();
        library.on_filter(move |_, favorites, _| {
            let window = weak.unwrap();
            let library = window.global::<Library>();
            counted.set(counted.get() + 1);
            library.set_favorites_only(favorites);
            library.set_rows(library_rows(if favorites { 2 } else { 40 }));
            library.set_loads(library.get_loads() + 1);
        });
        // Over a page's cards and the bar, Space may press other things; they
        // do nothing here.
        let tab_to_the_chip = |what: &str| {
            let before = toggles.get();
            for _ in 0..24 {
                press_key(&window, Key::Tab);
                press_key(&window, " ");
                if toggles.get() > before {
                    return;
                }
            }
            panic!("no chip took the focus: {what}");
        };
        for (view, page) in [
            ("youtube", "search"),
            ("youtube", "feed"),
            ("library", "grid"),
        ] {
            let what = format!("{view} {page}");
            show_page(&window, view, page);
            tab_to_the_chip(&what);
            for press in 1..=3 {
                let before = toggles.get();
                press_key(&window, " ");
                assert_eq!(toggles.get(), before + 1, "press {press}: {what}");
            }
            assert!(keys.borrow().is_empty(), "{what}: {:?}", keys.borrow());
            // Search's field wasn't given the Space.
            assert_eq!(youtube.get_search_text(), "", "{what}");
        }
    }

    /// Escape closes Keyboard Shortcuts and About, as it does the prompt and
    /// confirm dialogs, in each of the window's views.
    #[test]
    fn escape_closes_the_shortcuts_and_about_dialogs() {
        use slint::platform::Key;
        let window = window_for_keys();
        keys_reaching_the_window(&window);
        for (view, page) in [
            ("welcome", ""),
            ("player", ""),
            ("library", "home"),
            ("youtube", "feed"),
        ] {
            show_page(&window, view, page);
            for dialog in ["shortcuts", "about"] {
                window.set_dialog(dialog.into());
                press_key(&window, Key::Tab);
                press_key(&window, Key::Escape);
                assert_eq!(window.get_dialog(), "", "{dialog} over {view}");
            }
        }
    }

    /// Why Clear stops: mpv's playlist-clear keeps the entry playing.
    #[test]
    fn stopping_empties_a_playlist_that_clearing_leaves_one_in() {
        use crate::mpv::testing::{headless, wait_for};
        let Some(mpv) = headless() else { return };
        mpv.command(&["loadfile", "av://lavfi:sine"]).unwrap();
        wait_for(&mpv, |event| matches!(event, Event::FileLoaded));
        mpv.command(&["playlist-clear"]).unwrap();
        assert_eq!(
            mpv.get_property("playlist-count").unwrap().as_i64(),
            Some(1)
        );
        mpv.command(&["stop"]).unwrap();
        wait_for(&mpv, |event| matches!(event, Event::EndFile { .. }));
        assert_eq!(
            mpv.get_property("playlist-count").unwrap().as_i64(),
            Some(0)
        );
    }

    /// The load hook has a YouTube video's streams fetched in parts, for that
    /// file only, keeping the user's own stream options and their part size.
    #[test]
    fn a_youtube_video_is_streamed_in_parts() {
        use crate::mpv::testing::{headless, wait_for};
        let Some(mpv) = headless() else { return };
        mpv.hook_add(1, "on_load", 0).unwrap();
        let size = playing::REQUEST_SIZE;
        for (own, during) in [
            ("", vec![("request_size", size)]),
            (
                "reconnect=1",
                vec![("reconnect", "1"), ("request_size", size)],
            ),
            ("request_size=1048576", vec![("request_size", "1048576")]),
        ] {
            mpv.set_property("stream-lavf-o", own).unwrap();
            let before = playback::key_values(&mpv, "stream-lavf-o");
            mpv.command(&["loadfile", "av://lavfi:sine"]).unwrap();
            let Event::Hook { id, .. } =
                wait_for(&mpv, |event| matches!(event, Event::Hook { .. }))
            else {
                unreachable!()
            };
            stream_in_parts(&mpv);
            mpv.hook_continue(id).unwrap();
            wait_for(&mpv, |event| matches!(event, Event::FileLoaded));
            let during: Vec<(String, String)> = during
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            assert_eq!(playback::key_values(&mpv, "stream-lavf-o"), during, "{own}");
            mpv.command(&["stop"]).unwrap();
            wait_for(&mpv, |event| matches!(event, Event::EndFile { .. }));
            assert_eq!(playback::key_values(&mpv, "stream-lavf-o"), before, "{own}");
        }
    }

    /// The playlist and the entry playing after `steps`, as mpv makes
    /// them: `insert-at` past the end appends.
    fn played(
        mut playlist: Vec<String>,
        mut current: Option<usize>,
        sources: &[&str],
        steps: &[(usize, &str, Option<usize>)],
    ) -> (Vec<String>, Option<usize>) {
        for &(index, mode, place) in steps {
            let source = sources[index].to_owned();
            match (mode, place) {
                ("replace", _) => {
                    playlist = vec![source];
                    current = Some(0);
                }
                ("insert-at", Some(at)) if at <= playlist.len() => {
                    playlist.insert(at, source);
                    current = current.map(|current| current + usize::from(at <= current));
                }
                ("append", _) => playlist.push(source),
                _ => {
                    playlist.push(source);
                    current = current.or(Some(playlist.len() - 1));
                }
            }
        }
        (playlist, current)
    }

    #[test]
    fn sources_go_where_they_play_in_the_playlist() {
        let songs = ["1", "2", "3", "4", "5"];
        let all: Vec<String> = songs.iter().map(|song| song.to_string()).collect();
        let before = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        // Played from the third song: all of them, the third playing,
        // and it the first mpv is given.
        let steps = load_steps(5, Placement::InOrder(2));
        assert_eq!(steps[0], (2, "replace", None));
        assert_eq!(
            played(before.clone(), Some(1), &songs, &steps),
            (all.clone(), Some(2))
        );
        assert_eq!(
            played(
                before.clone(),
                Some(1),
                &songs,
                &load_steps(5, Placement::Replace)
            ),
            (all.clone(), Some(0))
        );
        assert_eq!(
            played(
                before.clone(),
                Some(1),
                &songs,
                &load_steps(5, Placement::InOrder(4))
            ),
            (all.clone(), Some(4))
        );
        // Past the end, the last.
        assert_eq!(
            load_steps(5, Placement::InOrder(9))[0],
            (4, "replace", None)
        );
        assert_eq!(load_steps(0, Placement::Replace), []);
        // To be shuffled: in their order after the playlist is cleared,
        // none of them playing until mpv has shuffled them.
        assert_eq!(
            played(
                Vec::new(),
                None,
                &songs,
                &load_steps(5, Placement::Shuffled)
            ),
            (all.clone(), None)
        );
        // Added to the queue: at the end, after what is there.
        let (playlist, current) = played(
            before.clone(),
            Some(1),
            &songs,
            &load_steps(5, Placement::Append),
        );
        assert_eq!(playlist[..3], before[..]);
        assert_eq!(playlist[3..], all[..]);
        assert_eq!(current, Some(1));
        // Play Next: right after the entry playing, in their order.
        let (playlist, current) = played(before.clone(), Some(1), &songs[..2], &queue_steps(2, 1));
        assert_eq!(playlist, ["a", "b", "1", "2", "c"]);
        assert_eq!(current, Some(1));
        let (playlist, _) = played(before.clone(), Some(2), &songs[..2], &queue_steps(2, 2));
        assert_eq!(playlist, ["a", "b", "c", "1", "2"]);
    }

    #[test]
    fn a_window_with_nothing_to_play_opens_what_is_queued() {
        assert_eq!(queueing(true, true, None), Queueing::Open);
        assert_eq!(queueing(true, false, None), Queueing::Open);
        // A playlist that ended keeps no entry playing, but mpv may still
        // say where it was.
        assert_eq!(queueing(true, true, Some(3)), Queueing::Open);
        assert_eq!(queueing(false, true, Some(3)), Queueing::After(3));
        assert_eq!(queueing(false, false, Some(3)), Queueing::End);
        // Opening, before mpv says what plays: after what is on its way.
        assert_eq!(queueing(false, true, None), Queueing::End);
    }

    /// Saved, copied or played elsewhere, an entry opens as the user's own:
    /// what a playlist from the network named goes only if mpv would open it
    /// from there, and a link's entry that goes stays a link's.
    #[test]
    fn only_entries_that_may_reopen_are_saved_or_copied() {
        let entry = |filename: &str, playlist: &str| PlaylistEntry {
            filename: filename.into(),
            playlist: playlist.into(),
            from_network: util::is_remote(playlist),
            ..Default::default()
        };
        let links = crate::scheme::LinkSources::default();
        crate::scheme::note_link_sources(&links, &["https://a/link.m3u".into()]);
        let entries = [
            entry("/home/a.mkv", ""),
            entry("/home/b.mkv", "/home/list.m3u"),
            entry("/home/c.mkv", "https://a/list.m3u"),
            entry(r"\\evil\share\d.mkv", "https://a/list.m3u"),
            entry("https://a/e.mp4", "https://a/list.m3u"),
            entry("https://a/f.m3u", "https://a/link.m3u"),
            entry("udp://@239.0.0.1:1234", "https://a/link.m3u"),
        ];
        let kept: Vec<&str> = reopenable_entries(&entries, &links)
            .into_iter()
            .map(|entry| entry.filename.as_str())
            .collect();
        assert_eq!(
            kept,
            [
                "/home/a.mkv",
                "/home/b.mkv",
                "https://a/e.mp4",
                "https://a/f.m3u"
            ]
        );
        assert!(crate::scheme::from_link(&links, "https://a/f.m3u"));
        assert!(!crate::scheme::from_link(&links, "https://a/e.mp4"));
    }

    #[test]
    fn natural_order_sorts_episode_numbers() {
        let mut names = vec!["ep10.mkv", "ep2.mkv", "Ep1.mkv", "ep02b.mkv"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["Ep1.mkv", "ep2.mkv", "ep02b.mkv", "ep10.mkv"]);
    }

    #[test]
    fn subtitle_files_are_recognized_by_extension() {
        assert!(is_subtitle("/a/b.SRT"));
        assert!(is_subtitle("movie.en.ass"));
        assert!(!is_subtitle("movie.mkv"));
    }

    #[test]
    fn network_playlist_entries_are_not_local_and_copy_skips_newlines() {
        let mut state = PlaybackState {
            playlist_pos: 0,
            playlist: vec![PlaylistEntry {
                filename: r"\\evil\share\a.mkv".into(),
                title: String::new(),
                current: true,
                id: 1,
                playlist: "https://a/list.m3u".into(),
                from_network: true,
            }],
            ..Default::default()
        };
        assert_eq!(current_local_path(&state), None);
        state.playlist[0].from_network = false;
        state.playlist[0].filename = "/home/video.mkv".into();
        assert_eq!(
            current_local_path(&state).as_deref(),
            Some("/home/video.mkv")
        );

        let copied = format_copied_playlist(&[
            "https://a/1.mp4".into(),
            "https://a/2.mp4\n/etc/passwd".into(),
            "https://a/3.mp4\r/etc/shadow".into(),
            "/home/ok.mkv".into(),
        ]);
        assert_eq!(copied, "https://a/1.mp4\n/home/ok.mkv");
    }
}
