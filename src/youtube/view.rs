//! The YouTube section in one window: which page shows, and what fills it. The
//! lists and the feed are the app's (`session.rs`), so that saving a video in
//! one window shows in another; this only draws them, in the YouTube global.
//!
//! Saved things show at once and nothing waits on the network. What comes later
//! (an update's videos, a title for a saved video) changes the lines in place,
//! so that a list being read doesn't jump.

use super::feed::ChannelState;
use super::lines::{PageLines, place_lines};
use super::playing;
use super::session::{Change, ExportFile, ImportReport, ListKind, Listener, Session, ToolState};
use super::store::Channel;
use super::ytdlp::SearchResults;
use super::{Cancel, ChannelId, ChannelInfo, Error, Failure, Live, Video, VideoId};
use crate::app::App;
use crate::jellyfin::images::Generation;
use crate::settings::Preferences;
use crate::window::PlayerController;
use crate::{PlayerWindow, YouTube, YouTubeCard, YouTubeChannel, YouTubeLine, YouTubeSight};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::{Rc, Weak};
use std::time::Duration;

/// A line's images stay this many screens from those in sight: a decoded image
/// for each of thousands of videos would run to gigabytes.
const IMAGE_SCREENS: usize = 2;
/// `mqdefault` is this wide, so a card this wide at most shows it sharply.
const SMALL_PIXELS: u32 = 320;
/// Past this a card looks soft on the small picture, and has `hq720` too.
const LARGE_FROM_PIXELS: u32 = 400;
/// `hq720` is this wide.
const LARGE_PIXELS: u32 = 1280;
/// The large picture is decoded in widths of this step, since each width asked
/// for is another image in memory, and a window being resized goes through many.
const LARGE_STEP_PIXELS: u32 = 160;
/// A channel's picture, at the largest it shows.
const AVATAR_WIDTH: f32 = 48.0;
/// An update's answers come one per channel, and change the feed at most this
/// often.
const UPDATE_EVERY: Duration = Duration::from_millis(500);
/// How long a message over the section stays up.
const NOTICE_SECONDS: f32 = 4.0;
/// The channels a search shows above its videos: it can name many, most of them
/// near misses, and the videos are what was looked for.
const SEARCH_CHANNELS: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Page {
    Feed,
    Search,
    Saved,
    Channels,
    History,
    Channel(ChannelId),
}

impl Page {
    fn name(&self) -> &'static str {
        match self {
            Self::Feed => "feed",
            Self::Search => "search",
            Self::Saved => "saved",
            Self::Channels => "channels",
            Self::History => "history",
            Self::Channel(_) => "channel",
        }
    }
}

/// The pages Back goes through, each with how far it was scrolled. The bar's
/// pages have Feed under them, whose Back leaves the section.
struct Pages(Vec<(Page, f32)>);

impl Default for Pages {
    fn default() -> Self {
        Self(vec![(Page::Feed, 0.0)])
    }
}

impl Pages {
    fn top(&self) -> Page {
        self.0.last().map_or(Page::Feed, |(page, _)| page.clone())
    }

    fn at_root(&self) -> bool {
        self.0.len() <= 1
    }

    /// The bar's entry that shows as current: a channel's page keeps the one
    /// it was reached from.
    fn nav_current(&self) -> &'static str {
        self.0
            .iter()
            .rev()
            .find(|(page, _)| !matches!(page, Page::Channel(_)))
            .map_or("feed", |(page, _)| page.name())
    }

    /// A page of the bar, keeping how far Feed was scrolled.
    fn go_to(&mut self, page: Page, scroll: f32) {
        if let Some(top) = self.0.last_mut() {
            top.1 = scroll;
        }
        self.0.truncate(1);
        if page != Page::Feed {
            self.0.push((page, 0.0));
        }
    }

    fn push(&mut self, page: Page, scroll: f32) {
        if let Some(top) = self.0.last_mut() {
            top.1 = scroll;
        }
        self.0.push((page, 0.0));
    }

    /// Goes back a page, and gives how far it was scrolled. None at the first.
    fn pop(&mut self) -> Option<f32> {
        if self.at_root() {
            return None;
        }
        self.0.pop();
        self.0.last().map(|(_, scroll)| *scroll)
    }
}

#[derive(Default)]
struct SearchState {
    /// What the results are for.
    query: String,
    results: Option<SearchResults>,
    error: Option<String>,
    working: Option<Cancel>,
}

struct ChannelPage {
    info: ChannelInfo,
    videos: Vec<Video>,
    error: Option<String>,
    working: Option<Cancel>,
    serial: u64,
}

/// What of a page's list is in sight, in logical pixels from its top, and how
/// tall each kind of line is there (`YouTubeSight`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Sight {
    top: f32,
    bottom: f32,
    videos: f32,
    heading: f32,
    channel: f32,
}

impl Sight {
    fn of(sight: &YouTubeSight) -> Self {
        Self {
            top: sight.top,
            bottom: sight.bottom,
            videos: sight.videos,
            heading: sight.heading,
            channel: sight.channel,
        }
    }

    /// How tall a line of this kind is, as the view draws it.
    fn height(&self, kind: &str) -> f32 {
        match kind {
            "heading" => self.heading,
            "channel" => self.channel,
            _ => self.videos,
        }
    }

    /// The first and last of these lines in sight, going by their heights.
    /// Lines of videos, headings and channels differ, the last by three
    /// times, so a count of lines can't be had from a distance alone.
    fn lines<'a>(&self, kinds: impl Iterator<Item = &'a str>) -> (usize, usize) {
        if self.bottom <= self.top {
            return (0, 0);
        }
        let (mut first, mut last, mut count) = (None, 0, 0);
        let mut y = 0.0;
        for (index, kind) in kinds.enumerate() {
            count = index + 1;
            if y >= self.bottom && first.is_some() {
                break;
            }
            let next = y + self.height(kind).max(0.0);
            if first.is_none() && next > self.top {
                first = Some(index);
            }
            if first.is_some() {
                last = index;
            }
            y = next;
        }
        // Scrolled past them all, as a list that just got shorter can be.
        let first = first.unwrap_or_else(|| count.saturating_sub(1));
        (first, last.max(first))
    }
}

/// How a list's content arrives.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fill {
    /// Another page, or the same one anew: its list starts over.
    Page,
    /// More of what shows, changing the lines in place.
    InPlace,
    /// The same videos in other lines, for another width. Its list stays, and
    /// its cards go.
    Lines,
}

pub struct YouTubeController {
    session: Rc<Session>,
    window: PlayerWindow,
    player: Weak<PlayerController>,
    prefs: Box<dyn Fn() -> Rc<Preferences>>,
    this: Weak<YouTubeController>,
    pages: RefCell<Pages>,
    columns: Cell<usize>,
    /// How wide the large picture is decoded, in pixels: 0 while cards are small
    /// enough for the small one. It only grows, as nothing is gained by asking
    /// for smaller ones again.
    large: Cell<u32>,
    /// The page's lines, and those of them the view makes.
    lines: Rc<PageLines>,
    /// What of the list is in sight, as the view last said.
    sight: Cell<Sight>,
    /// The lines that have their pictures, as `update_images` last worked
    /// them out. A picture asked for while its line was near can arrive
    /// after a scroll has taken it far away; it is dropped then, as the line
    /// would only hold it until the next scroll.
    pictured: RefCell<std::ops::Range<usize>>,
    /// Where each video and channel on the page is: `(line, column)`.
    places: RefCell<HashMap<String, (usize, usize)>>,
    /// Pictures asked for since the page showed, or since they last went.
    asked: RefCell<HashSet<String>>,
    /// Channels' pictures on the page, by channel.
    avatars: RefCell<HashMap<String, String>>,
    /// Every video on the page, by id: what saving or downloading one needs.
    videos: RefCell<HashMap<String, Video>>,
    /// Channels known from the page, which subscribing to one needs.
    known: RefCell<HashMap<String, ChannelInfo>>,
    generation: Generation,
    search: RefCell<SearchState>,
    channel: RefCell<Option<ChannelPage>>,
    channel_serial: Cell<u64>,
    adding: RefCell<Option<Cancel>>,
    tool: RefCell<Option<ToolState>>,
    /// Counts the times the section asked about its yt-dlp (`ask_tool`), so
    /// that an answer about a copy no longer chosen, as the package's slower
    /// one can give after the user's that replaced it, is dropped.
    tool_asked: Cell<u64>,
    /// Things to tell the user: how an import went, a list that can't be read.
    notes: RefCell<Vec<String>>,
    update_timer: Timer,
}

/// "3 hours ago". `seconds` is how long ago.
fn ago(seconds: i64) -> String {
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    const MONTH: i64 = 30 * DAY;
    const YEAR: i64 = 365 * DAY;
    let count = |number: i64, unit: &str| {
        if number == 1 {
            format!("1 {unit} ago")
        } else {
            format!("{number} {unit}s ago")
        }
    };
    if seconds < MINUTE {
        "just now".to_owned()
    } else if seconds < HOUR {
        count(seconds / MINUTE, "minute")
    } else if seconds < DAY {
        count(seconds / HOUR, "hour")
    } else if seconds < MONTH {
        count(seconds / DAY, "day")
    } else if seconds < YEAR {
        count(seconds / MONTH, "month")
    } else {
        count(seconds / YEAR, "year")
    }
}

/// When a video came out. An approximate date is only ever a day's, so it says
/// no more than that.
fn published(video: &Video, now: i64) -> Option<String> {
    let published = video.published?;
    let since = now - published.at;
    Some(if !published.exact && since < 24 * 3600 {
        "today".to_owned()
    } else {
        ago(since)
    })
}

/// "1.2M", "12K", "950".
fn short_count(count: u64) -> String {
    let scaled = |value: f64, unit: &str| {
        if value < 10.0 {
            format!("{:.1}", (value * 10.0).floor() / 10.0)
                .trim_end_matches(".0")
                .to_owned()
                + unit
        } else {
            format!("{}{unit}", value.floor())
        }
    };
    if count < 1_000 {
        count.to_string()
    } else if count < 1_000_000 {
        scaled(count as f64 / 1e3, "K")
    } else if count < 1_000_000_000 {
        scaled(count as f64 / 1e6, "M")
    } else {
        scaled(count as f64 / 1e9, "B")
    }
}

/// "12:34" or "1:02:03".
fn duration_text(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

fn import_note(report: &ImportReport) -> String {
    let list = match report.kind {
        ListKind::Subscriptions => "Channels",
        ListKind::WatchLater => "Watch Later",
    };
    let mut note = format!(
        "{list} imported: {} added, {} already there, {} skipped.",
        report.added, report.present, report.skipped
    );
    if report.kind == ListKind::WatchLater && report.added > 0 {
        note.push_str(" Google's file has no titles, so they are being fetched, slowly.");
    }
    note
}

/// One of the failures, and how many channels it stopped: the most common, or
/// the first of those.
fn worst_failure(failures: impl Iterator<Item = Failure>) -> Option<(Failure, usize)> {
    let mut counts: Vec<(Failure, usize)> = Vec::new();
    for failure in failures {
        match counts.iter_mut().find(|(kind, _)| *kind == failure) {
            Some((_, count)) => *count += 1,
            None => counts.push((failure, 1)),
        }
    }
    let most = counts.iter().map(|(_, count)| *count).max()?;
    counts.into_iter().find(|(_, count)| *count == most)
}

impl YouTubeController {
    pub fn new(
        session: &Rc<Session>,
        window: &PlayerWindow,
        player: Weak<PlayerController>,
        prefs: Box<dyn Fn() -> Rc<Preferences>>,
    ) -> Rc<Self> {
        let controller = Rc::new_cyclic(|this| Self {
            session: session.clone(),
            window: window.clone_strong(),
            player,
            prefs,
            this: this.clone(),
            pages: RefCell::new(Pages::default()),
            columns: Cell::new(1),
            large: Cell::new(0),
            lines: PageLines::new(),
            sight: Cell::new(Sight::default()),
            pictured: RefCell::new(0..0),
            places: RefCell::new(HashMap::new()),
            asked: RefCell::new(HashSet::new()),
            avatars: RefCell::new(HashMap::new()),
            videos: RefCell::new(HashMap::new()),
            known: RefCell::new(HashMap::new()),
            generation: Generation::default(),
            search: RefCell::new(SearchState::default()),
            channel: RefCell::new(None),
            channel_serial: Cell::new(0),
            adding: RefCell::new(None),
            tool: RefCell::new(None),
            tool_asked: Cell::new(0),
            notes: RefCell::new(Vec::new()),
            update_timer: Timer::default(),
        });
        controller.global().set_lines(controller.lines.all());
        controller.global().set_near_lines(controller.lines.near());
        controller.wire();
        let listener: Weak<dyn Listener> = Rc::downgrade(&controller) as Weak<dyn Listener>;
        session.add_listener(listener);
        controller
    }

    fn global(&self) -> YouTube<'_> {
        self.window.global::<YouTube>()
    }

    fn wire(&self) {
        let youtube = self.global();
        macro_rules! on {
            ($method:ident, |$this:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = self.this.clone();
                youtube.$method(move |$($arg),*| {
                    if let Some($this) = weak.upgrade() {
                        $body
                    }
                });
            }};
        }
        on!(on_layout, |this, columns, width| this
            .layout(usize::try_from(columns).unwrap_or(1), width));
        on!(on_lines_shown, |this, sight| this
            .lines_shown(Sight::of(&sight)));
        on!(on_navigate, |this, id| this.navigate(&id));
        on!(on_back, |this| this.back());
        on!(on_play, |this, id| this.play(&id));
        on!(on_play_from, |this, id| this.play_from(&id));
        on!(on_play_all, |this| this.play_all());
        on!(on_set_saved, |this, id, saved| this.set_saved(&id, saved));
        on!(on_download, |this, id| this.download(&id));
        on!(on_remove_download, |this, id| this.remove_download(&id));
        on!(on_set_watched, |this, id, watched| this
            .set_watched(&id, watched));
        on!(on_copy_link, |this, id| this.copy_link(&id));
        on!(on_clear_history, |this| this.session.clear_history());
        on!(on_open_channel, |this, id| this.open_channel(&id));
        on!(on_set_subscribed, |this, id, subscribed| this
            .set_subscribed(&id, subscribed));
        on!(on_set_shorts, |this, show| this
            .session
            .set_show_shorts(show));
        on!(on_refresh, |this| this.session.refresh(&(this.prefs)()));
        on!(on_search, |this, text| this.search(&text));
        on!(on_search_edited, |this, text| this.search_edited(&text));
        on!(on_add_channel, |this, text| this.add_channel(&text));
        on!(on_import, |this| this.import());
        on!(on_export, |this, list| this.export(&list));
        on!(on_retry, |this| this.retry());
        on!(on_dismiss_banner, |this| this.dismiss_banner());
    }

    fn top(&self) -> Page {
        self.pages.borrow().top()
    }

    pub fn is_shown(&self) -> bool {
        self.global().get_shown()
    }

    // Coming and going.

    /// Shows the section, from its first page, with what was saved. Whatever is
    /// due is fetched behind that.
    pub fn open(&self) {
        if self.is_shown() {
            return;
        }
        *self.pages.borrow_mut() = Pages::default();
        let youtube = self.global();
        youtube.set_scroll_offset(0.0);
        youtube.set_shown(true);
        self.session.entered();
        self.notes.borrow_mut().extend(self.session.take_notices());
        self.ask_tool();
        self.show_page();
        let prefs = (self.prefs)();
        self.session.section_opened(&prefs);
    }

    /// Back at the welcome screen, or the library this was opened over. What is
    /// on its way stops, if no other window shows the section.
    fn leave(&self) {
        self.update_timer.stop();
        self.stop_work();
        self.session.left();
        self.generation.bump();
        self.asked.borrow_mut().clear();
        self.lines.set_vec(Vec::new());
        self.global().set_shown(false);
    }

    fn cancel_channel_load(&self) {
        self.channel_serial.set(self.channel_serial.get() + 1);
        if let Some(page) = &mut *self.channel.borrow_mut()
            && let Some(cancel) = page.working.take()
        {
            cancel.cancel();
        }
    }

    fn stop_work(&self) {
        if let Some(cancel) = self.search.borrow_mut().working.take() {
            cancel.cancel();
        }
        self.cancel_channel_load();
        if let Some(cancel) = self.adding.borrow_mut().take() {
            cancel.cancel();
        }
        self.global().set_adding(false);
    }

    /// Something else is about to show in this window: the library's sign-in,
    /// or the welcome screen from the title bar's Home.
    pub fn hide(&self) {
        if self.is_shown() {
            self.leave();
        }
    }

    /// The window is closing.
    pub fn closed(&self) {
        self.update_timer.stop();
        if self.is_shown() {
            self.stop_work();
            self.session.left();
        }
    }

    /// The window is idle again after playing: what played has moved progress
    /// on, and an update may be due by now.
    pub fn shown_again(&self) {
        if !self.is_shown() {
            return;
        }
        self.fill(Fill::InPlace);
        self.ask_tool();
        let prefs = (self.prefs)();
        self.session.section_opened(&prefs);
    }

    /// The preferences now name another yt-dlp, or none: what the section says
    /// of it is out of date, and it only looks when it opens otherwise.
    pub fn tool_changed(&self) {
        if self.is_shown() {
            self.ask_tool();
        }
    }

    fn ask_tool(&self) {
        let weak = self.this.clone();
        let asked = self.tool_asked.get() + 1;
        self.tool_asked.set(asked);
        self.session.tool_state(&(self.prefs)(), move |state| {
            if let Some(this) = weak.upgrade()
                && this.tool_asked.get() == asked
            {
                *this.tool.borrow_mut() = Some(state);
                this.update_notes();
            }
        });
    }

    // Pages.

    fn navigate(&self, id: &str) {
        if matches!(self.top(), Page::Channel(_)) {
            self.cancel_channel_load();
        }
        let page = match id {
            "search" => Page::Search,
            "saved" => Page::Saved,
            "channels" => Page::Channels,
            "history" => Page::History,
            _ => Page::Feed,
        };
        let scroll = self.global().get_scroll_offset();
        self.pages.borrow_mut().go_to(page, scroll);
        self.global().set_add_message(SharedString::new());
        self.show_page();
    }

    fn back(&self) {
        // Back from Search or a channel page is done with it: what it was
        // looking for would arrive unseen.
        let top = self.top();
        let leaving_search = top == Page::Search;
        let leaving_channel = matches!(top, Page::Channel(_));
        let scroll = self.pages.borrow_mut().pop();
        if leaving_search {
            self.stop_search();
        }
        if leaving_channel {
            self.cancel_channel_load();
        }
        match scroll {
            Some(scroll) => {
                self.global().set_scroll_offset(scroll);
                self.show_page();
            }
            None => self.leave(),
        }
    }

    /// Fills the view for the page on top.
    fn show_page(&self) {
        let youtube = self.global();
        let page = self.top();
        {
            let pages = self.pages.borrow();
            youtube.set_page(page.name().into());
            youtube.set_nav_current(pages.nav_current().into());
            youtube.set_at_root(pages.at_root());
        }
        self.fill(Fill::Page);
        youtube.set_loads(youtube.get_loads() + 1);
    }

    /// Everything the page shows that isn't its list's own.
    fn update_page(&self) {
        let youtube = self.global();
        let page = self.top();
        youtube.set_show_shorts(self.session.show_shorts());
        youtube.set_refreshing(self.session.is_refreshing());
        let channels = self.session.channel_count();
        let saved = self.session.saved_count();
        let (mut loading, mut error) = (false, String::new());
        let empty;
        let (mut offers_channels, mut offers_import) = (false, false);
        match &page {
            Page::Feed => {
                youtube.set_status(self.status().into());
                if channels == 0 {
                    empty = "Add the channels you follow, or import them from a Google export \
                             or NewPipe, and their new videos show up here. There is no account: \
                             they are Patina's own list, and they don't appear on YouTube."
                        .to_owned();
                    offers_channels = true;
                    offers_import = true;
                } else if self.session.is_refreshing() {
                    empty = "Fetching your channels' videos…".to_owned();
                } else {
                    empty = "No videos from your channels yet.".to_owned();
                }
            }
            Page::Search => {
                let search = self.search.borrow();
                loading = search.working.is_some();
                error = search.error.clone().unwrap_or_default();
                empty = if let Some(results) = &search.results {
                    if results.videos.is_empty() || self.session.show_shorts() {
                        format!("Nothing found for “{}”.", search.query)
                    } else {
                        format!("Only Shorts found for “{}”.", search.query)
                    }
                } else {
                    "Search YouTube for videos and channels. Results come when you press Enter."
                        .to_owned()
                };
            }
            Page::Saved => {
                youtube.set_list_note(
                    format!(
                        "{}. Patina's own list: it doesn't appear on YouTube.",
                        plural(saved, "video", "videos")
                    )
                    .into(),
                );
                empty = "Videos you save show up here. Watch Later is Patina's own list, and \
                         it doesn't appear on YouTube. To bring yours, choose \
                         Watch later-videos.csv from a Google export; any playlist's file you \
                         choose joins this list."
                    .to_owned();
                offers_import = true;
            }
            Page::Channels => {
                youtube.set_list_note(
                    format!(
                        "{}. Patina's own list: they don't appear on YouTube.",
                        plural(channels, "channel", "channels")
                    )
                    .into(),
                );
                empty = "Paste a channel's link or @handle above, or import subscriptions.csv \
                         from a Google export or the file NewPipe exports. Channels are \
                         Patina's own list, and they don't appear on YouTube."
                    .to_owned();
                offers_import = true;
            }
            Page::History => {
                // An empty page says it all in its middle.
                let count = self.session.history().len();
                youtube.set_list_note(if count == 0 {
                    SharedString::new()
                } else {
                    format!(
                        "{}, newest first. Patina's own history: it doesn't appear on YouTube.",
                        plural(count, "video", "videos")
                    )
                    .into()
                });
                empty = if (self.prefs)().record_history {
                    "Videos you play show up here, newest first. This history is Patina's \
                     own, kept on this computer, and it doesn't appear on YouTube."
                } else {
                    "Patina keeps no history while Remember playback history is off in \
                     Preferences › General."
                }
                .to_owned();
            }
            Page::Channel(_) => {
                if let Some(page) = &*self.channel.borrow() {
                    loading = page.working.is_some() && page.videos.is_empty();
                    error = page.error.clone().unwrap_or_default();
                }
                empty = "This channel has no videos to show.".to_owned();
            }
        }
        youtube.set_loading(loading);
        youtube.set_error(error.into());
        youtube.set_empty_text(empty.into());
        youtube.set_empty_offers_channels(offers_channels);
        youtube.set_empty_offers_import(offers_import);
        self.update_notes();
    }

    /// The feed's line: how far an update is, or when the last one was. Whether
    /// it reached every channel is for the message under the bar.
    fn status(&self) -> String {
        if self.session.is_refreshing() {
            let (done, total) = self.session.progress();
            return if total > 1 {
                format!("Checking your channels… {done} of {total}")
            } else {
                "Checking your channels…".to_owned()
            };
        }
        match self.session.last_refresh() {
            Some(at) if self.session.channel_count() > 0 => {
                format!("Checked {}", ago(crate::settings::now() as i64 - at))
            }
            _ => String::new(),
        }
    }

    /// The message under the bar, the first that applies: what the user should
    /// know of what they just did, then what stops everything, then how the
    /// last update went.
    fn update_notes(&self) {
        let youtube = self.global();
        // The newest first: it is about what was just done, and the rest wait
        // under it until it is dismissed.
        let newest_note = self.notes.borrow().last().cloned();
        let tool = self.tool.borrow().clone();
        let (banner, dismissable) = if let Some(note) = newest_note {
            (note, true)
        } else if let Some(ToolState::Unusable(error)) = &tool {
            (format!("{error} Your saved lists still show."), false)
        } else if let Some(problem) = self.update_problem() {
            (problem, false)
        } else if let Some(ToolState::Ready(version)) = tool
            .as_ref()
            .filter(|state| matches!(state, ToolState::Ready(version) if version.stale))
        {
            let age = version
                .age_days
                .map_or(String::new(), |days| format!(" is {days} days old and"));
            (
                format!(
                    "yt-dlp{age} looks out of date. YouTube changes often, so if videos stop \
                     working, updating it usually fixes them."
                ),
                false,
            )
        } else {
            (String::new(), false)
        };
        youtube.set_banner(banner.into());
        youtube.set_banner_dismissable(dismissable);
        let note = match &tool {
            Some(ToolState::Ready(version)) => match version.age_days {
                Some(days) => format!(
                    "yt-dlp {}, {} old.",
                    version.text,
                    plural(days.max(0) as usize, "day", "days")
                ),
                None => format!("yt-dlp {}.", version.text),
            },
            _ => String::new(),
        };
        youtube.set_tool_note(note.into());
    }

    /// How the last update went, named, when it didn't reach every channel. It
    /// stays up through the next update, or the page would move as that starts.
    fn update_problem(&self) -> Option<String> {
        let channels = self.session.channels();
        let failures = channels.iter().filter_map(|channel| {
            let state = self.session.channel_state(&channel.id)?;
            self.failure_now(&state).filter(|failure| {
                !matches!(
                    failure,
                    Failure::NoSuchChannel | Failure::ChannelUnavailable
                )
            })
        });
        let total: usize = failures.clone().count();
        let (failure, _) = worst_failure(failures)?;
        Some(format!(
            "{} {} of {} weren't updated, and show what was saved.",
            failure.message(),
            total,
            plural(channels.len(), "channel", "channels"),
        ))
    }

    /// What stopped a channel the last time, as far as it still holds. A yt-dlp
    /// that was missing and has been found since no longer is.
    fn failure_now(&self, state: &ChannelState) -> Option<Failure> {
        let ready = matches!(&*self.tool.borrow(), Some(ToolState::Ready(_)));
        state.failure.filter(|failure| match failure {
            Failure::Cancelled => false,
            Failure::Missing | Failure::Disabled => !ready,
            _ => true,
        })
    }

    // The lines.

    fn video_lines(&self, cards: Vec<YouTubeCard>) -> Vec<YouTubeLine> {
        cards
            .chunks(self.columns.get().max(1))
            .enumerate()
            .map(|(index, cards)| YouTubeLine {
                id: format!("videos-{index}").into(),
                kind: "videos".into(),
                cards: ModelRc::new(VecModel::from(cards.to_vec())),
                ..Default::default()
            })
            .collect()
    }

    fn heading(id: &str, title: &str) -> YouTubeLine {
        YouTubeLine {
            id: id.into(),
            kind: "heading".into(),
            title: title.into(),
            ..Default::default()
        }
    }

    fn channel_line(&self, channel: YouTubeChannel) -> YouTubeLine {
        YouTubeLine {
            id: format!("channel-{}", channel.id).into(),
            kind: "channel".into(),
            channel,
            ..Default::default()
        }
    }

    /// A video's card, as far as what is known of it says. `saved` is Watch
    /// Later's ids, made once for all of a page's cards: it can be long.
    fn card(
        &self,
        video: &Video,
        facts: Option<String>,
        now: i64,
        saved: &HashSet<VideoId>,
    ) -> YouTubeCard {
        let mark = self.session.mark(&video.id);
        let live = video.live_badge(now);
        let facts = facts.unwrap_or_else(|| {
            let when = match live {
                Some(Live::Live) => Some("Live now".to_owned()),
                Some(Live::Upcoming) => Some("Upcoming".to_owned()),
                None => published(video, now),
            };
            // A channel's feed says 0 for what it hasn't counted yet.
            let views = video
                .views
                .filter(|views| *views > 0)
                .map(|views| format!("{} views", short_count(views)));
            [when, views]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ")
        });
        YouTubeCard {
            id: video.id.as_str().into(),
            title: if video.title.is_empty() {
                "Untitled video".into()
            } else {
                video.title.as_str().into()
            },
            channel: video.channel.as_str().into(),
            channel_id: video
                .channel_id
                .as_ref()
                .map_or(SharedString::new(), |id| id.as_str().into()),
            facts: facts.into(),
            duration: video
                .duration
                .filter(|_| live.is_none())
                .map_or(SharedString::new(), |seconds| duration_text(seconds).into()),
            image: Image::default(),
            progress: mark
                .filter(|mark| mark.position > 0.0 && !mark.watched)
                .map_or(-1.0, |mark| mark.progress() as f32),
            watched: mark.is_some_and(|mark| mark.watched),
            live: match live {
                Some(Live::Live) => "live".into(),
                Some(Live::Upcoming) => "upcoming".into(),
                None => SharedString::new(),
            },
            shorts: video.shorts == Some(true),
            saved: saved.contains(&video.id),
            downloaded: self.session.download(&video.id).is_some(),
        }
    }

    /// Keeps what saving or subscribing needs of a video on show.
    fn keep_video(&self, video: &Video) {
        self.videos
            .borrow_mut()
            .insert(video.id.as_str().to_owned(), video.clone());
        if let Some(id) = &video.channel_id
            && !video.channel.is_empty()
        {
            self.known
                .borrow_mut()
                .entry(id.as_str().to_owned())
                .or_insert_with(|| {
                    let mut info = ChannelInfo::new(id.clone());
                    info.title = video.channel.clone();
                    info
                });
        }
    }

    fn cards_of(&self, videos: &[Video], saved: &HashSet<VideoId>) -> Vec<YouTubeCard> {
        let now = crate::settings::now() as i64;
        videos
            .iter()
            .map(|video| {
                self.keep_video(video);
                self.card(video, None, now, saved)
            })
            .collect()
    }

    /// A channel someone might subscribe to, from what said so.
    fn channel_of_info(&self, info: &ChannelInfo) -> YouTubeChannel {
        self.channel_of_info_subscribed(info, self.session.is_subscribed(&info.id))
    }

    fn channel_of_info_subscribed(&self, info: &ChannelInfo, subscribed: bool) -> YouTubeChannel {
        let followers = info
            .followers
            .map(|count| plural_count(count, "subscriber", "subscribers"));
        let detail = [info.handle.clone(), followers]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        if let Some(avatar) = &info.avatar {
            self.avatars
                .borrow_mut()
                .insert(info.id.as_str().to_owned(), avatar.clone());
        }
        YouTubeChannel {
            id: info.id.as_str().into(),
            title: if info.title.is_empty() {
                info.id.as_str().into()
            } else {
                info.title.as_str().into()
            },
            detail: detail.into(),
            subscribed,
            ..Default::default()
        }
    }

    /// A subscribed channel, with how its last update went.
    fn channel_of_list(&self, channel: &Channel, now: i64) -> YouTubeChannel {
        let mut info = ChannelInfo::new(channel.id.clone());
        info.title = channel.title.clone();
        info.handle = channel.handle.clone();
        info.avatar = channel.avatar.clone();
        info.followers = channel.followers;
        let mut row = self.channel_of_info_subscribed(&info, true);
        let state = self.session.channel_state(&channel.id).unwrap_or_default();
        let updated = state.last_ok.map(|at| format!("Updated {}", ago(now - at)));
        row.state = updated
            .clone()
            .unwrap_or_else(|| "Not updated yet".to_owned())
            .into();
        if let Some(failure) = self.failure_now(&state) {
            let since =
                updated.map_or("Never updated.".to_owned(), |updated| format!("{updated}."));
            let said = Error::new(failure, state.detail.clone()).said();
            row.failure = format!("{said} {since}").into();
        }
        row
    }

    fn build_lines(&self) -> Vec<YouTubeLine> {
        self.videos.borrow_mut().clear();
        self.avatars.borrow_mut().clear();
        let now = crate::settings::now() as i64;
        let saved_ids = self.session.saved_ids();
        match self.top() {
            Page::Feed => self.video_lines(self.cards_of(&self.session.feed_videos(), &saved_ids)),
            Page::Search => {
                let shorts = self.session.show_shorts();
                let results = {
                    let search = self.search.borrow();
                    search.results.as_ref().map(|results| {
                        (
                            results
                                .videos
                                .iter()
                                .filter(|video| shorts || video.shorts != Some(true))
                                .cloned()
                                .collect::<Vec<_>>(),
                            results
                                .channels
                                .iter()
                                .take(SEARCH_CHANNELS)
                                .cloned()
                                .collect::<Vec<_>>(),
                        )
                    })
                };
                let Some((videos, channels)) = results else {
                    return Vec::new();
                };
                let mut lines = Vec::new();
                if !channels.is_empty() {
                    lines.push(Self::heading("heading-channels", "Channels"));
                    for info in &channels {
                        self.known
                            .borrow_mut()
                            .insert(info.id.as_str().to_owned(), info.clone());
                        lines.push(self.channel_line(self.channel_of_info(info)));
                    }
                    if !videos.is_empty() {
                        lines.push(Self::heading("heading-videos", "Videos"));
                    }
                }
                lines.extend(self.video_lines(self.cards_of(&videos, &saved_ids)));
                lines
            }
            Page::Saved => {
                let cards = self
                    .session
                    .saved()
                    .iter()
                    .map(|saved| {
                        let mut video = saved.video.clone();
                        let title_known = !video.title.is_empty();
                        if !title_known {
                            video.title = if saved.unavailable {
                                "This video isn't available".to_owned()
                            } else if self.session.is_fetching_title(saved) {
                                "Fetching its title…".to_owned()
                            } else {
                                "Untitled video".to_owned()
                            };
                        }
                        self.keep_video(&saved.video);
                        let added = format!("Added {}", ago(now - saved.added_at));
                        self.card(&video, Some(added), now, &saved_ids)
                    })
                    .collect();
                self.video_lines(cards)
            }
            Page::Channels => {
                let mut channels = self.session.channels();
                channels.sort_by_cached_key(|channel| {
                    (channel.title.to_lowercase(), channel.id.clone())
                });
                channels
                    .iter()
                    .map(|channel| self.channel_line(self.channel_of_list(channel, now)))
                    .collect()
            }
            Page::History => {
                let cards = self
                    .history_videos()
                    .into_iter()
                    .map(|(video, played_at)| {
                        self.keep_video(&video);
                        let played = format!("Played {}", ago(now - played_at));
                        self.card(&video, Some(played), now, &saved_ids)
                    })
                    .collect();
                self.video_lines(cards)
            }
            Page::Channel(id) => {
                let videos = self
                    .channel
                    .borrow()
                    .as_ref()
                    .filter(|page| page.info.id == id)
                    .map_or_else(Vec::new, |page| page.videos.clone());
                self.video_lines(self.cards_of(&videos, &saved_ids))
            }
        }
    }

    /// The history's YouTube videos, newest first, with when each was last
    /// played. What the lists know of one (its channel, its length) fills in
    /// what the history doesn't keep, and their title is preferred, as the
    /// history's can be a file's name.
    fn history_videos(&self) -> Vec<(Video, i64)> {
        let played = self.session.history();
        if played.is_empty() {
            return Vec::new();
        }
        let mut known: HashMap<VideoId, Video> = self
            .session
            .feed_videos()
            .into_iter()
            .map(|video| (video.id.clone(), video))
            .collect();
        for saved in self.session.saved() {
            known.entry(saved.video.id.clone()).or_insert(saved.video);
        }
        played
            .into_iter()
            .map(|entry| {
                let mut video = known
                    .remove(&entry.id)
                    .unwrap_or_else(|| Video::new(entry.id.clone()));
                if video.title.is_empty() {
                    video.title = entry.title;
                }
                if video.duration.is_none() && entry.duration >= 1.0 {
                    video.duration = Some(entry.duration.round() as u64);
                }
                (video, entry.played_at)
            })
            .collect()
    }

    /// Puts the page's lines in the view, and whatever else it shows.
    fn fill(&self, fill: Fill) {
        if !self.is_shown() {
            return;
        }
        let mut new = self.build_lines();
        place_lines(&mut new);
        self.update_page();
        self.update_channel_header();
        if fill == Fill::Page {
            self.generation.bump();
            self.asked.borrow_mut().clear();
            self.places.borrow_mut().clear();
            self.lines.set_vec(new);
            // As much in sight as before, from the top, until the view says.
            let sight = self.sight.get();
            self.sight.set(Sight {
                top: 0.0,
                bottom: sight.bottom - sight.top,
                ..sight
            });
        } else {
            self.replace_lines(new, fill);
        }
        self.index_lines();
        if fill != Fill::Page {
            let places = self.places.borrow();
            self.asked.borrow_mut().retain(|id| places.contains_key(id));
        }
        self.update_images(true);
    }

    /// Changes the lines to these, keeping the pictures they already have.
    fn replace_lines(&self, new: Vec<YouTubeLine>, fill: Fill) {
        let mut pictures: HashMap<SharedString, Image> = HashMap::new();
        for line in self.lines.iter() {
            for card in line.cards.iter() {
                if card.image.size().width > 0 {
                    pictures.insert(card.id.clone(), card.image.clone());
                }
            }
            if line.channel.image.size().width > 0 {
                pictures.insert(line.channel.id.clone(), line.channel.image.clone());
            }
        }
        let give = |line: &mut YouTubeLine| {
            if let Some(image) = pictures.get(&line.channel.id) {
                line.channel.image = image.clone();
            }
            for index in 0..line.cards.row_count() {
                if let Some(mut card) = line.cards.row_data(index)
                    && let Some(image) = pictures.get(&card.id)
                {
                    card.image = image.clone();
                    line.cards.set_row_data(index, card);
                }
            }
        };
        let old_length = self.lines.row_count();
        if fill == Fill::Lines {
            let mut new = new;
            new.iter_mut().for_each(&give);
            self.lines.set_vec(new);
            return;
        }
        let new_length = new.len();
        for (index, mut line) in new.into_iter().enumerate() {
            give(&mut line);
            match self.lines.row_data(index) {
                None => self.lines.push(line),
                Some(old) if same_shape(&old, &line) => {
                    // Should a line above ever change kind in place, this
                    // one moves (today's pages never do it: the same ids at
                    // the same places have the same lines above).
                    if old.channel != line.channel
                        || old.title != line.title
                        || old.above != line.above
                    {
                        self.lines.set_row_data(index, line);
                    } else {
                        for column in 0..line.cards.row_count() {
                            let card = line.cards.row_data(column);
                            if old.cards.row_data(column) != card
                                && let Some(card) = card
                            {
                                old.cards.set_row_data(column, card);
                            }
                        }
                    }
                }
                Some(_) => self.lines.set_row_data(index, line),
            }
        }
        for index in (new_length..old_length).rev() {
            self.lines.remove(index);
        }
    }

    /// Notes where each video and channel on the page is, for its picture.
    fn index_lines(&self) {
        let mut places = self.places.borrow_mut();
        places.clear();
        for (index, line) in self.lines.iter().enumerate() {
            if line.kind == "channel" {
                places.insert(line.channel.id.to_string(), (index, 0));
            }
            for (column, card) in line.cards.iter().enumerate() {
                places.insert(card.id.to_string(), (index, column));
            }
        }
    }

    fn update_channel_header(&self) {
        let youtube = self.global();
        let Page::Channel(id) = self.top() else {
            return;
        };
        let info = self
            .channel
            .borrow()
            .as_ref()
            .filter(|page| page.info.id == id)
            .map(|page| page.info.clone());
        let Some(info) = info else {
            return;
        };
        let mut row = self.channel_of_info(&info);
        let header = youtube.get_channel();
        if header.id == row.id {
            row.image = header.image;
        }
        let picture = (row.image.size().width == 0)
            .then(|| info.avatar.clone())
            .flatten();
        youtube.set_channel(row);
        if let Some(url) = picture {
            self.load_avatar(info.id.as_str(), &url);
        }
    }

    // Grids and pictures.

    fn pixels(&self, width: f32) -> u32 {
        (width * self.window.window().scale_factor())
            .round()
            .max(1.0) as u32
    }

    /// The view says how many cards fit a line, and how wide they are.
    fn layout(&self, columns: usize, width: f32) {
        let columns = columns.max(1);
        let pixels = self.pixels(width);
        let large = if pixels > LARGE_FROM_PIXELS {
            pixels.next_multiple_of(LARGE_STEP_PIXELS).min(LARGE_PIXELS)
        } else {
            0
        };
        let grew = large > self.large.get();
        if grew {
            self.large.set(large);
        }
        if columns != self.columns.replace(columns) {
            self.fill(Fill::Lines);
        } else if grew {
            self.asked.borrow_mut().clear();
            self.update_images(false);
        }
    }

    fn lines_shown(&self, sight: Sight) {
        if self.sight.replace(sight) != sight {
            self.update_images(false);
        }
    }

    /// The first and last lines in sight.
    fn shown(&self) -> (usize, usize) {
        self.lines.with_lines(|lines| {
            self.sight
                .get()
                .lines(lines.iter().map(|line| line.kind.as_str()))
        })
    }

    /// Gives the lines near those in sight their pictures, and takes them from
    /// those further away. On scroll (`full_scan == false`), only visits
    /// `old_pictured ∪ wanted` without cloning untouched lines.
    fn update_images(&self, full_scan: bool) {
        let (first, last) = self.shown();
        let wanted = pictured(first, last);
        self.lines.draw_around(first, last, wanted.clone());
        let previous = std::mem::replace(&mut *self.pictured.borrow_mut(), wanted.clone());
        let len = self.lines.row_count();
        let mut asks: Vec<(String, Option<String>)> = Vec::new();
        let mut clear_channels: Vec<(usize, YouTubeLine)> = Vec::new();
        self.lines.with_lines(|lines| {
            let mut visit = |index: usize| {
                let Some(line) = lines.get(index) else {
                    return;
                };
                let near = wanted.contains(&index);
                if line.kind == "channel" {
                    let id = line.channel.id.as_str();
                    if near {
                        if let Some(url) = self.avatars.borrow().get(id)
                            && self.asked.borrow_mut().insert(id.to_owned())
                        {
                            asks.push((id.to_owned(), Some(url.clone())));
                        }
                    } else if line.channel.image.size().width > 0 {
                        let mut cleared = line.clone();
                        cleared.channel.image = Image::default();
                        clear_channels.push((index, cleared));
                        self.asked.borrow_mut().remove(id);
                    }
                }
                for column in 0..line.cards.row_count() {
                    let Some(card) = line.cards.row_data(column) else {
                        continue;
                    };
                    let id = card.id.as_str();
                    if near {
                        if self.asked.borrow_mut().insert(id.to_owned()) {
                            asks.push((id.to_owned(), None));
                        }
                    } else if card.image.size().width > 0 {
                        let mut cleared = card.clone();
                        cleared.image = Image::default();
                        line.cards.set_row_data(column, cleared);
                        self.asked.borrow_mut().remove(id);
                    }
                }
            };
            if full_scan {
                for index in 0..len {
                    visit(index);
                }
            } else {
                let old_end = previous.end.min(len);
                for index in previous.start.min(old_end)..old_end {
                    if !wanted.contains(&index) {
                        visit(index);
                    }
                }
                let new_end = wanted.end.min(len);
                for index in wanted.start.min(new_end)..new_end {
                    visit(index);
                }
            }
        });
        for (index, line) in clear_channels {
            self.lines.set_row_data(index, line);
        }
        for (id, avatar) in asks {
            match avatar {
                Some(url) => self.load_avatar(&id, &url),
                None => self.load_thumbnail(&id),
            }
        }
    }

    /// The small picture, which exists for every video and costs next to
    /// nothing, then the large one for a large card.
    fn load_thumbnail(&self, id: &str) {
        let Some(video) = VideoId::parse(id) else {
            return;
        };
        let weak = self.this.clone();
        let key = id.to_owned();
        let loaded = self.session.images(&(self.prefs)()).load(
            &self.generation,
            &video.thumbnail_url(),
            Some(SMALL_PIXELS),
            move |image| {
                if let Some(this) = weak.upgrade() {
                    this.thumbnail_arrived(&key, image);
                }
            },
        );
        if let Some(image) = loaded {
            self.thumbnail_arrived(id, image);
        }
    }

    fn thumbnail_arrived(&self, id: &str, image: Image) {
        // A card scrolled far away by now has no use for the large one.
        if !self.set_card_image(id, image) {
            return;
        }
        let width = self.large.get();
        if width == 0 {
            return;
        }
        let Some(video) = VideoId::parse(id) else {
            return;
        };
        let weak = self.this.clone();
        let key = id.to_owned();
        let loaded = self.session.images(&(self.prefs)()).load(
            &self.generation,
            &video.large_thumbnail_url(),
            Some(width),
            move |image| {
                if let Some(this) = weak.upgrade() {
                    this.set_card_image(&key, image);
                }
            },
        );
        if let Some(image) = loaded {
            self.set_card_image(id, image);
        }
    }

    /// Gives a card its picture, if it is still on the page and near the
    /// screen; whether it did.
    fn set_card_image(&self, id: &str, image: Image) -> bool {
        let place = self.places.borrow().get(id).copied();
        let Some((index, column)) = place else {
            return false;
        };
        if !self.keeps_picture(index, id) {
            return false;
        }
        if let Some(line) = self.lines.row_data(index)
            && let Some(mut card) = line.cards.row_data(column)
            && card.id == id
        {
            card.image = image;
            line.cards.set_row_data(column, card);
            return true;
        }
        false
    }

    /// Whether a picture that has just arrived for the line at `index` is
    /// kept. Far from the screen it is not, and it is no longer counted as
    /// asked for, so that it is asked for again (from memory, most often)
    /// once the line comes near.
    fn keeps_picture(&self, index: usize, id: &str) -> bool {
        if self.pictured.borrow().contains(&index) {
            return true;
        }
        self.asked.borrow_mut().remove(id);
        false
    }

    /// A channel's picture, in its line and at the head of its page. The address
    /// went through `client::is_image_url` when it was kept.
    fn load_avatar(&self, id: &str, url: &str) {
        let weak = self.this.clone();
        let key = id.to_owned();
        let pixels = self.pixels(AVATAR_WIDTH);
        let loaded = self.session.images(&(self.prefs)()).load(
            &self.generation,
            url,
            Some(pixels),
            move |image| {
                if let Some(this) = weak.upgrade() {
                    this.avatar_arrived(&key, image);
                }
            },
        );
        if let Some(image) = loaded {
            self.avatar_arrived(id, image);
        }
    }

    fn avatar_arrived(&self, id: &str, image: Image) {
        let youtube = self.global();
        let mut header = youtube.get_channel();
        if header.id == id {
            header.image = image.clone();
            youtube.set_channel(header);
        }
        let place = self.places.borrow().get(id).copied();
        if let Some((index, _)) = place
            && self.keeps_picture(index, id)
            && let Some(mut line) = self.lines.row_data(index)
            && line.channel.id == id
        {
            line.channel.image = image;
            self.lines.set_row_data(index, line);
        }
    }

    // What can be done with a video.

    /// A click on a card: this video, and then back here.
    fn play(&self, id: &str) {
        if let Some(video) = VideoId::parse(id) {
            self.play_videos(&[video], 0);
        }
    }

    /// The page's list in its order, from this video, with next and previous
    /// going through it.
    fn play_from(&self, id: &str) {
        let list = self.page_videos();
        if let Some(start) = list.iter().position(|video| video.as_str() == id) {
            self.play_videos(&list, start);
        }
    }

    fn play_all(&self) {
        self.play_videos(&self.page_videos(), 0);
    }

    /// The videos on the page, as they show.
    fn page_videos(&self) -> Vec<VideoId> {
        self.lines
            .iter()
            .flat_map(|line| line.cards.iter().collect::<Vec<_>>())
            .filter_map(|card| VideoId::parse(&card.id))
            .collect()
    }

    /// What goes to the player for a list played from `start`, each under the
    /// title it has on the page, and where `start` is among them.
    fn sources_of(&self, list: &[VideoId], start: usize) -> (Vec<String>, usize) {
        let (part, start) = playing::list_part(list.len(), start);
        let videos = self.videos.borrow();
        let sources = list[part]
            .iter()
            .map(|video| {
                let source = self.session.source_of(video);
                if let Some(known) = videos.get(video.as_str()) {
                    self.session
                        .name_source(source.clone(), known.title.clone());
                }
                source
            })
            .collect();
        (sources, start)
    }

    fn play_videos(&self, list: &[VideoId], start: usize) {
        let (sources, start) = self.sources_of(list, start);
        if sources.is_empty() {
            return;
        }
        // It would only fail further on, in fewer words. A downloaded video
        // needs none of this.
        if sources.iter().any(|source| crate::util::is_url(source))
            && let Err(error) = self.session.can_play(&(self.prefs)())
        {
            self.note(error.to_string());
            return;
        }
        let Some(player) = self.player.upgrade() else {
            return;
        };
        self.session.playing_started();
        player.play_from_section(sources, start);
    }

    fn set_saved(&self, id: &str, saved: bool) {
        let Some(video) = VideoId::parse(id) else {
            return;
        };
        if saved {
            let known = self.videos.borrow().get(id).cloned();
            self.session
                .save_video(known.unwrap_or_else(|| Video::new(video)));
        } else {
            self.session.unsave_video(&video);
        }
    }

    fn download(&self, id: &str) {
        let Some(video) = VideoId::parse(id) else {
            return;
        };
        let known = self.videos.borrow().get(id).cloned();
        // yt-dlp would record it for as long as it goes on.
        if known
            .as_ref()
            .is_some_and(|known| known.live_badge(crate::settings::now() as i64).is_some())
        {
            self.note("A live stream can be downloaded once it has ended.".to_owned());
            return;
        }
        if let Err(error) = self.session.can_play(&(self.prefs)()) {
            self.note(error.to_string());
            return;
        }
        let request = crate::downloads::Request {
            url: video.watch_url(),
            title: known.map(|known| known.title).unwrap_or_default(),
            format: self
                .player
                .upgrade()
                .map(|player| player.section_download_format()),
            video: Some(video),
        };
        App::with_current(move |app| {
            app.download(request);
        });
    }

    /// Sends a downloaded video's file to the trash, where it can be had back
    /// from if this was a slip.
    fn remove_download(&self, id: &str) {
        let Some(video) = VideoId::parse(id) else {
            return;
        };
        let title = self
            .videos
            .borrow()
            .get(id)
            .map(|known| known.title.clone())
            .unwrap_or_default();
        let weak = self.this.clone();
        self.session.trash_download(&video, move |answer| {
            let Some(this) = weak.upgrade() else {
                return;
            };
            match answer {
                Ok(()) => this.message("Moved to the Trash", &title),
                Err(why) => this.note(format!("Could not move the file to the trash: {why}")),
            }
        });
    }

    fn set_watched(&self, id: &str, watched: bool) {
        if let Some(video) = VideoId::parse(id) {
            self.session.set_watched(&video, watched);
        }
    }

    /// Copies the video's address on YouTube, built again from its id rather
    /// than taken from anything an answer said, which is the one address
    /// anywhere in the section (`VideoId::watch_url`).
    fn copy_link(&self, id: &str) {
        let Some(video) = VideoId::parse(id) else {
            return;
        };
        let title = self
            .videos
            .borrow()
            .get(id)
            .map(|known| known.title.clone())
            .unwrap_or_default();
        let url = video.watch_url();
        App::with_current(move |app| app.set_clipboard_text(url));
        self.message("Link Copied", &title);
    }

    // Channels.

    fn open_channel(&self, id: &str) {
        let Some(channel) = ChannelId::parse(id) else {
            return;
        };
        if self.top() == Page::Channel(channel.clone()) {
            return;
        }
        let info = self.channel_info(&channel);
        // What is saved shows at once. A channel not followed has none.
        let videos: Vec<Video> = self
            .session
            .feed_videos()
            .into_iter()
            .filter(|video| video.channel_id.as_ref() == Some(&channel))
            .collect();
        self.cancel_channel_load();
        *self.channel.borrow_mut() = Some(ChannelPage {
            info,
            videos,
            error: None,
            working: None,
            serial: 0,
        });
        let scroll = self.global().get_scroll_offset();
        self.pages
            .borrow_mut()
            .push(Page::Channel(channel.clone()), scroll);
        self.load_channel(&channel);
        self.show_page();
    }

    /// What is known of a channel: from the lists, or from the page it was
    /// reached from.
    fn channel_info(&self, id: &ChannelId) -> ChannelInfo {
        if let Some(channel) = self
            .session
            .channels()
            .into_iter()
            .find(|channel| channel.id == *id)
        {
            let mut info = ChannelInfo::new(channel.id);
            info.title = channel.title;
            info.handle = channel.handle;
            info.avatar = channel.avatar;
            info.followers = channel.followers;
            return info;
        }
        self.known
            .borrow()
            .get(id.as_str())
            .cloned()
            .unwrap_or_else(|| ChannelInfo::new(id.clone()))
    }

    fn load_channel(&self, id: &ChannelId) {
        let serial = self.channel_serial.get() + 1;
        self.channel_serial.set(serial);
        if let Some(page) = &mut *self.channel.borrow_mut() {
            if let Some(cancel) = page.working.take() {
                cancel.cancel();
            }
            page.error = None;
            page.serial = serial;
            page.working = Some(Cancel::default());
        }
        let weak = self.this.clone();
        let asked = id.clone();
        let cancel = self
            .session
            .channel_page(&(self.prefs)(), id, move |answer| {
                if let Some(this) = weak.upgrade() {
                    this.channel_arrived(&asked, serial, answer);
                }
            });
        if let Some(page) = &mut *self.channel.borrow_mut()
            && page.serial == serial
            && page.working.is_some()
        {
            page.working = Some(cancel);
        }
    }

    fn channel_arrived(&self, id: &ChannelId, serial: u64, answer: Result<super::Listing, Error>) {
        let now = crate::settings::now() as i64;
        {
            let mut page = self.channel.borrow_mut();
            let Some(page) = page
                .as_mut()
                .filter(|page| page.info.id == *id && page.serial == serial)
            else {
                return;
            };
            page.working = None;
            match answer {
                Ok(listing) => {
                    if let Some(info) = listing.channel {
                        let mut info = info;
                        if info.title.is_empty() {
                            info.title = page.info.title.clone();
                        }
                        page.info = info;
                    }
                    // A listing's dates are approximate, and what was saved may
                    // know better.
                    let mut known: Vec<Video> = std::mem::take(&mut page.videos);
                    let mut videos = Vec::with_capacity(listing.videos.len());
                    let mut listed = listing.videos;
                    seen_now(&mut listed);
                    for video in listed {
                        match known.iter().position(|old| old.id == video.id) {
                            Some(index) => {
                                let mut old = known.remove(index);
                                old.absorb(video, now);
                                videos.push(old);
                            }
                            None => videos.push(video),
                        }
                    }
                    videos.append(&mut known);
                    page.videos = videos;
                }
                Err(error) => page.error = Some(error.said()),
            }
        }
        // A followed channel keeps what its page heard, its picture above all.
        let heard = self
            .channel
            .borrow()
            .as_ref()
            .filter(|page| page.info.id == *id && self.session.is_subscribed(id))
            .map(|page| page.info.clone());
        if let Some(info) = heard {
            self.session.channel_described(&info);
        }
        if self.top() == Page::Channel(id.clone()) {
            self.fill(Fill::InPlace);
        }
    }

    fn set_subscribed(&self, id: &str, subscribed: bool) {
        let Some(channel) = ChannelId::parse(id) else {
            return;
        };
        let info = self.channel_info(&channel);
        let title = info.title.clone();
        if subscribed {
            self.session.subscribe(&(self.prefs)(), info);
            self.message("Subscribed", &title);
        } else {
            self.session.unsubscribe(&channel);
            self.message("Unsubscribed", &title);
        }
    }

    fn add_channel(&self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let youtube = self.global();
        youtube.set_add_message(SharedString::new());
        youtube.set_adding(true);
        if let Some(cancel) = self.adding.borrow_mut().take() {
            cancel.cancel();
        }
        let weak = self.this.clone();
        let cancel = self
            .session
            .resolve_channel(&(self.prefs)(), text, move |answer| {
                if let Some(this) = weak.upgrade() {
                    this.resolved(answer);
                }
            });
        if self.global().get_adding() {
            *self.adding.borrow_mut() = Some(cancel);
        }
    }

    fn resolved(&self, answer: Result<ChannelInfo, Error>) {
        self.adding.borrow_mut().take();
        let youtube = self.global();
        youtube.set_adding(false);
        match answer {
            Ok(info) => {
                youtube.set_channel_text(SharedString::new());
                let title = info.title.clone();
                if self.session.is_subscribed(&info.id) {
                    youtube.set_add_message(format!("You follow {title} already.").into());
                } else {
                    self.session.subscribe(&(self.prefs)(), info);
                    self.message("Subscribed", &title);
                }
            }
            Err(error) => youtube.set_add_message(error.said().into()),
        }
    }

    // Search.

    fn search(&self, text: &str) {
        let query = text.trim().to_owned();
        if query.is_empty() {
            return;
        }
        let weak = self.this.clone();
        let cancel = Cancel::default();
        {
            let mut search = self.search.borrow_mut();
            if let Some(last) = search.working.take() {
                last.cancel();
            }
            search.error = None;
            search.results = None;
            search.query = query.clone();
            search.working = Some(cancel.clone());
        }
        self.fill(Fill::Page);
        self.bump_loads();
        self.session
            .search(&(self.prefs)(), &query, &cancel, move |answer| {
                if let Some(this) = weak.upgrade() {
                    this.search_arrived(answer);
                }
            });
    }

    /// The field was emptied: whatever was on its way is no longer wanted.
    /// Text typed over the query leaves it be, as the results for the query
    /// typed before are still wanted until Enter asks for others.
    fn search_edited(&self, text: &str) {
        if text.trim().is_empty() {
            self.stop_search();
        }
    }

    /// Stops the search on its way, if there is one, and the page goes back
    /// to asking for one.
    fn stop_search(&self) {
        {
            let mut search = self.search.borrow_mut();
            let Some(cancel) = search.working.take() else {
                return;
            };
            cancel.cancel();
            search.query.clear();
        }
        if self.top() == Page::Search {
            self.fill(Fill::Page);
            self.bump_loads();
        }
    }

    fn search_arrived(&self, answer: Result<SearchResults, Error>) {
        {
            let mut search = self.search.borrow_mut();
            search.working = None;
            match answer {
                Ok(mut results) => {
                    seen_now(&mut results.videos);
                    search.results = Some(results);
                }
                Err(error) => search.error = Some(error.said()),
            }
        }
        if self.top() == Page::Search {
            self.fill(Fill::Page);
            self.bump_loads();
        }
    }

    fn bump_loads(&self) {
        let youtube = self.global();
        youtube.set_loads(youtube.get_loads() + 1);
    }

    fn retry(&self) {
        match self.top() {
            Page::Search => {
                let query = self.search.borrow().query.clone();
                self.search(&query);
            }
            Page::Channel(id) => {
                self.load_channel(&id);
                self.fill(Fill::InPlace);
            }
            _ => {}
        }
    }

    // Files.

    /// Asks for a file from a Google export, or NewPipe's, and adds what it
    /// holds to the list its contents name.
    fn import(&self) {
        let Some(player) = self.player.upgrade() else {
            return;
        };
        let weak = self.this.clone();
        App::with_current(|app| {
            let dialog = app
                .dialog_for(Some(&player))
                .set_title("Import subscriptions.csv, Watch later-videos.csv or a NewPipe file")
                .add_filter("Google or NewPipe lists", &["csv", "json"])
                .add_filter("All files", &["*"]);
            let spawned = slint::spawn_local(async move {
                let Some(file) = dialog.pick_file().await else {
                    return;
                };
                if let Some(this) = weak.upgrade() {
                    this.import_file(file.path());
                }
            });
            if let Err(error) = spawned {
                log::warn!("could not show the dialog: {error}");
            }
        });
    }

    fn import_file(&self, path: &Path) {
        let weak = self.this.clone();
        self.session.import(&(self.prefs)(), path, move |answer| {
            if let Some(this) = weak.upgrade() {
                match answer {
                    Ok(report) => this.note(import_note(&report)),
                    Err(error) => this.note(error.to_string()),
                }
            }
        });
    }

    /// Asks where to write a list: `subscriptions` and `watch-later` in the
    /// form Google's export has them, `newpipe` the channels as NewPipe's file.
    fn export(&self, list: &str) {
        let Some(player) = self.player.upgrade() else {
            return;
        };
        let (file, title, name, filter, extension) = match list {
            "subscriptions" => (
                ExportFile::Subscriptions,
                "Export Channels as subscriptions.csv",
                "subscriptions.csv",
                "CSV files",
                "csv",
            ),
            "newpipe" => (
                ExportFile::NewPipe,
                "Export Channels for NewPipe",
                "newpipe_subscriptions.json",
                "JSON files",
                "json",
            ),
            _ => (
                ExportFile::WatchLater,
                "Export Watch Later",
                "Watch later-videos.csv",
                "CSV files",
                "csv",
            ),
        };
        let weak = self.this.clone();
        App::with_current(|app| {
            let dialog = app
                .dialog_for(Some(&player))
                .set_title(title)
                .set_file_name(name)
                .add_filter(filter, &[extension]);
            let spawned = slint::spawn_local(async move {
                let Some(chosen) = dialog.save_file().await else {
                    return;
                };
                if let Some(this) = weak.upgrade() {
                    this.export_file(file, chosen.path());
                }
            });
            if let Err(error) = spawned {
                log::warn!("could not show the dialog: {error}");
            }
        });
    }

    fn export_file(&self, file: ExportFile, path: &Path) {
        let weak = self.this.clone();
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.session.export(file, path, move |answer| {
            if let Some(this) = weak.upgrade() {
                match answer {
                    Ok(()) => this.message("Exported", &name),
                    Err(error) => this.note(format!("Could not write the file: {error}")),
                }
            }
        });
    }

    // Messages.

    /// A message under the bar that stays until dismissed, for what was asked
    /// and didn't happen.
    pub fn note(&self, text: String) {
        {
            let mut notes = self.notes.borrow_mut();
            notes.retain(|note| *note != text);
            notes.push(text);
        }
        self.update_notes();
    }

    fn dismiss_banner(&self) {
        self.notes.borrow_mut().pop();
        self.update_notes();
    }

    /// A word over the section that something was done, long enough to read.
    fn message(&self, text: &str, detail: &str) {
        if let Some(player) = self.player.upgrade() {
            player.show_message(text, detail, NOTICE_SECONDS);
        }
    }

    /// Changes the lines soon, at most so often: an update's answers come one
    /// per channel.
    fn update_soon(&self) {
        if !self.is_shown() || self.update_timer.running() {
            return;
        }
        let weak = self.this.clone();
        self.update_timer
            .start(TimerMode::SingleShot, UPDATE_EVERY, move || {
                if let Some(this) = weak.upgrade()
                    && this.is_shown()
                {
                    this.fill(Fill::InPlace);
                }
            });
    }
}

/// Dates what an answer says is live or upcoming, which a badge goes by. These
/// answers aren't merged into anything that would.
fn seen_now(videos: &mut [Video]) {
    let now = crate::settings::now() as i64;
    for video in videos.iter_mut().filter(|video| video.live.is_some()) {
        video.live_seen = Some(now);
    }
}

/// The lines that have their pictures while these are in sight: as many
/// screens of them as IMAGE_SCREENS each way.
fn pictured(first: usize, last: usize) -> std::ops::Range<usize> {
    let margin = (last - first + 1) * IMAGE_SCREENS;
    first.saturating_sub(margin)..last + margin + 1
}

/// Lines the view can change in place, rather than make again.
fn same_shape(old: &YouTubeLine, new: &YouTubeLine) -> bool {
    old.kind == new.kind && old.id == new.id && old.cards.row_count() == new.cards.row_count()
}

fn plural_count(count: u64, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{} {many}", short_count(count))
    }
}

impl Listener for YouTubeController {
    fn youtube_changed(&self, change: &Change) {
        // The player's menu says whether what plays is on the list, section or
        // no section.
        if *change == Change::Saved
            && let Some(player) = self.player.upgrade()
        {
            player.watch_later_changed();
        }
        if !self.is_shown() {
            return;
        }
        match change {
            Change::Refreshing { .. } | Change::Feed => self.update_soon(),
            Change::RefreshStarted | Change::RefreshFinished => {
                self.update_timer.stop();
                self.fill(Fill::InPlace);
            }
            // Which videos show changes, and their order: the list starts over.
            Change::ShowShorts => {
                if matches!(self.top(), Page::Feed | Page::Search) {
                    self.global().set_scroll_offset(0.0);
                    self.fill(Fill::Page);
                    self.bump_loads();
                } else {
                    self.update_page();
                }
            }
            Change::Channels | Change::Saved | Change::Marks | Change::Downloads => {
                self.fill(Fill::InPlace);
            }
            Change::Notice => {
                let taken = self.session.take_notices();
                self.notes.borrow_mut().extend(taken);
                self.update_notes();
            }
            Change::History => {
                if self.top() == Page::History {
                    self.fill(Fill::InPlace);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::feed::{Refused, Source};
    use super::*;
    use crate::settings::Paths;
    use std::sync::Arc;

    const A: &str = "UCaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "UCbbbbbbbbbbbbbbbbbbbbbb";

    struct Folder(std::path::PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("patina-youtube-view-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn paths(&self) -> Paths {
            Paths {
                config: self.0.join("config"),
                data: self.0.join("data"),
            }
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A window with the section, in which yt-dlp can't be found and no picture
    /// can be fetched, so that nothing reaches the network.
    fn section(folder: &Folder) -> (PlayerWindow, Rc<Session>, Rc<YouTubeController>) {
        i_slint_backend_testing::init_no_event_loop();
        let window = PlayerWindow::new().unwrap();
        let paths = folder.paths();
        let session = Session::with_sources(
            &paths,
            Box::new(|_, _| {
                let refused = || Box::new(Refused(Failure::Missing.into())) as Box<dyn Source>;
                (refused(), refused())
            }),
        );
        session.set_pictures(Box::new(|_| {
            Arc::new(|_: &str| Err("no pictures".to_owned()))
        }));
        let prefs = Rc::new(Preferences {
            ytdl_path: folder.0.join("no-such-yt-dlp").display().to_string(),
            ..Default::default()
        });
        let controller = YouTubeController::new(
            &session,
            &window,
            Weak::new(),
            Box::new(move || prefs.clone()),
        );
        (window, session, controller)
    }

    fn video(id: &str, title: &str) -> Video {
        let mut video = Video::new(VideoId::parse(id).unwrap());
        video.title = title.to_owned();
        video
    }

    fn titles(controller: &YouTubeController) -> Vec<String> {
        controller
            .lines
            .iter()
            .flat_map(|line| {
                line.cards
                    .iter()
                    .map(|card| card.title.to_string())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn times_counts_and_lengths_read_as_they_should() {
        assert_eq!(ago(10), "just now");
        assert_eq!(ago(-5), "just now");
        assert_eq!(ago(60), "1 minute ago");
        assert_eq!(ago(3 * 3600), "3 hours ago");
        assert_eq!(ago(40 * 24 * 3600), "1 month ago");
        assert_eq!(ago(800 * 24 * 3600), "2 years ago");
        assert_eq!(short_count(950), "950");
        assert_eq!(short_count(1_000), "1K");
        assert_eq!(short_count(1_250), "1.2K");
        assert_eq!(short_count(12_900), "12K");
        assert_eq!(short_count(3_400_000), "3.4M");
        assert_eq!(duration_text(59), "0:59");
        assert_eq!(duration_text(754), "12:34");
        assert_eq!(duration_text(3723), "1:02:03");
    }

    #[test]
    fn an_approximate_date_says_no_more_than_a_day() {
        let mut video = video("aaaaaaaaaaa", "A");
        video.published = Some(super::super::Published {
            at: 1000,
            exact: false,
        });
        assert_eq!(published(&video, 1000 + 7200).unwrap(), "today");
        video.published = Some(super::super::Published {
            at: 1000,
            exact: true,
        });
        assert_eq!(published(&video, 1000 + 7200).unwrap(), "2 hours ago");
    }

    #[test]
    fn the_failure_most_channels_share_is_the_one_named() {
        use Failure::*;
        assert_eq!(worst_failure([].into_iter()), None);
        assert_eq!(
            worst_failure([Network, Blocked, Blocked].into_iter()),
            Some((Blocked, 2))
        );
        assert_eq!(
            worst_failure([Network, Blocked].into_iter()),
            Some((Network, 1))
        );
    }

    #[test]
    fn an_import_says_what_became_of_each_row() {
        let note = import_note(&ImportReport {
            kind: ListKind::Subscriptions,
            added: 3,
            present: 2,
            skipped: 1,
        });
        assert_eq!(
            note,
            "Channels imported: 3 added, 2 already there, 1 skipped."
        );
        let note = import_note(&ImportReport {
            kind: ListKind::WatchLater,
            added: 1,
            present: 0,
            skipped: 0,
        });
        assert!(note.contains("no titles"), "{note}");
    }

    #[test]
    fn back_goes_through_the_pages_then_leaves() {
        let folder = Folder::new("back");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        controller.open();
        assert!(youtube.get_shown());
        assert_eq!(youtube.get_page(), "feed");
        assert!(youtube.get_at_root());
        assert!(session.take_notices().is_empty());

        controller.navigate("channels");
        assert_eq!(youtube.get_page(), "channels");
        assert_eq!(youtube.get_nav_current(), "channels");
        assert!(!youtube.get_at_root());

        // A channel's page keeps the bar's entry it was reached from.
        controller.open_channel(A);
        assert_eq!(youtube.get_page(), "channel");
        assert_eq!(youtube.get_nav_current(), "channels");

        controller.back();
        assert_eq!(youtube.get_page(), "channels");
        controller.back();
        assert_eq!(youtube.get_page(), "feed");
        assert!(youtube.get_shown());
        controller.back();
        assert!(!youtube.get_shown());

        // Opened again, it starts from the first page.
        controller.navigate("saved");
        controller.open();
        assert_eq!(youtube.get_page(), "feed");
    }

    #[test]
    fn scroll_is_kept_with_the_page_left() {
        let folder = Folder::new("scroll");
        let (window, _session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        controller.open();
        youtube.set_scroll_offset(300.0);
        controller.navigate("saved");
        youtube.set_scroll_offset(0.0);
        controller.back();
        assert_eq!(youtube.get_scroll_offset(), 300.0);
    }

    #[test]
    fn empty_pages_offer_a_way_in_and_say_the_lists_are_patinas() {
        let folder = Folder::new("empty");
        let (window, _session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        controller.open();
        assert!(youtube.get_empty_offers_channels());
        assert!(youtube.get_empty_offers_import());
        assert!(youtube.get_empty_text().contains("don't appear on YouTube"));

        controller.navigate("saved");
        assert!(!youtube.get_empty_offers_channels());
        assert!(youtube.get_empty_offers_import());
        assert!(
            youtube
                .get_empty_text()
                .contains("doesn't appear on YouTube")
        );
        assert!(
            youtube
                .get_list_note()
                .contains("doesn't appear on YouTube")
        );

        controller.navigate("channels");
        assert!(youtube.get_list_note().contains("don't appear on YouTube"));

        controller.navigate("search");
        assert!(!youtube.get_empty_offers_import());
        assert!(youtube.get_empty_text().contains("press Enter"));
    }

    #[test]
    fn a_missing_ytdlp_is_said_and_the_saved_lists_still_show() {
        let folder = Folder::new("missing");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        session.save_video(video("aaaaaaaaaaa", "Saved Before"));
        controller.open();
        assert!(youtube.get_banner().contains("yt-dlp was not found"));
        assert!(!youtube.get_banner_dismissable());
        controller.navigate("saved");
        assert_eq!(titles(&controller), ["Saved Before"]);
    }

    #[test]
    fn saving_and_marking_change_the_card_in_place() {
        let folder = Folder::new("marks");
        let (_window, session, controller) = section(&folder);
        session.save_video(video("aaaaaaaaaaa", "One"));
        session.save_video(video("bbbbbbbbbbb", "Two"));
        controller.open();
        controller.navigate("saved");
        let line = controller.lines.row_data(0).unwrap();
        let card = line.cards.row_data(0).unwrap();
        assert!(card.saved);
        assert!(!card.watched);
        assert_eq!(card.progress, -1.0);

        // Whichever is first, it is the same model that changes.
        controller.set_watched(card.id.as_str(), true);
        let same = controller.lines.row_data(0).unwrap();
        assert!(same.cards.row_data(0).unwrap().watched);

        // Taking one off leaves fewer.
        controller.layout(1, 240.0);
        controller.set_saved(card.id.as_str(), false);
        assert_eq!(titles(&controller).len(), 1);
    }

    /// A row says a title is on its way only while it is: not with no yt-dlp,
    /// not once a block has stopped the fetching, and not after its last try.
    #[test]
    fn a_row_says_it_is_fetching_only_while_it_is() {
        let folder = Folder::new("fetching");
        let (_window, session, controller) = section(&folder);
        session.save_video(Video::new(VideoId::parse("aaaaaaaaaaa").unwrap()));
        controller.open();
        controller.navigate("saved");
        assert_eq!(titles(&controller), ["Untitled video"]);
        session.begin_details_for_a_test();
        assert_eq!(titles(&controller), ["Fetching its title…"]);
        session.use_up_tries_for_a_test(&VideoId::parse("aaaaaaaaaaa").unwrap());
        assert_eq!(titles(&controller), ["Untitled video"]);
    }

    fn short_and_video() -> SearchResults {
        let mut short = video("shortshort0", "A Short");
        short.shorts = Some(true);
        SearchResults {
            videos: vec![short, video("aaaaaaaaaaa", "A video")],
            channels: Vec::new(),
        }
    }

    #[test]
    fn search_leaves_out_shorts_until_asked() {
        let folder = Folder::new("search-shorts");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        controller.open();
        controller.search.borrow_mut().results = Some(short_and_video());
        controller.navigate("search");
        assert_eq!(titles(&controller), ["A video"]);
        assert_eq!(
            controller.page_videos().len(),
            1,
            "and so does a list played"
        );
        let loads = youtube.get_loads();
        session.set_show_shorts(true);
        assert_eq!(titles(&controller), ["A Short", "A video"]);
        assert!(youtube.get_show_shorts());
        assert_eq!(youtube.get_loads(), loads + 1, "the list starts over");
        session.set_show_shorts(false);
        assert_eq!(titles(&controller), ["A video"]);
    }

    #[test]
    fn a_search_that_found_only_shorts_says_so() {
        let folder = Folder::new("search-only-shorts");
        let (window, _session, controller) = section(&folder);
        controller.open();
        let mut results = short_and_video();
        results.videos.truncate(1);
        controller.search.borrow_mut().query = "words".to_owned();
        controller.search.borrow_mut().results = Some(results);
        controller.navigate("search");
        assert!(titles(&controller).is_empty());
        assert_eq!(
            window.global::<YouTube>().get_empty_text(),
            "Only Shorts found for “words”."
        );
    }

    /// The latest import's counts show though an earlier one's were never
    /// dismissed, and that one is still there under it.
    #[test]
    fn the_newest_message_shows_first() {
        let folder = Folder::new("notes");
        let (window, _session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        controller.open();
        controller.note("Channels imported".to_owned());
        controller.note("Watch Later imported".to_owned());
        assert_eq!(youtube.get_banner(), "Watch Later imported");
        controller.dismiss_banner();
        assert_eq!(youtube.get_banner(), "Channels imported");
        // Said again, it comes to the front rather than staying where it was.
        controller.note("Other".to_owned());
        controller.note("Channels imported".to_owned());
        assert_eq!(youtube.get_banner(), "Channels imported");
        controller.dismiss_banner();
        assert_eq!(youtube.get_banner(), "Other");
    }

    /// A followed channel's page shows saved videos at once, so the failure
    /// to get newer ones has to reach it beside them.
    #[test]
    fn a_channels_page_keeps_its_failure_beside_saved_videos() {
        let folder = Folder::new("channel-failure");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        let id = ChannelId::parse(A).unwrap();
        session.store_channel_for_a_test(&id);
        session.feed_video_for_a_test(&id, video("aaaaaaaaaaa", "Saved"));
        controller.open();
        controller.open_channel(A);
        // yt-dlp can't be found here.
        assert_eq!(titles(&controller), ["Saved"]);
        assert!(youtube.get_error().contains("yt-dlp was not found"));
    }

    /// Found since, a yt-dlp that was missing no longer stands against the
    /// channels it stopped, or under the bar.
    #[test]
    fn a_failure_that_no_longer_holds_is_not_said() {
        let folder = Folder::new("tool-found");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        session.subscribe(
            &Preferences {
                ytdl_path: folder.0.join("no-such-yt-dlp").display().to_string(),
                ..Default::default()
            },
            ChannelInfo::new(ChannelId::parse(A).unwrap()),
        );
        controller.open();
        assert!(youtube.get_banner().contains("yt-dlp was not found"));
        controller.navigate("channels");
        let row = controller.lines.row_data(0).unwrap().channel;
        assert!(row.failure.contains("yt-dlp was not found"), "{row:?}");
        *controller.tool.borrow_mut() = Some(ToolState::Ready(super::super::ytdlp::Version {
            text: "2026.10.26".to_owned(),
            age_days: Some(7),
            stale: false,
        }));
        controller.fill(Fill::InPlace);
        assert_eq!(youtube.get_banner(), "");
        let row = controller.lines.row_data(0).unwrap().channel;
        assert_eq!(row.failure, "", "{row:?}");
    }

    /// What was said in the failure's own words shows when its name is only the
    /// catch-all.
    #[test]
    fn a_channels_row_says_what_went_wrong_in_those_words() {
        let folder = Folder::new("said");
        let (_window, session, controller) = section(&folder);
        let id = ChannelId::parse(A).unwrap();
        session.store_channel_for_a_test(&id);
        controller.open();
        controller.navigate("channels");
        session.channel_failed_for_a_test(
            &id,
            Error::new(Failure::Failed, "This channel does not have a videos tab"),
        );
        controller.fill(Fill::InPlace);
        let row = controller.lines.row_data(0).unwrap().channel;
        assert!(
            row.failure
                .starts_with("This channel does not have a videos tab"),
            "{row:?}"
        );
        session.channel_failed_for_a_test(&id, Failure::ChannelUnavailable.into());
        controller.fill(Fill::InPlace);
        let row = controller.lines.row_data(0).unwrap().channel;
        assert!(
            row.failure.contains("this channel isn't available"),
            "{row:?}"
        );
    }

    /// The preferences are another window: what is said of yt-dlp follows them.
    #[cfg(unix)]
    #[test]
    fn what_is_said_of_yt_dlp_follows_the_preferences() {
        let folder = Folder::new("tool-prefs");
        i_slint_backend_testing::init_no_event_loop();
        let window = PlayerWindow::new().unwrap();
        let session = Session::with_sources(
            &folder.paths(),
            Box::new(|_, _| {
                let refused = || Box::new(Refused(Failure::Missing.into())) as Box<dyn Source>;
                (refused(), refused())
            }),
        );
        session.set_pictures(Box::new(|_| {
            Arc::new(|_: &str| Err("no pictures".to_owned()))
        }));
        let prefs = Rc::new(RefCell::new(Rc::new(Preferences {
            ytdl_path: folder.0.join("no-such-yt-dlp").display().to_string(),
            ..Default::default()
        })));
        let reading = prefs.clone();
        let controller = YouTubeController::new(
            &session,
            &window,
            Weak::new(),
            Box::new(move || reading.borrow().clone()),
        );
        let youtube = window.global::<YouTube>();
        controller.open();
        assert!(youtube.get_banner().contains("yt-dlp was not found"));
        let fake =
            super::super::ytdlp::testing::Fake::new(&folder.0.join("bin"), "echo 2026.10.26");
        *prefs.borrow_mut() = Rc::new(Preferences {
            ytdl_path: fake.program.display().to_string(),
            ..Default::default()
        });
        controller.tool_changed();
        assert!(!youtube.get_banner().contains("yt-dlp was not found"));
        assert!(youtube.get_tool_note().contains("2026.10.26"));
        // Not shown, it has no reason to run anything.
        controller.back();
        let runs = fake.runs().len();
        controller.tool_changed();
        assert_eq!(fake.runs().len(), runs);
    }

    /// One lookup per card, however long Watch Later is.
    #[test]
    fn cards_know_whether_they_are_saved() {
        let folder = Folder::new("saved-set");
        let (_window, session, controller) = section(&folder);
        let id = ChannelId::parse(A).unwrap();
        session.store_channel_for_a_test(&id);
        session.feed_video_for_a_test(&id, video("aaaaaaaaaaa", "On it"));
        session.feed_video_for_a_test(&id, video("bbbbbbbbbbb", "Off it"));
        session.save_video(video("aaaaaaaaaaa", "On it"));
        controller.open();
        assert!(card_of(&controller, "aaaaaaaaaaa").saved);
        assert!(!card_of(&controller, "bbbbbbbbbbb").saved);
        session.save_video(video("bbbbbbbbbbb", "Off it"));
        assert!(card_of(&controller, "bbbbbbbbbbb").saved);
    }

    #[test]
    fn cards_go_in_as_many_columns_as_fit() {
        let folder = Folder::new("columns");
        let (_window, session, controller) = section(&folder);
        for (id, title) in [
            ("aaaaaaaaaaa", "1"),
            ("bbbbbbbbbbb", "2"),
            ("ccccccccccc", "3"),
        ] {
            session.save_video(video(id, title));
        }
        controller.open();
        controller.navigate("saved");
        assert_eq!(controller.lines.row_count(), 3);
        controller.layout(2, 240.0);
        assert_eq!(controller.lines.row_count(), 2);
        assert_eq!(titles(&controller).len(), 3);
        controller.layout(5, 240.0);
        assert_eq!(controller.lines.row_count(), 1);
    }

    #[test]
    fn a_saved_video_without_a_title_says_so_and_can_still_be_acted_on() {
        let folder = Folder::new("titles");
        let (_window, session, controller) = section(&folder);
        session.save_video(Video::new(VideoId::parse("-aaaaaaaaaa").unwrap()));
        controller.open();
        controller.navigate("saved");
        // yt-dlp can't be found here, so nothing is fetching it.
        assert_eq!(titles(&controller), ["Untitled video"]);
        // Keeping it again doesn't save the placeholder as its title.
        controller.set_saved("-aaaaaaaaaa", false);
        controller.set_saved("-aaaaaaaaaa", true);
        assert_eq!(session.saved()[0].video.title, "");
    }

    fn card_of(controller: &YouTubeController, id: &str) -> YouTubeCard {
        controller
            .lines
            .iter()
            .flat_map(|line| line.cards.iter().collect::<Vec<_>>())
            .find(|card| card.id == id)
            .unwrap()
    }

    fn seen(id: &str, position: f64, duration: f64, played: f64) -> playing::Seen {
        playing::Seen {
            id: VideoId::parse(id).unwrap(),
            position,
            duration,
            played,
        }
    }

    #[test]
    fn what_was_seen_shows_on_the_card_and_clearing_takes_it_off() {
        let folder = Folder::new("seen");
        let (_window, session, controller) = section(&folder);
        let prefs = Preferences::default();
        session.save_video(video("aaaaaaaaaaa", "One"));
        session.save_video(video("bbbbbbbbbbb", "Two"));
        controller.open();
        controller.navigate("saved");
        session.note_watch(&prefs, &seen("aaaaaaaaaaa", 25.0, 100.0, 25.0));
        let card = card_of(&controller, "aaaaaaaaaaa");
        assert_eq!(card.progress, 0.25);
        assert!(!card.watched);
        // Sought to the end, and not seen.
        session.note_watch(&prefs, &seen("bbbbbbbbbbb", 99.0, 100.0, 2.0));
        assert!(!card_of(&controller, "bbbbbbbbbbb").watched);
        // Seen.
        session.note_watch(&prefs, &seen("aaaaaaaaaaa", 95.0, 100.0, 70.0));
        let card = card_of(&controller, "aaaaaaaaaaa");
        assert!(card.watched);
        assert_eq!(card.progress, -1.0);
        // Clear Recent goes this way.
        session.clear_marks();
        let card = card_of(&controller, "aaaaaaaaaaa");
        assert!(!card.watched);
        assert_eq!(card.progress, -1.0);
        assert_eq!(card_of(&controller, "bbbbbbbbbbb").progress, -1.0);
    }

    #[test]
    fn a_list_plays_in_the_pages_order_under_its_titles() {
        let folder = Folder::new("list");
        let (_window, session, controller) = section(&folder);
        // Most recently added first: this one shows last.
        let file = folder.0.join("Two [bbbbbbbbbbb].mp4");
        std::fs::write(&file, b"video").unwrap();
        session.set_download(&VideoId::parse("bbbbbbbbbbb").unwrap(), &file);
        for (id, title) in [("ccccccccccc", "Three"), ("bbbbbbbbbbb", "Two")] {
            session.save_video(video(id, title));
        }
        session.save_video(Video::new(VideoId::parse("-aaaaaaaaaa").unwrap()));
        controller.open();
        controller.navigate("saved");
        controller.layout(2, 240.0);
        let list = controller.page_videos();
        assert_eq!(list.len(), 3);
        let at = list
            .iter()
            .position(|video| video.as_str() == "bbbbbbbbbbb")
            .unwrap();
        let (sources, start) = controller.sources_of(&list, at);
        assert_eq!(start, at);
        assert_eq!(sources.len(), 3);
        // What it is called while it opens, and in the player's playlist.
        let url = VideoId::parse("ccccccccccc").unwrap().watch_url();
        assert!(sources.contains(&url));
        assert_eq!(session.title_of(&url).as_deref(), Some("Three"));
        // A downloaded video plays from its file.
        assert_eq!(sources[at], file.to_str().unwrap());
        assert_eq!(session.title_of(&sources[at]).as_deref(), Some("Two"));
        // One with no title yet goes under no made-up name.
        let untitled = VideoId::parse("-aaaaaaaaaa").unwrap().watch_url();
        assert_eq!(session.title_of(&untitled), None);
    }

    #[test]
    fn a_video_that_cannot_play_says_why_at_once() {
        let folder = Folder::new("cannot");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        session.save_video(video("aaaaaaaaaaa", "One"));
        controller.open();
        controller.navigate("saved");
        controller.note("x".to_owned());
        controller.dismiss_banner();
        controller.play("aaaaaaaaaaa");
        assert!(youtube.get_banner().contains("yt-dlp was not found"));
        assert!(youtube.get_banner_dismissable());
        // Nor does this come to anything for an id it didn't make.
        controller.play("../etc/passwd");
        controller.play_from("not-on-the-page");
    }

    #[test]
    fn the_file_of_a_removed_download_says_when_it_stays() {
        let folder = Folder::new("remove");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        let id = VideoId::parse("aaaaaaaaaaa").unwrap();
        let file = folder.0.join("One.mp4");
        std::fs::write(&file, b"video").unwrap();
        session.set_download(&id, &file);
        session.save_video(video("aaaaaaaaaaa", "One"));
        controller.open();
        controller.navigate("saved");
        assert!(card_of(&controller, "aaaaaaaaaaa").downloaded);
        session.set_trash(Box::new(|paths, done| {
            done(
                paths
                    .into_iter()
                    .map(|path| (path, "it won't".to_owned()))
                    .collect(),
            );
        }));
        controller.remove_download("aaaaaaaaaaa");
        assert_eq!(
            youtube.get_banner(),
            "Could not move the file to the trash: it won't"
        );
        assert!(card_of(&controller, "aaaaaaaaaaa").downloaded);
        session.set_trash(Box::new(|_, done| done(Vec::new())));
        std::fs::remove_file(&file).unwrap();
        controller.remove_download("aaaaaaaaaaa");
        assert!(!card_of(&controller, "aaaaaaaaaaa").downloaded);
    }

    #[test]
    fn a_download_that_cannot_run_says_why_at_once() {
        let folder = Folder::new("no-tool");
        let (window, session, controller) = section(&folder);
        session.save_video(video("aaaaaaaaaaa", "One"));
        controller.open();
        controller.navigate("saved");
        controller.dismiss_banner();
        controller.note("first".to_owned());
        controller.dismiss_banner();
        controller.download("aaaaaaaaaaa");
        let banner = window.global::<YouTube>().get_banner();
        assert!(banner.contains("yt-dlp was not found"), "{banner}");
        assert!(window.global::<YouTube>().get_banner_dismissable());
    }

    #[test]
    fn a_live_stream_is_not_downloaded() {
        let folder = Folder::new("live");
        let (window, session, controller) = section(&folder);
        let mut live = video("aaaaaaaaaaa", "On Air");
        live.live = Some(Live::Live);
        live.live_seen = Some(crate::settings::now() as i64);
        session.save_video(live);
        controller.open();
        controller.navigate("saved");
        controller.download("aaaaaaaaaaa");
        assert!(
            window
                .global::<YouTube>()
                .get_banner()
                .contains("once it has ended")
        );
    }

    #[test]
    fn channels_say_how_their_last_update_went() {
        let folder = Folder::new("channels");
        let (_window, session, controller) = section(&folder);
        let prefs = Preferences {
            ytdl_path: folder.0.join("no-such-yt-dlp").display().to_string(),
            ..Default::default()
        };
        let mut first = ChannelInfo::new(ChannelId::parse(B).unwrap());
        first.title = "zebra".to_owned();
        first.handle = Some("@zebra".to_owned());
        first.followers = Some(1_500);
        session.subscribe(&prefs, first);
        let mut second = ChannelInfo::new(ChannelId::parse(A).unwrap());
        second.title = "Aardvark".to_owned();
        session.subscribe(&prefs, second);
        controller.open();
        controller.navigate("channels");
        let rows: Vec<YouTubeChannel> = controller.lines.iter().map(|line| line.channel).collect();
        assert_eq!(rows[0].title, "Aardvark");
        assert_eq!(rows[1].title, "zebra");
        assert_eq!(rows[1].detail, "@zebra · 1.5K subscribers");
        assert!(rows[1].subscribed);
        // yt-dlp can't be found, which names itself on the row.
        assert!(rows[0].failure.contains("yt-dlp was not found"), "{rows:?}");
        assert!(rows[0].failure.contains("Never updated"), "{rows:?}");
    }

    #[test]
    fn a_bad_link_says_so_where_it_was_typed() {
        let folder = Folder::new("add");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        controller.open();
        controller.navigate("channels");
        controller.add_channel("https://example.com/nothing");
        assert_eq!(
            youtube.get_add_message(),
            "That isn't a channel link or an @handle."
        );
        assert!(!youtube.get_adding());
        assert!(session.channels().is_empty());
        // Nothing to find, nothing asked.
        controller.add_channel("   ");
        assert_eq!(
            youtube.get_add_message(),
            "That isn't a channel link or an @handle."
        );
    }

    #[test]
    fn an_import_from_the_section_reports_its_counts() {
        let folder = Folder::new("import");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        controller.open();
        let file = folder.0.join("list.csv");
        std::fs::write(
            &file,
            format!(
                "Channel Id,Channel Url,Channel Title\n\
                 {A},http://www.youtube.com/channel/{A},\"Aard, the\"\n\
                 nonsense,x,y\n"
            ),
        )
        .unwrap();
        controller.import_file(&file);
        assert_eq!(session.channels().len(), 1);
        assert_eq!(
            youtube.get_banner(),
            "Channels imported: 1 added, 0 already there, 1 skipped."
        );
        assert!(youtube.get_banner_dismissable());
        controller.dismiss_banner();
        assert!(youtube.get_banner().contains("yt-dlp was not found"));
    }

    #[test]
    fn a_newpipe_import_from_the_section_reports_the_same_way() {
        let folder = Folder::new("import-newpipe");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        controller.open();
        let file = folder.0.join("newpipe_subscriptions.json");
        std::fs::write(
            &file,
            format!(
                r#"{{"app_version":"0.29.1","app_version_int":1015,"subscriptions":[
                {{"service_id":0,"url":"https://www.youtube.com/channel/{A}","name":"Aard"}},
                {{"service_id":3,"url":"https://peertube.example/c/x","name":"Elsewhere"}}]}}"#
            ),
        )
        .unwrap();
        controller.import_file(&file);
        assert_eq!(session.channels().len(), 1);
        assert_eq!(
            youtube.get_banner(),
            "Channels imported: 1 added, 0 already there, 1 skipped."
        );
        std::fs::write(&file, "{\"videos\":[]}").unwrap();
        controller.import_file(&file);
        assert!(
            youtube.get_banner().contains("NewPipe exports"),
            "{}",
            youtube.get_banner()
        );
    }

    #[test]
    fn a_search_failure_names_itself_and_can_be_tried_again() {
        let folder = Folder::new("search");
        let (window, _session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        controller.open();
        controller.navigate("search");
        controller.search("  ");
        assert!(controller.search.borrow().query.is_empty());
        controller.search("anything");
        assert!(youtube.get_error().contains("yt-dlp was not found"));
        assert!(!youtube.get_loading());
        controller.retry();
        assert!(youtube.get_error().contains("yt-dlp was not found"));
    }

    /// A search as it is on its way: yt-dlp runs on a thread of its own,
    /// which the tests' session doesn't use.
    fn searching(controller: &YouTubeController, query: &str) -> Cancel {
        let cancel = Cancel::default();
        {
            let mut search = controller.search.borrow_mut();
            search.query = query.to_owned();
            search.results = None;
            search.working = Some(cancel.clone());
        }
        controller.fill(Fill::Page);
        cancel
    }

    /// Emptying the field stops a search on its way, and so does Back from
    /// its page, where it would arrive unseen; text typed over the query, or
    /// another page of the bar, leaves it coming.
    #[test]
    fn a_search_stops_once_it_is_no_longer_wanted() {
        let folder = Folder::new("search-stops");
        let (window, _session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        controller.open();
        controller.navigate("search");

        let cancel = searching(&controller, "bridge");
        assert!(youtube.get_loading());
        youtube.invoke_search_edited("bridges".into());
        assert!(!cancel.cancelled());
        youtube.invoke_search_edited("  ".into());
        assert!(cancel.cancelled());
        assert!(!youtube.get_loading());
        assert!(controller.search.borrow().query.is_empty());
        assert!(youtube.get_empty_text().contains("press Enter"));
        // Nothing to stop: the field emptied again does no harm.
        youtube.invoke_search_edited("".into());

        let cancel = searching(&controller, "bridge");
        controller.navigate("saved");
        assert!(!cancel.cancelled());
        controller.navigate("search");
        assert!(youtube.get_loading());
        youtube.invoke_back();
        assert!(cancel.cancelled());
        assert_eq!(controller.top(), Page::Feed);
        assert!(controller.search.borrow().working.is_none());

        // Back from a channel's page to Search is not leaving it.
        controller.navigate("search");
        let cancel = searching(&controller, "bridge");
        controller.pages.borrow_mut().push(
            Page::Channel(ChannelId::parse("UCabcdefghijklmnopqrstuv").unwrap()),
            0.0,
        );
        controller.back();
        assert_eq!(controller.top(), Page::Search);
        assert!(!cancel.cancelled());
    }

    #[test]
    fn one_window_leaving_leaves_another_showing() {
        let folder = Folder::new("leave");
        let (_window, session, controller) = section(&folder);
        let second_window = PlayerWindow::new().unwrap();
        let second = YouTubeController::new(
            &session,
            &second_window,
            Weak::new(),
            Box::new(|| Rc::new(Preferences::default())),
        );
        controller.open();
        // Not opened through `open`, which would run yt-dlp as found on PATH.
        session.entered();
        second.global().set_shown(true);
        controller.back();
        assert!(second.global().get_shown());
        assert!(!controller.global().get_shown());
    }

    /// A channel's line is a third as tall as a line of videos. Counted as
    /// those, the lines in sight were taken for lines far above them, and the
    /// Channels page's pictures stopped a third of the way down.
    #[test]
    fn the_lines_in_sight_go_by_the_height_of_each_kind() {
        let sight = Sight {
            top: 1200.0,
            bottom: 1600.0,
            videos: 214.0,
            heading: 34.0,
            channel: 66.0,
        };
        let channels = ["channel"; 60];
        assert_eq!(sight.lines(channels.iter().copied()), (18, 24));
        let videos = ["videos"; 60];
        assert_eq!(sight.lines(videos.iter().copied()), (5, 7));
        // A search's: channels under a heading, then its videos under another.
        let search = [
            "heading", "channel", "channel", "heading", "videos", "videos", "videos",
        ];
        let near_the_top = Sight {
            top: 150.0,
            bottom: 500.0,
            ..sight
        };
        assert_eq!(near_the_top.lines(search.iter().copied()), (2, 5));
        // Before the view has said, and with nothing to show.
        assert_eq!(Sight::default().lines(channels.iter().copied()), (0, 0));
        assert_eq!(sight.lines(std::iter::empty()), (0, 0));
        // Scrolled past the end of a list that has just got shorter.
        assert_eq!(sight.lines(channels[..5].iter().copied()), (4, 4));
    }

    #[test]
    fn channels_far_down_the_page_have_their_pictures_asked_for() {
        let folder = Folder::new("avatars");
        let (_window, session, controller) = section(&folder);
        let prefs = Preferences {
            ytdl_path: folder.0.join("no-such-yt-dlp").display().to_string(),
            ..Default::default()
        };
        let ids: Vec<String> = (0..60).map(|n| format!("UC{n:022}")).collect();
        for (n, id) in ids.iter().enumerate() {
            let mut info = ChannelInfo::new(ChannelId::parse(id).unwrap());
            info.title = format!("Channel {n:02}");
            info.avatar = Some(format!("https://yt3.ggpht.com/picture-{n}"));
            session.subscribe(&prefs, info);
        }
        controller.open();
        controller.navigate("channels");
        // Lines 18 to 24 in sight, as a window 960 wide has them at this
        // scroll: two screens each way have theirs asked for, and no more.
        controller.lines_shown(Sight {
            top: 1200.0,
            bottom: 1600.0,
            videos: 214.0,
            heading: 34.0,
            channel: 66.0,
        });
        let asked = controller.asked.borrow();
        for id in &ids[4..39] {
            assert!(asked.contains(id), "{id} wasn't asked for");
        }
        for id in &ids[39..] {
            assert!(!asked.contains(id), "{id} was asked for");
        }
    }

    /// A picture asked for while its line was near can arrive once a scroll
    /// has taken the line far away, as a drag of the scrollbar leaves many
    /// behind it. The line doesn't keep it, nor is the large picture fetched
    /// for it; it is asked for again when the line comes back near.
    #[test]
    fn a_picture_that_arrives_far_from_the_screen_is_not_kept() {
        let folder = Folder::new("late-pictures");
        let (_window, session, controller) = section(&folder);
        let fetched: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let fetching = fetched.clone();
        session.set_pictures(Box::new(move |_| {
            let fetching = fetching.clone();
            Arc::new(move |url: &str| {
                fetching.lock().unwrap().push(url.to_owned());
                Err("no pictures".to_owned())
            })
        }));
        controller.open();
        controller.search.borrow_mut().query = "words".to_owned();
        controller.search.borrow_mut().results = Some(SearchResults {
            videos: (0..120)
                .map(|n| video(&format!("v{n:010}"), &format!("Video {n}")))
                .collect(),
            channels: (0..5)
                .map(|n| {
                    let mut info =
                        ChannelInfo::new(ChannelId::parse(&format!("UC{n:022}")).unwrap());
                    info.title = format!("Channel {n}");
                    info.avatar = Some(format!("https://yt3.ggpht.com/picture-{n}"));
                    info
                })
                .collect(),
        });
        controller.navigate("search");
        controller.large.set(LARGE_PIXELS);
        let at = |top: f32| Sight {
            top,
            bottom: top + 400.0,
            videos: 214.0,
            heading: 34.0,
            channel: 66.0,
        };
        // A heading, five channels and another heading, then a video to a
        // line: "Video 0" is line 7, at the top, and "Video 92" line 99,
        // in sight 20,000 pixels down.
        let (top, lower, channel) = ("v0000000000", "v0000000092", "UC0000000000000000000000");
        controller.lines_shown(at(0.0));
        assert!(controller.asked.borrow().contains(top));
        assert!(controller.asked.borrow().contains(channel));
        controller.lines_shown(at(20_000.0));
        let picture = Image::from_rgba8(slint::SharedPixelBuffer::new(1, 1));
        controller.thumbnail_arrived(top, picture.clone());
        controller.avatar_arrived(channel, picture.clone());
        let has_picture = |id: &str| {
            controller.lines.iter().any(|line| {
                (line.channel.id == id && line.channel.image.size().width > 0)
                    || line
                        .cards
                        .iter()
                        .any(|card| card.id == id && card.image.size().width > 0)
            })
        };
        assert!(!has_picture(top), "a far card kept its picture");
        assert!(!has_picture(channel), "a far channel kept its picture");
        assert!(!controller.asked.borrow().contains(top));
        assert!(!controller.asked.borrow().contains(channel));
        // One that arrives where it is wanted is kept, and its large one is
        // fetched; the far card's large one is not.
        controller.thumbnail_arrived(lower, picture.clone());
        assert!(has_picture(lower));
        let large_url = |id: &str| VideoId::parse(id).unwrap().large_thumbnail_url();
        let start = std::time::Instant::now();
        while !fetched.lock().unwrap().contains(&large_url(lower)) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "no large picture"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(!fetched.lock().unwrap().contains(&large_url(top)));
        // Back near, they are asked for again.
        controller.lines_shown(at(0.0));
        assert!(controller.asked.borrow().contains(top));
        assert!(controller.asked.borrow().contains(channel));
    }

    /// The channel feeds say nothing of a channel's picture: what its page
    /// heard from yt-dlp is kept, if it is followed.
    #[test]
    fn a_followed_channel_keeps_what_its_page_heard() {
        let folder = Folder::new("described");
        let (_window, session, controller) = section(&folder);
        let followed = ChannelId::parse(A).unwrap();
        session.store_channel_for_a_test(&followed);
        controller.open();
        for id in [A, B] {
            controller.open_channel(id);
            let id = ChannelId::parse(id).unwrap();
            let mut info = ChannelInfo::new(id.clone());
            info.title = "Described".to_owned();
            info.avatar = Some("https://yt3.ggpht.com/picture".to_owned());
            let serial = controller.channel_serial.get();
            controller.channel_arrived(
                &id,
                serial,
                Ok(super::super::Listing {
                    channel: Some(info),
                    videos: Vec::new(),
                }),
            );
            controller.back();
        }
        let channels = session.channels();
        assert_eq!(channels.len(), 1, "one not followed isn't added");
        assert_eq!(
            channels[0].avatar.as_deref(),
            Some("https://yt3.ggpht.com/picture")
        );
        assert_eq!(channels[0].title, "Described");
    }

    fn played(path: &str, title: &str, ago: u64) -> crate::settings::HistoryEntry {
        crate::settings::HistoryEntry {
            path: path.to_owned(),
            title: title.to_owned(),
            played_at: crate::settings::now() - ago,
            duration: 125.0,
            position: 0.0,
            section: false,
        }
    }

    /// The History page is the player's history's YouTube videos, newest
    /// first: by their address, whichever way they were opened, or as a file
    /// the section downloaded, once each. Other files aren't on it. A title
    /// or a length an older entry knew is kept.
    #[test]
    fn the_history_page_shows_the_videos_played_newest_first() {
        let folder = Folder::new("history");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        let file = folder.0.join("Two [bbbbbbbbbbb].mp4");
        std::fs::write(&file, b"video").unwrap();
        let two = VideoId::parse("bbbbbbbbbbb").unwrap();
        session.set_download(&two, &file);
        session.save_video(video("ccccccccccc", "Three, as saved"));
        let watch = |id: &str| VideoId::parse(id).unwrap().watch_url();
        session.set_history(&[
            played(file.to_str().unwrap(), "Two [bbbbbbbbbbb].mp4", 60),
            played(&watch("aaaaaaaaaaa"), "One", 120),
            played("/films/a film.mkv", "a film.mkv", 180),
            played(&watch("bbbbbbbbbbb"), "Two, as played", 240),
            played(&watch("ccccccccccc"), "Three", 300),
            played(&watch("ddddddddddd"), &watch("ddddddddddd"), 360),
        ]);
        controller.open();
        controller.navigate("history");
        assert_eq!(youtube.get_page(), "history");
        assert_eq!(youtube.get_nav_current(), "history");
        assert_eq!(
            titles(&controller),
            [
                // Its file's name is no title, but it was played by its
                // address before.
                "Two, as played",
                "One",
                "Three, as saved",
                // Its address is no title either.
                "Untitled video"
            ]
        );
        assert_eq!(
            card_of(&controller, "aaaaaaaaaaa").facts,
            "Played 2 minutes ago"
        );
        assert_eq!(card_of(&controller, "aaaaaaaaaaa").duration, "2:05");
        assert!(
            youtube
                .get_list_note()
                .starts_with("4 videos, newest first.")
        );

        // The file alone is called what yt-dlp named it for; its address,
        // played last and only just loaded, has the length played before.
        let mut loaded = played(&watch("bbbbbbbbbbb"), &watch("bbbbbbbbbbb"), 0);
        loaded.duration = 0.0;
        session.set_history(&[
            loaded,
            played(file.to_str().unwrap(), "Two [bbbbbbbbbbb].mp4", 60),
        ]);
        assert_eq!(titles(&controller), ["Two"]);
        assert_eq!(card_of(&controller, "bbbbbbbbbbb").duration, "2:05");

        // Played again, it comes to the front.
        session.set_history(&[
            played(&watch("ccccccccccc"), "Three", 0),
            played(&watch("aaaaaaaaaaa"), "One", 120),
        ]);
        assert_eq!(titles(&controller), ["Three, as saved", "One"]);
    }

    /// A title from the history is someone else's words, from mpv's
    /// media-title or yt-dlp, and a downloaded file's name is yt-dlp's
    /// making from one: each is cleaned like any title the section fetches,
    /// with no direction override or line break left in it.
    #[test]
    fn the_history_pages_titles_are_cleaned() {
        let folder = Folder::new("history-cleaned");
        let (_window, session, controller) = section(&folder);
        // Windows allows no line break in a file's name; the direction mark
        // is cleaned there all the same.
        let name = if cfg!(windows) {
            "Two\u{202e} lines [bbbbbbbbbbb].mp4"
        } else {
            "Two\u{202e}\nlines [bbbbbbbbbbb].mp4"
        };
        let file = folder.0.join(name);
        std::fs::write(&file, b"video").unwrap();
        let two = VideoId::parse("bbbbbbbbbbb").unwrap();
        session.set_download(&two, &file);
        let watch = |id: &str| VideoId::parse(id).unwrap().watch_url();
        session.set_history(&[
            played(
                &watch("aaaaaaaaaaa"),
                "safe\u{202e}txt.exe\nsecond line",
                60,
            ),
            played(
                file.to_str().unwrap(),
                file.file_name().unwrap().to_str().unwrap(),
                120,
            ),
        ]);
        controller.open();
        controller.navigate("history");
        assert_eq!(
            titles(&controller),
            ["safetxt.exe second line", "Two lines"]
        );
    }

    /// Clearing the page clears its videos from the player's history and
    /// every watched mark, and leaves the rest of the history be.
    #[test]
    fn clearing_the_history_takes_the_videos_and_every_mark() {
        let folder = Folder::new("clear-history");
        let (window, session, controller) = section(&folder);
        let youtube = window.global::<YouTube>();
        let prefs = Preferences::default();
        let forgotten = Rc::new(Cell::new(0));
        let counted = forgotten.clone();
        session.on_clear_history(Box::new(move || counted.set(counted.get() + 1)));
        let watch = |id: &str| VideoId::parse(id).unwrap().watch_url();
        session.set_history(&[
            played(&watch("aaaaaaaaaaa"), "One", 60),
            played("/films/a film.mkv", "a film.mkv", 120),
        ]);
        session.note_watch(&prefs, &seen("aaaaaaaaaaa", 25.0, 100.0, 25.0));
        // Marked by hand, and not in the history.
        session.set_watched(&VideoId::parse("eeeeeeeeeee").unwrap(), true);
        controller.open();
        controller.navigate("history");
        assert_eq!(card_of(&controller, "aaaaaaaaaaa").progress, 0.25);

        controller.global().invoke_clear_history();
        assert_eq!(forgotten.get(), 1, "the app's history was asked to forget");
        assert!(titles(&controller).is_empty());
        assert!(session.history().is_empty());
        assert_eq!(session.mark(&VideoId::parse("aaaaaaaaaaa").unwrap()), None);
        assert_eq!(session.mark(&VideoId::parse("eeeeeeeeeee").unwrap()), None);
        assert_eq!(youtube.get_list_note(), "");
        assert!(
            youtube
                .get_empty_text()
                .contains("Videos you play show up here")
        );
    }

    #[test]
    fn the_history_page_says_when_no_history_is_kept() {
        let folder = Folder::new("no-history");
        i_slint_backend_testing::init_no_event_loop();
        let window = PlayerWindow::new().unwrap();
        let session = Session::with_sources(
            &folder.paths(),
            Box::new(|_, _| {
                let refused = || Box::new(Refused(Failure::Missing.into())) as Box<dyn Source>;
                (refused(), refused())
            }),
        );
        session.set_pictures(Box::new(|_| {
            Arc::new(|_: &str| Err("no pictures".to_owned()))
        }));
        let prefs = Rc::new(Preferences {
            ytdl_path: folder.0.join("no-such-yt-dlp").display().to_string(),
            record_history: false,
            ..Default::default()
        });
        let controller = YouTubeController::new(
            &session,
            &window,
            Weak::new(),
            Box::new(move || prefs.clone()),
        );
        controller.open();
        controller.navigate("history");
        assert!(
            window
                .global::<YouTube>()
                .get_empty_text()
                .contains("Remember playback history is off")
        );
    }

    /// Copy Link goes by the card's id, and nothing else becomes a link.
    #[test]
    fn copy_link_takes_only_a_videos_id() {
        let folder = Folder::new("copy-link");
        let (window, session, controller) = section(&folder);
        session.save_video(video("aaaaaaaaaaa", "One"));
        controller.open();
        controller.navigate("saved");
        // No app here to hold a clipboard: this only shows it neither fails
        // nor takes what isn't an id.
        window
            .global::<YouTube>()
            .invoke_copy_link("aaaaaaaaaaa".into());
        controller.copy_link("https://example.com/");
        assert_eq!(
            VideoId::parse("aaaaaaaaaaa").unwrap().watch_url(),
            "https://www.youtube.com/watch?v=aaaaaaaaaaa"
        );
    }

    #[test]
    fn a_changed_list_shows_in_another_window() {
        let folder = Folder::new("windows");
        let (_window, session, controller) = section(&folder);
        controller.open();
        controller.navigate("saved");
        assert!(titles(&controller).is_empty());
        session.save_video(video("aaaaaaaaaaa", "From Elsewhere"));
        assert_eq!(titles(&controller), ["From Elsewhere"]);
    }

    /// Gives the view these lines as the controller does: each placed under
    /// those above it, and only those near what the view says is in sight
    /// made. What it says goes in `sights`.
    fn show_lines(
        youtube: &YouTube,
        mut lines: Vec<YouTubeLine>,
        sights: &Rc<RefCell<Vec<YouTubeSight>>>,
    ) -> Rc<PageLines> {
        place_lines(&mut lines);
        let kinds: Vec<SharedString> = lines.iter().map(|line| line.kind.clone()).collect();
        let model = PageLines::new();
        model.set_vec(lines);
        youtube.set_lines(model.all());
        youtube.set_near_lines(model.near());
        let (drawing, seen) = (model.clone(), sights.clone());
        youtube.on_lines_shown(move |sight| {
            let (first, last) = Sight::of(&sight).lines(kinds.iter().map(SharedString::as_str));
            drawing.draw_around(first, last, pictured(first, last));
            seen.borrow_mut().push(sight);
        });
        model
    }

    /// Back to a page of lines of different heights (a search's headings,
    /// channels and lines of videos), scrolled down, the list goes where it
    /// was and then stays still. A ListView with rows of different heights
    /// placed itself from their average, which changed with the rows it made:
    /// put back each time it moved itself, it moved again, on every frame, so
    /// Slint logged "long callback/instantiation chain" and every card was made
    /// anew under the pointer, whose menus then took no clicks. At rest, a
    /// frame changes nothing, and the list tells nothing more of what is in
    /// sight.
    #[test]
    fn a_list_of_mixed_lines_comes_to_rest_where_it_was() {
        use crate::backend::testing::{count_long_chains, frame};
        use slint::LogicalSize;
        i_slint_backend_testing::init_no_event_loop();
        let long_chains = count_long_chains();
        let window = PlayerWindow::new().unwrap();
        window.window().set_size(LogicalSize::new(1280.0, 752.0));
        let youtube = window.global::<YouTube>();
        let sights = Rc::new(RefCell::new(Vec::new()));
        let heading = |title: &str| YouTubeLine {
            id: title.into(),
            kind: "heading".into(),
            title: title.into(),
            ..Default::default()
        };
        let videos = |line: usize| {
            let cards: Vec<YouTubeCard> = (0..4)
                .map(|column| YouTubeCard {
                    id: format!("v{line}{column}").into(),
                    title: format!("Video {line}.{column}").into(),
                    progress: -1.0,
                    ..Default::default()
                })
                .collect();
            YouTubeLine {
                id: format!("videos {line}").into(),
                kind: "videos".into(),
                cards: ModelRc::new(VecModel::from(cards)),
                ..Default::default()
            }
        };
        let mut search = vec![heading("Channels")];
        search.extend((0..5).map(|n| YouTubeLine {
            id: format!("channel {n}").into(),
            kind: "channel".into(),
            channel: YouTubeChannel {
                id: format!("UC{n:022}").into(),
                title: format!("Channel {n}").into(),
                ..Default::default()
            },
            ..Default::default()
        }));
        search.push(heading("Videos"));
        search.extend((0..8).map(videos));
        let saved: Vec<YouTubeLine> = (0..8).map(videos).collect();
        window.show().unwrap();
        for (page, lines) in [("search", search), ("saved", saved)] {
            youtube.set_page(page.into());
            youtube.set_nav_current(page.into());
            let kinds: Vec<SharedString> = lines.iter().map(|line| line.kind.clone()).collect();
            let _lines = show_lines(&youtube, lines, &sights);
            let mut moving = Vec::new();
            let mut misplaced = Vec::new();
            for step in 0..=40 {
                let offset = step as f32 * 40.0;
                // Playing takes the section away; it is made again when
                // playback stops, with the page's list where it was
                // scrolled to.
                youtube.set_shown(false);
                frame(window.window());
                youtube.set_scroll_offset(offset);
                youtube.set_shown(true);
                long_chains.set(0);
                frame(window.window());
                let rest = sights.borrow().last().cloned().unwrap();
                sights.borrow_mut().clear();
                for _ in 0..3 {
                    frame(window.window());
                }
                if long_chains.get() > 0 || !sights.borrow().is_empty() {
                    moving.push((offset, long_chains.get(), sights.borrow().len()));
                }
                // As far as the lines reach: the last screenful.
                let sight = Sight::of(&rest);
                let height: f32 = kinds.iter().map(|kind| sight.height(kind)).sum();
                let place = offset.min(height - (rest.bottom - rest.top));
                if (rest.top - place).abs() > 1.0 {
                    misplaced.push((offset, rest.top));
                }
            }
            assert!(
                moving.is_empty(),
                "{page}: still moving (offset, long chains in four frames, reports in \
                 the last three): {moving:?}"
            );
            assert!(misplaced.is_empty(), "{page}: not put back: {misplaced:?}");
        }
        window.hide().unwrap();
    }

    /// Something the window has made with an accessible label: where it is in
    /// the window, and where the list it is in shows, if it is in one.
    struct Made {
        label: String,
        rect: i_slint_core::lengths::LogicalRect,
        list: Option<i_slint_core::lengths::LogicalRect>,
    }

    impl Made {
        /// Whether any of it is where its list shows.
        fn on_screen(&self) -> bool {
            self.list.is_some_and(|list| {
                self.rect
                    .intersection(&list)
                    .is_some_and(|both| both.height() > 0.5 && both.width() > 0.5)
            })
        }
    }

    /// Everything the window has made with an accessible label, as far as
    /// Slint has made it: what a screen reader would find. Only what is in
    /// the page's list (see `page_list`) is in a list: the bar scrolls too,
    /// and its Channels has the name of a search's first heading.
    fn made(window: &PlayerWindow) -> Vec<Made> {
        use i_slint_core::accessibility::AccessibleStringProperty;
        use i_slint_core::item_tree::ItemRc;
        use i_slint_core::lengths::LogicalRect;
        use i_slint_core::window::WindowInner;
        let page = page_list(window);
        let root = ItemRc::new_root(WindowInner::from_pub(window.window()).component());
        let mut items: Vec<(ItemRc, Option<LogicalRect>)> = vec![(root, None)];
        let mut made = Vec::new();
        while let Some((item, list)) = items.pop() {
            let geometry = item.geometry();
            let rect = LogicalRect::new(item.map_to_window(geometry.origin), geometry.size);
            let list = if page.as_ref() == Some(&item) {
                Some(rect)
            } else {
                list
            };
            if let Some(label) = item.accessible_string_property(AccessibleStringProperty::Label)
                && !label.is_empty()
            {
                made.push(Made {
                    label: label.to_string(),
                    rect,
                    list,
                });
            }
            let mut child = item.first_child();
            while let Some(next) = child {
                child = next.next_sibling();
                items.push((next, list));
            }
        }
        made
    }

    /// The page's list: what scrolls further than anything else that
    /// scrolls (the bar, a field's text).
    fn page_list(window: &PlayerWindow) -> Option<i_slint_core::item_tree::ItemRc> {
        use i_slint_core::item_tree::ItemRc;
        use i_slint_core::items::Flickable;
        use i_slint_core::window::WindowInner;
        let root = ItemRc::new_root(WindowInner::from_pub(window.window()).component());
        let mut items = vec![root];
        let mut list: Option<(ItemRc, f32)> = None;
        while let Some(item) = items.pop() {
            if let Some(flickable) = item.downcast::<Flickable>() {
                let height = flickable.as_pin_ref().content_height().get();
                if list.as_ref().is_none_or(|(_, tallest)| height > *tallest) {
                    list = Some((item.clone(), height));
                }
            }
            let mut child = item.first_child();
            while let Some(next) = child {
                child = next.next_sibling();
                items.push(next);
            }
        }
        list.map(|(item, _)| item)
    }

    /// The page's list: where it is in the window, and how wide and tall what
    /// it scrolls is.
    fn scroller(window: &PlayerWindow) -> (i_slint_core::lengths::LogicalRect, f32, f32) {
        use i_slint_core::items::Flickable;
        use i_slint_core::lengths::LogicalRect;
        let item = page_list(window).expect("no list");
        let flickable = item.downcast::<Flickable>().unwrap();
        let flickable = flickable.as_pin_ref();
        let geometry = item.geometry();
        (
            LogicalRect::new(item.map_to_window(geometry.origin), geometry.size),
            flickable.content_width().get(),
            flickable.content_height().get(),
        )
    }

    /// A search's page, in a window 1280 wide and 752 tall: five channels
    /// under a heading, then as many videos as asked for under another, in as
    /// many lines as they take. Its cards are called "Video 0" on, and its
    /// channels "Channel 0" to "Channel 4".
    fn searched(folder: &Folder, videos: usize) -> (PlayerWindow, Rc<YouTubeController>) {
        use crate::backend::testing::frame;
        let (window, _session, controller) = section(folder);
        window
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 752.0));
        controller.open();
        controller.search.borrow_mut().query = "words".to_owned();
        controller.search.borrow_mut().results = Some(SearchResults {
            videos: (0..videos)
                .map(|n| video(&format!("v{n:010}"), &format!("Video {n}")))
                .collect(),
            channels: (0..5)
                .map(|n| {
                    let mut info =
                        ChannelInfo::new(ChannelId::parse(&format!("UC{n:022}")).unwrap());
                    info.title = format!("Channel {n}");
                    info.avatar = Some(format!("https://yt3.ggpht.com/picture-{n}"));
                    info
                })
                .collect(),
        });
        controller.navigate("search");
        window.show().unwrap();
        frame(window.window());
        (window, controller)
    }

    /// Every picture asked for arrives, as it would from the network.
    fn pictures_arrive(controller: &YouTubeController) {
        let picture = Image::from_rgba8(slint::SharedPixelBuffer::new(1, 1));
        let asked: Vec<String> = controller.asked.borrow().iter().cloned().collect();
        for id in asked {
            controller.set_card_image(&id, picture.clone());
            controller.avatar_arrived(&id, picture.clone());
        }
    }

    /// What is wrong with the pictures of the page as it is drawn: a card or
    /// channel on screen without its picture, or a line far from those on
    /// screen that kept its own. Nothing on screen at all is wrong too.
    fn pictures_wrong(window: &PlayerWindow, controller: &YouTubeController) -> Vec<String> {
        let on_screen: HashSet<String> = made(window)
            .into_iter()
            .filter(Made::on_screen)
            .map(|made| made.label)
            .collect();
        let mut wrong = Vec::new();
        let mut shown = Vec::new();
        let mut kept = Vec::new();
        for (index, line) in controller.lines.iter().enumerate() {
            let mut has = false;
            if line.kind == "heading" && on_screen.contains(line.title.as_str()) {
                shown.push(index);
            }
            if line.kind == "channel" {
                has = line.channel.image.size().width > 0;
                if on_screen.contains(line.channel.title.as_str()) {
                    shown.push(index);
                    if !has {
                        wrong.push(format!("{} has no picture", line.channel.title));
                    }
                }
            }
            for card in line.cards.iter() {
                let picture = card.image.size().width > 0;
                has |= picture;
                if on_screen.contains(card.title.as_str()) {
                    shown.push(index);
                    if !picture {
                        wrong.push(format!("{} (line {index}) has no picture", card.title));
                    }
                }
            }
            if has {
                kept.push(index);
            }
        }
        let (Some(&first), Some(&last)) = (shown.iter().min(), shown.iter().max()) else {
            return vec!["nothing on screen".to_owned()];
        };
        // As far as a line more on screen each way would reach, for a line
        // the view counts in sight with less than a pixel of it showing.
        let reach = pictured(first.saturating_sub(1), last + 1);
        for index in kept {
            if !reach.contains(&index) {
                wrong.push(format!(
                    "line {index} kept its pictures, with lines {first} to {last} on screen"
                ));
            }
        }
        wrong
    }

    /// Every card and channel on screen has its picture, on a page of lines
    /// of different heights, at each turn of the wheel and when the list
    /// comes back after playing, and the lines far from the screen give theirs
    /// up. A ListView knew where it was only from the average height of the
    /// lines it had made, so the controller was told of lines far from those
    /// on screen, and took their pictures away: on a search's page of 32
    /// videos, those at the top of the screen, from a few turns of the wheel
    /// down.
    #[test]
    fn every_card_on_screen_has_its_picture() {
        use crate::backend::testing::{count_long_chains, frame};
        use slint::platform::WindowEvent;
        let folder = Folder::new("on-screen");
        let (window, controller) = searched(&folder, 32);
        let long_chains = count_long_chains();
        let youtube = window.global::<YouTube>();
        let mut wrong = Vec::new();
        let mut check = |what: String| {
            pictures_arrive(&controller);
            frame(window.window());
            for said in pictures_wrong(&window, &controller) {
                wrong.push(format!("{what}: {said}"));
            }
        };
        check("at the top".to_owned());
        let position = slint::LogicalPosition::new(600.0, 500.0);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        for notch in 1..=20 {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position,
                    delta_x: 0.0,
                    delta_y: -120.0,
                });
            frame(window.window());
            check(format!("notch {notch}"));
        }
        // Back up again.
        for notch in 1..=20 {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position,
                    delta_x: 0.0,
                    delta_y: 120.0,
                });
            frame(window.window());
            check(format!("notch {notch} back up"));
        }
        // Playing takes the section away, and it is made again when
        // playback stops, where it was scrolled to.
        let playback = window.global::<crate::Playback>();
        for step in 0..=20 {
            let offset = step as f32 * 100.0;
            playback.set_has_media(true);
            frame(window.window());
            youtube.set_scroll_offset(offset);
            playback.set_has_media(false);
            controller.shown_again();
            for _ in 0..4 {
                frame(window.window());
            }
            check(format!("back from playing at {offset}"));
        }
        assert_eq!(long_chains.get(), 0, "long chains");
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        window.hide().unwrap();
    }

    /// Where each line of the page is drawn, from the top of the list, by its
    /// first card, heading or channel; None for one not made. The first
    /// card's title is 4 pixels down its line, a channel's row 3, and a
    /// heading's words 8.
    fn drawn_lines(window: &PlayerWindow, controller: &YouTubeController) -> Vec<Option<f32>> {
        let (list, _, _) = scroller(window);
        let mut tops: HashMap<String, f32> = HashMap::new();
        for made in made(window) {
            if made.list.is_some() {
                let top = tops.entry(made.label).or_insert(f32::MAX);
                *top = top.min(made.rect.min_y() - list.min_y());
            }
        }
        controller
            .lines
            .iter()
            .map(|line| {
                let (label, down) = match line.kind.as_str() {
                    "heading" => (line.title.to_string(), 8.0),
                    "channel" => (line.channel.title.to_string(), 3.0),
                    _ => (line.cards.row_data(0)?.title.to_string(), 4.0),
                };
                tops.get(&label).map(|top| top - down)
            })
            .collect()
    }

    /// What is wrong with where the lines are drawn, against what the view
    /// last said is in sight: each line in sight is drawn where the lines
    /// above it end, the list is as tall as its lines and no wider than it
    /// shows, and the lines made are those near the sight, within those with
    /// pictures.
    fn placing_wrong(window: &PlayerWindow, controller: &YouTubeController) -> Vec<String> {
        let sight = controller.sight.get();
        let kinds: Vec<SharedString> = controller.lines.iter().map(|line| line.kind).collect();
        let (first, last) = sight.lines(kinds.iter().map(SharedString::as_str));
        let drawn = drawn_lines(window, controller);
        let mut wrong = Vec::new();
        let mut y = -sight.top;
        let mut found = 0;
        for (index, kind) in kinds.iter().enumerate() {
            if (first..=last).contains(&index) {
                match drawn[index] {
                    Some(place) if (place - y).abs() < 0.5 => found += 1,
                    Some(place) => wrong.push(format!("line {index} drawn at {place}, not {y}")),
                    None => wrong.push(format!("line {index}, in sight, wasn't made")),
                }
            }
            y += sight.height(kind);
        }
        if found < 2 {
            wrong.push(format!("{found} lines found in sight, {first} to {last}"));
        }
        let (list, width, height) = scroller(window);
        let all: f32 = kinds.iter().map(|kind| sight.height(kind)).sum();
        if (height - all).abs() > 0.5 {
            wrong.push(format!("the list is {height} tall, its lines {all}"));
        }
        if (width - list.width()).abs() > 0.5 {
            wrong.push(format!(
                "the list is {width} wide, and shows {}",
                list.width()
            ));
        }
        if (sight.bottom - sight.top - list.height()).abs() > 0.5 {
            wrong.push(format!("{sight:?} in a list {} tall", list.height()));
        }
        let index_of: HashMap<SharedString, usize> = controller
            .lines
            .iter()
            .enumerate()
            .map(|(index, line)| (line.id, index))
            .collect();
        let near: Vec<usize> = controller
            .global()
            .get_near_lines()
            .iter()
            .map(|line| index_of[&line.id])
            .collect();
        let made = near.first().copied().unwrap_or(0)..near.last().map_or(0, |last| last + 1);
        let images = pictured(first, last);
        let next = (last + 1).min(kinds.len() - 1);
        if !(made.start <= first && next < made.end) {
            wrong.push(format!("lines {made:?} made, {first} to {last} in sight"));
        }
        if made.start < images.start || made.end > images.end {
            wrong.push(format!("lines {made:?} made, {images:?} with pictures"));
        }
        wrong
    }

    /// Each line in sight is drawn where the lines above it end, at each turn
    /// of the wheel down a long page, after the window is made narrower and
    /// wider, and when the list comes back after playing; and where the list
    /// is scrolled to is kept exactly as the wheel moved it. Every card on
    /// screen has its picture, and the lines far above give theirs up.
    #[test]
    fn the_lines_are_drawn_where_the_sight_says() {
        use crate::backend::testing::{count_long_chains, frame};
        use slint::platform::WindowEvent;
        let folder = Folder::new("drawn");
        let (window, controller) = searched(&folder, 160);
        let long_chains = count_long_chains();
        let youtube = window.global::<YouTube>();
        let mut wrong = Vec::new();
        let position = slint::LogicalPosition::new(600.0, 500.0);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        for notch in 1..=40 {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position,
                    delta_x: 0.0,
                    delta_y: -90.0,
                });
            frame(window.window());
            pictures_arrive(&controller);
            frame(window.window());
            for said in placing_wrong(&window, &controller) {
                wrong.push(format!("notch {notch}: {said}"));
            }
            for said in pictures_wrong(&window, &controller) {
                wrong.push(format!("notch {notch}: {said}"));
            }
            let offset = youtube.get_scroll_offset();
            if offset != notch as f32 * 90.0 {
                wrong.push(format!("notch {notch}: scroll-offset {offset}"));
            }
        }
        // A line far above the screen that kept its pictures is seen to. The
        // picture goes straight into the card, as set_card_image keeps none
        // so far away.
        let kinds: Vec<SharedString> = controller.lines.iter().map(|line| line.kind).collect();
        let (first, last) = controller
            .sight
            .get()
            .lines(kinds.iter().map(SharedString::as_str));
        let reach = pictured(first.saturating_sub(1), last + 1);
        let far = (0..reach.start)
            .find(|&index| kinds[index] == "videos")
            .expect("no line far above");
        let line = controller.lines.row_data(far).unwrap();
        let card = line.cards.row_data(0).unwrap();
        line.cards.set_row_data(
            0,
            YouTubeCard {
                image: Image::from_rgba8(slint::SharedPixelBuffer::new(1, 1)),
                ..card.clone()
            },
        );
        if !pictures_wrong(&window, &controller)
            .iter()
            .any(|said| said.starts_with(&format!("line {far} kept")))
        {
            wrong.push(format!("line {far}, far above, kept its pictures unseen"));
        }
        line.cards.set_row_data(0, card);
        // Back from playing, the same line is at the same place.
        let before = (controller.sight.get(), drawn_lines(&window, &controller));
        let playback = window.global::<crate::Playback>();
        playback.set_has_media(true);
        frame(window.window());
        playback.set_has_media(false);
        controller.shown_again();
        for _ in 0..4 {
            frame(window.window());
        }
        let after = (controller.sight.get(), drawn_lines(&window, &controller));
        if after.0.top != before.0.top {
            wrong.push(format!(
                "back from playing: {:?}, was {:?}",
                after.0, before.0
            ));
        }
        let kinds: Vec<SharedString> = controller.lines.iter().map(|line| line.kind).collect();
        let (first, last) = after.0.lines(kinds.iter().map(SharedString::as_str));
        for line in first..=last {
            if after.1[line] != before.1[line] {
                wrong.push(format!(
                    "back from playing: line {line} at {:?}, was at {:?}",
                    after.1[line], before.1[line]
                ));
            }
        }
        for said in placing_wrong(&window, &controller) {
            wrong.push(format!("back from playing: {said}"));
        }
        // Other widths, with other columns and lines of other heights.
        for (width, height) in [(900.0, 700.0), (1600.0, 900.0), (1280.0, 752.0)] {
            let columns = controller.columns.get();
            window
                .window()
                .set_size(slint::LogicalSize::new(width, height));
            for _ in 0..3 {
                frame(window.window());
            }
            if controller.columns.get() == columns {
                wrong.push(format!("{width} wide: still {columns} columns"));
            }
            for said in placing_wrong(&window, &controller) {
                wrong.push(format!("{width} wide: {said}"));
            }
            for said in pictures_wrong(&window, &controller) {
                if said.contains("kept") {
                    wrong.push(format!("{width} wide: {said}"));
                }
            }
        }
        // Back up to the top, where the first heading is.
        for _ in 0..80 {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position,
                    delta_x: 0.0,
                    delta_y: 120.0,
                });
            frame(window.window());
        }
        for said in placing_wrong(&window, &controller) {
            wrong.push(format!("back at the top: {said}"));
        }
        assert_eq!(long_chains.get(), 0, "long chains");
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        window.hide().unwrap();
    }

    /// Each card's title, with the line it is on.
    fn card_lines(controller: &YouTubeController) -> HashMap<String, usize> {
        controller
            .lines
            .iter()
            .enumerate()
            .flat_map(|(index, line)| {
                line.cards
                    .iter()
                    .map(move |card| (card.title.to_string(), index))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// The card the keyboard is on, if it is on one.
    fn focused_card(window: &PlayerWindow, titles: &HashMap<String, usize>) -> Option<String> {
        use i_slint_core::accessibility::AccessibleStringProperty;
        use i_slint_core::item_tree::ParentItemTraversalMode;
        use i_slint_core::window::WindowInner;
        let mut item = WindowInner::from_pub(window.window())
            .focus_item
            .borrow()
            .upgrade();
        while let Some(focused) = item {
            if let Some(label) = focused.accessible_string_property(AccessibleStringProperty::Label)
                && titles.contains_key(label.as_str())
            {
                return Some(label.to_string());
            }
            item = focused.parent_item(ParentItemTraversalMode::StopAtPopups);
        }
        None
    }

    /// Whether the keyboard is on anything in the page's list.
    fn focus_in_list(window: &PlayerWindow) -> bool {
        use i_slint_core::item_tree::ParentItemTraversalMode;
        use i_slint_core::window::WindowInner;
        let list = page_list(window);
        let mut item = WindowInner::from_pub(window.window())
            .focus_item
            .borrow()
            .upgrade();
        while let Some(focused) = item {
            if list.as_ref() == Some(&focused) {
                return true;
            }
            item = focused.parent_item(ParentItemTraversalMode::StopAtPopups);
        }
        false
    }

    /// Whether all of a card is where the page's list shows.
    fn wholly_in_sight(window: &PlayerWindow, card: &str) -> bool {
        made(window).into_iter().any(|made| {
            made.label == card
                && made.list.is_some_and(|list| {
                    made.rect.min_y() >= list.min_y() - 0.5
                        && made.rect.max_y() <= list.max_y() + 0.5
                })
        })
    }

    /// What is wrong with where the list put a card the keyboard moved to,
    /// as the list moved `by` (down the page, or up if less than nothing):
    /// a card scrolled to is 8 pixels in from the edge it came in at.
    fn margin_wrong(window: &PlayerWindow, card: &str, by: f32) -> Option<String> {
        let made = made(window).into_iter().find(|made| made.label == card)?;
        let list = made.list?;
        let margin = if by > 0.5 {
            list.max_y() - made.rect.max_y()
        } else if by < -0.5 {
            made.rect.min_y() - list.min_y()
        } else {
            return None;
        };
        ((margin - 8.0).abs() > 1.0)
            .then(|| format!("{card} is {margin} in from the edge, the list moved {by}"))
    }

    /// Presses a key, Shift held or not, and lets a frame go by. Each event
    /// reaches Slint after keep_keyboard, as winit's do.
    fn press(window: &PlayerWindow, key: slint::platform::Key, shift: bool) {
        use crate::backend::testing::frame;
        use slint::platform::{Key, WindowEvent};
        let send = |event: fn(SharedString) -> WindowEvent, key: Key| {
            crate::window::keep_keyboard(window, true);
            window.window().dispatch_event(event(key.into()));
        };
        let pressed = |text| WindowEvent::KeyPressed { text };
        let released = |text| WindowEvent::KeyReleased { text };
        if shift {
            send(pressed, Key::Shift);
        }
        send(pressed, key);
        send(released, key);
        if shift {
            send(released, Key::Shift);
        }
        frame(window.window());
    }

    /// Tab goes from card to card down a long page: each is scrolled into
    /// sight, its line is among those the controller is told are in sight,
    /// and the line after it has been made, for Tab to go on to.
    #[test]
    fn tab_goes_down_the_page_card_by_card() {
        use crate::backend::testing::count_long_chains;
        use slint::platform::Key;
        let folder = Folder::new("tab");
        let (window, controller) = searched(&folder, 160);
        let long_chains = count_long_chains();
        let titles = card_lines(&controller);
        let last_line = controller.lines.row_count() - 1;
        let mut wrong = Vec::new();
        let mut reached = 0;
        let (list, _, height) = scroller(&window);
        let end = height - list.height();
        for tab in 0..600 {
            let top = controller.sight.get().top;
            press(&window, Key::Tab, false);
            let Some(card) = focused_card(&window, &titles) else {
                continue;
            };
            let line = titles[&card];
            reached = reached.max(line);
            if !wholly_in_sight(&window, &card) {
                wrong.push(format!("tab {tab}: {card} isn't in sight"));
            }
            let moved = controller.sight.get().top;
            if moved < end - 0.5
                && let Some(said) = margin_wrong(&window, &card, moved - top)
            {
                wrong.push(format!("tab {tab}: {said}"));
            }
            let kinds: Vec<SharedString> = controller.lines.iter().map(|line| line.kind).collect();
            let (first, last) = controller
                .sight
                .get()
                .lines(kinds.iter().map(SharedString::as_str));
            if !(first..=last).contains(&line) {
                wrong.push(format!(
                    "tab {tab}: {card}, on line {line}, with {first} to {last} in sight"
                ));
            }
            let next = (line + 1).min(last_line);
            let near: Vec<SharedString> = controller
                .global()
                .get_near_lines()
                .iter()
                .map(|line| line.id)
                .collect();
            let next_id = controller.lines.row_data(next).unwrap().id;
            if !near.contains(&next_id) {
                wrong.push(format!(
                    "tab {tab}: line {next}, after {card}'s, isn't made"
                ));
            }
            if line >= 20 {
                break;
            }
        }
        assert!(reached >= 20, "Tab went only as far as line {reached}");
        assert_eq!(long_chains.get(), 0, "long chains");
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        window.hide().unwrap();
    }

    /// Scrolled down with the wheel, Tab into the list lands on a card on
    /// screen, not on a line of which only the space under its cards shows,
    /// and the card keeps the keyboard; Tab goes on from there, and Shift+Tab
    /// then goes back up past where it came in, card by card. The lines made
    /// start a screen above those in sight, and Tab went to the first of
    /// them; the list was scrolled there twice, once by Slint and once by the
    /// list, which left the card out of sight and the keyboard on nothing.
    #[test]
    fn tab_into_a_scrolled_list_lands_on_screen() {
        use crate::backend::testing::{count_long_chains, frame};
        use slint::platform::{Key, WindowEvent};
        let folder = Folder::new("tab-in");
        let (window, controller) = searched(&folder, 160);
        let long_chains = count_long_chains();
        let titles = card_lines(&controller);
        let kinds: Vec<SharedString> = controller.lines.iter().map(|line| line.kind).collect();
        let in_sight = || {
            controller
                .sight
                .get()
                .lines(kinds.iter().map(SharedString::as_str))
        };
        let position = slint::LogicalPosition::new(600.0, 500.0);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        let scroll_to = |place: f32| {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position,
                    delta_x: 0.0,
                    delta_y: controller.sight.get().top - place,
                });
            frame(window.window());
        };
        let mut wrong = Vec::new();
        // Tab into the list, from what is above it: the card it lands on,
        // and what is wrong with it. It moves the list at most half a line
        // of videos, and the margin, as Tab stops on a line only once half
        // of it shows.
        let enter = |wrong: &mut Vec<String>| -> String {
            let top = controller.sight.get().top;
            let (first, last) = in_sight();
            let mut card = None;
            for _ in 0..40 {
                press(&window, Key::Tab, false);
                if let Some(found) = focused_card(&window, &titles) {
                    card = Some(found);
                    break;
                }
            }
            let Some(card) = card else {
                panic!("Tab never reached a card, with lines {first} to {last} in sight");
            };
            let what = format!("at {top}");
            let line = titles[&card];
            if !(first..=last).contains(&line) {
                wrong.push(format!(
                    "{what}: {card}, on line {line}, with {first} to {last} in sight"
                ));
            }
            let moved = (controller.sight.get().top - top).abs();
            let half = controller.sight.get().height("videos") / 2.0 + 8.0;
            if moved > half {
                wrong.push(format!("{what}: the list moved {moved}, more than {half}"));
            }
            card
        };
        // With a sliver of a line of videos showing at the top: the space
        // under its cards.
        let videos = controller.sight.get().height("videos");
        let above: f32 = kinds
            .iter()
            .take_while(|kind| *kind != "videos")
            .map(|kind| controller.sight.get().height(kind))
            .sum();
        for lines in [3.0, 6.0, 11.0] {
            scroll_to(above + lines * videos - 10.0);
            enter(&mut wrong);
            // Back out of the list, up the page.
            for _ in 0..80 {
                press(&window, Key::Tab, true);
                if !focus_in_list(&window) {
                    break;
                }
            }
            assert!(!focus_in_list(&window), "Shift+Tab never left the list");
        }
        scroll_to(3600.0);
        let screen = controller.sight.get().bottom - controller.sight.get().top;
        let (first, _) = in_sight();
        let card = enter(&mut wrong);
        let line = titles[&card];
        for _ in 0..3 {
            frame(window.window());
        }
        if focused_card(&window, &titles).as_deref() != Some(card.as_str()) {
            wrong.push(format!("{card} lost the keyboard"));
        }
        if !wholly_in_sight(&window, &card) {
            wrong.push(format!("{card} isn't in sight"));
        }
        // On down, then back up past where it came in.
        let mut lowest = line;
        for (shift, presses) in [(false, 12), (true, 40)] {
            let mut previous = titles[&focused_card(&window, &titles).unwrap()];
            for step in 0..presses {
                let top = controller.sight.get().top;
                press(&window, Key::Tab, shift);
                let what = format!("{} {step}", if shift { "shift+tab" } else { "tab" });
                let Some(card) = focused_card(&window, &titles) else {
                    wrong.push(format!("{what}: on no card"));
                    break;
                };
                let line = titles[&card];
                lowest = lowest.min(line);
                if !wholly_in_sight(&window, &card) {
                    wrong.push(format!("{what}: {card} isn't in sight"));
                }
                let moved = controller.sight.get().top;
                if moved > 0.5
                    && let Some(said) = margin_wrong(&window, &card, moved - top)
                {
                    wrong.push(format!("{what}: {said}"));
                }
                if (shift && line > previous) || (!shift && line < previous) {
                    wrong.push(format!(
                        "{what}: {card}, on line {line}, after line {previous}"
                    ));
                }
                previous = line;
            }
        }
        if lowest >= first {
            wrong.push(format!(
                "Shift+Tab went up only to line {lowest}, with {first} in sight at first"
            ));
        }
        // Scrolled on far enough that the card with the keyboard is no longer
        // made: Tab comes back into the list at most a line from those in
        // sight.
        for _ in 0..30 {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position,
                    delta_x: 0.0,
                    delta_y: -120.0,
                });
            frame(window.window());
        }
        let top = controller.sight.get().top;
        let (first, last) = in_sight();
        let mut card = None;
        for tab in 0..40 {
            press(&window, Key::Tab, false);
            if let Some(found) = focused_card(&window, &titles) {
                card = Some((tab, found));
                break;
            }
        }
        match card {
            None => wrong.push(format!(
                "scrolled on: Tab never reached a card, with lines {first} to {last} in sight"
            )),
            Some((tab, card)) => {
                let line = titles[&card];
                if line + 1 < first || line > last + 1 {
                    wrong.push(format!(
                        "scrolled on, tab {tab}: {card}, on line {line}, with {first} to \
                         {last} in sight before"
                    ));
                }
                let moved = (controller.sight.get().top - top).abs();
                if moved > screen {
                    wrong.push(format!(
                        "scrolled on, tab {tab}: the list moved {moved}, a screen is {screen}"
                    ));
                }
                if !wholly_in_sight(&window, &card) {
                    wrong.push(format!("scrolled on, tab {tab}: {card} isn't in sight"));
                }
            }
        }
        assert_eq!(long_chains.get(), 0, "long chains");
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        window.hide().unwrap();
    }

    /// Scrolled to the end of a list in a narrow window, which is then made
    /// wide, so that more cards go in a line and the list gets shorter: the
    /// list stays within its lines, with its last ones on screen and their
    /// pictures. Left where it was, past its new end, it showed nothing.
    #[test]
    fn widened_at_the_end_the_list_shows_its_last_lines() {
        use crate::backend::testing::{count_long_chains, frame};
        use slint::platform::WindowEvent;
        let folder = Folder::new("widened");
        let (window, controller) = searched(&folder, 32);
        let long_chains = count_long_chains();
        let mut wrong = Vec::new();
        for (narrow, wide) in [
            ((650.0, 900.0), (1800.0, 1000.0)),
            ((900.0, 700.0), (1600.0, 700.0)),
        ] {
            window
                .window()
                .set_size(slint::LogicalSize::new(narrow.0, narrow.1));
            for _ in 0..3 {
                frame(window.window());
            }
            let position = slint::LogicalPosition::new(narrow.0 / 2.0, narrow.1 / 2.0);
            window
                .window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            for _ in 0..60 {
                window
                    .window()
                    .dispatch_event(WindowEvent::PointerScrolled {
                        position,
                        delta_x: 0.0,
                        delta_y: -120.0,
                    });
                frame(window.window());
            }
            let columns = controller.columns.get();
            window
                .window()
                .set_size(slint::LogicalSize::new(wide.0, wide.1));
            for _ in 0..3 {
                frame(window.window());
            }
            pictures_arrive(&controller);
            frame(window.window());
            let what = format!("{} to {} wide", narrow.0, wide.0);
            if controller.columns.get() <= columns {
                wrong.push(format!("{what}: still {columns} columns"));
            }
            let kinds: Vec<SharedString> = controller.lines.iter().map(|line| line.kind).collect();
            let (_, last) = controller
                .sight
                .get()
                .lines(kinds.iter().map(SharedString::as_str));
            if last != kinds.len() - 1 {
                wrong.push(format!(
                    "{what}: line {last} last in sight, of {}",
                    kinds.len()
                ));
            }
            for said in placing_wrong(&window, &controller) {
                wrong.push(format!("{what}: {said}"));
            }
            for said in pictures_wrong(&window, &controller) {
                wrong.push(format!("{what}: {said}"));
            }
        }
        assert_eq!(long_chains.get(), 0, "long chains");
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        window.hide().unwrap();
    }

    /// How much of something the window has made shows where its list does,
    /// from nothing to all of it.
    fn showing(window: &PlayerWindow, label: &str) -> f32 {
        made(window)
            .into_iter()
            .find(|made| made.label == label && made.list.is_some())
            .map_or(0.0, |made| {
                let list = made.list.unwrap();
                let shows =
                    made.rect.max_y().min(list.max_y()) - made.rect.min_y().max(list.min_y());
                (shows.max(0.0) / made.rect.height()).min(1.0)
            })
    }

    /// Whether what has the keyboard knows it, and shows its ring.
    fn keyboard_shows(window: &PlayerWindow) -> bool {
        use i_slint_core::items::FocusScope;
        use i_slint_core::window::WindowInner;
        WindowInner::from_pub(window.window())
            .focus_item
            .borrow()
            .upgrade()
            .and_then(|item| {
                item.downcast::<FocusScope>()
                    .map(|scope| scope.as_pin_ref().has_focus())
            })
            .unwrap_or(false)
    }

    /// In a window so short that a card is taller than the list shows, Tab
    /// goes on from the channels to the cards, and from card to card, each
    /// with some of it on screen. Slint scrolls nothing to an item taller
    /// than a Flickable shows, and the list only left a margin: the card
    /// stayed out of sight and lost the keyboard with the next key.
    #[test]
    fn tab_in_a_short_window_goes_on_to_the_cards() {
        use crate::backend::testing::frame;
        use slint::platform::{Key, WindowEvent};
        let folder = Folder::new("tab-short");
        let (window, controller) = searched(&folder, 40);
        let titles = card_lines(&controller);
        let position = slint::LogicalPosition::new(600.0, 200.0);
        let mut wrong = Vec::new();
        for height in [300.0, 380.0] {
            window
                .window()
                .set_size(slint::LogicalSize::new(1280.0, height));
            frame(window.window());
            // From the top of the list.
            window
                .window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            for _ in 0..60 {
                window
                    .window()
                    .dispatch_event(WindowEvent::PointerScrolled {
                        position,
                        delta_x: 0.0,
                        delta_y: 120.0,
                    });
                frame(window.window());
            }
            let mut cards: Vec<String> = Vec::new();
            for tab in 0..80 {
                press(&window, Key::Tab, false);
                match focused_card(&window, &titles) {
                    Some(card) => {
                        if showing(&window, &card) < 0.1 {
                            wrong.push(format!("{height} tall, tab {tab}: {card} isn't on screen"));
                        }
                        cards.push(card);
                    }
                    None if !cards.is_empty() => {
                        wrong.push(format!(
                            "{height} tall, tab {tab}: the keyboard left the cards after {}",
                            cards[cards.len() - 1]
                        ));
                        break;
                    }
                    None => {}
                }
                if cards.len() == 40 {
                    break;
                }
            }
            let expected: Vec<String> = (0..40).map(|n| format!("Video {n}")).collect();
            if cards != expected {
                wrong.push(format!("{height} tall: Tab went to {cards:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        window.hide().unwrap();
    }

    /// In a window as short as it goes, Tab and Shift+Tab go round from the
    /// bar into a search's list, to its channels. The heading over them
    /// takes no Tab, and the first channel showed less than the half of the
    /// list it had to: nothing in the list took Tab, and the keyboard went
    /// round the bar alone.
    #[test]
    fn tab_in_the_shortest_window_goes_into_the_list() {
        use crate::backend::testing::frame;
        use slint::platform::Key;
        let folder = Folder::new("tab-shortest");
        let (window, controller) = searched(&folder, 40);
        window
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 220.0));
        frame(window.window());
        let channels: HashMap<String, usize> = controller
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.kind == "channel")
            .map(|(index, line)| (line.channel.title.to_string(), index))
            .collect();
        let mut wrong = Vec::new();
        for shift in [false, true] {
            let mut left = false;
            let mut reached = false;
            for _ in 0..40 {
                press(&window, Key::Tab, shift);
                let on = focused_card(&window, &channels).is_some();
                if on && left {
                    reached = true;
                    break;
                }
                left |= !on;
            }
            if !reached {
                wrong.push(format!("Shift held {shift}: no channel took the keyboard"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        window.hide().unwrap();
    }

    /// Scrolled with the wheel until less than half of the card with the
    /// keyboard shows, the card has the keyboard back once its menu closes
    /// and once the window is active again, wholly in sight, from either
    /// edge of the list, and Tab goes on to the next. Only lines at least
    /// half in sight take Tab while the keyboard isn't on one, and the
    /// card's focus scope was disabled for it: its menu opening took the
    /// keyboard off it, which it then refused back, so it went to the bar.
    /// Slint scrolls nothing for the window coming back, and the list,
    /// taking it to have, moved 8 pixels and left the card out of sight.
    #[test]
    fn a_card_mostly_out_of_sight_has_the_keyboard_back() {
        use crate::backend::testing::frame;
        use slint::platform::{Key, WindowEvent};
        let folder = Folder::new("keys-back");
        let (window, controller) = searched(&folder, 160);
        let titles = card_lines(&controller);
        let position = slint::LogicalPosition::new(600.0, 500.0);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        let wheel = |delta_y: f32| {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position,
                    delta_x: 0.0,
                    delta_y,
                });
            frame(window.window());
        };
        for _ in 0..20 {
            wheel(-120.0);
        }
        let mut card = None;
        for _ in 0..40 {
            press(&window, Key::Tab, false);
            card = focused_card(&window, &titles);
            if card.is_some() {
                break;
            }
        }
        let card = card.expect("Tab never reached a card");
        let next = format!(
            "Video {}",
            card["Video ".len()..].parse::<usize>().unwrap() + 1
        );
        // Less than half of it showing, at the bottom of the list as the
        // wheel goes up the page, or at the top as it goes down.
        let mostly_out = |delta_y: f32| {
            for _ in 0..40 {
                if showing(&window, &card) < 0.5 {
                    break;
                }
                wheel(delta_y);
            }
            let shows = showing(&window, &card);
            assert!(shows > 0.0 && shows < 0.5, "{card} shows {shows}");
        };
        let mut wrong = Vec::new();
        let mut keys_back = |when: &str| {
            let after = focused_card(&window, &titles);
            if after.as_deref() != Some(card.as_str()) || !keyboard_shows(&window) {
                wrong.push(format!(
                    "{when}: the keyboard is on {after:?}, shown {}",
                    keyboard_shows(&window)
                ));
            } else if !wholly_in_sight(&window, &card) {
                wrong.push(format!("{when}: {card} shows {}", showing(&window, &card)));
            }
        };
        mostly_out(30.0);
        press(&window, Key::Menu, false);
        press(&window, Key::Escape, false);
        keys_back("its menu closed");
        for (delta_y, edge) in [(30.0, "bottom"), (-30.0, "top")] {
            mostly_out(delta_y);
            window
                .window()
                .dispatch_event(WindowEvent::WindowActiveChanged(false));
            frame(window.window());
            window
                .window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));
            frame(window.window());
            keys_back(&format!("the window active again, from the {edge}"));
        }
        press(&window, Key::Tab, false);
        let after = focused_card(&window, &titles);
        if after.as_deref() != Some(next.as_str()) {
            wrong.push(format!(
                "then Tab: the keyboard is on {after:?}, not {next}"
            ));
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        window.hide().unwrap();
    }

    /// The card with the keyboard made again for more columns, Tab comes
    /// back into the list on screen. Slint says nothing when the item with
    /// its focus goes, so the list went on taking the keyboard to be on one
    /// of its cards, every line made took Tab, and Tab went to the first of
    /// them, a screen above those in sight.
    #[test]
    fn tab_after_the_card_with_the_keyboard_is_gone_lands_on_screen() {
        use crate::backend::testing::frame;
        use i_slint_core::window::WindowInner;
        use slint::platform::{Key, WindowEvent};
        let folder = Folder::new("keys-gone");
        let (window, controller) = searched(&folder, 160);
        let position = slint::LogicalPosition::new(600.0, 500.0);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        for _ in 0..20 {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position,
                    delta_x: 0.0,
                    delta_y: -120.0,
                });
            frame(window.window());
        }
        let titles = card_lines(&controller);
        for _ in 0..40 {
            press(&window, Key::Tab, false);
            if focused_card(&window, &titles).is_some() {
                break;
            }
        }
        assert!(
            focused_card(&window, &titles).is_some(),
            "Tab reached no card"
        );
        let columns = controller.columns.get();
        window
            .window()
            .set_size(slint::LogicalSize::new(1700.0, 752.0));
        for _ in 0..3 {
            frame(window.window());
        }
        assert!(
            controller.columns.get() > columns,
            "still {columns} columns"
        );
        let gone = WindowInner::from_pub(window.window())
            .focus_item
            .borrow()
            .upgrade()
            .is_none();
        assert!(gone, "the card with the keyboard is still there");
        let titles = card_lines(&controller);
        let kinds: Vec<SharedString> = controller.lines.iter().map(|line| line.kind).collect();
        let (first, last) = controller
            .sight
            .get()
            .lines(kinds.iter().map(SharedString::as_str));
        let top = controller.sight.get().top;
        let screen = controller.sight.get().bottom - top;
        let mut card = None;
        for _ in 0..40 {
            press(&window, Key::Tab, false);
            card = focused_card(&window, &titles);
            if card.is_some() {
                break;
            }
        }
        let card = card.expect("Tab never reached a card");
        let line = titles[&card];
        let moved = (controller.sight.get().top - top).abs();
        assert!(
            line + 1 >= first && line <= last + 1 && moved <= screen,
            "{card}, on line {line}, with {first} to {last} in sight before; the list \
             moved {moved}, a screen is {screen}"
        );
        window.hide().unwrap();
    }

    /// Tab goes down a Channels page row by row, to each channel and then
    /// its Subscribe, each wholly in sight, past those on screen at first.
    /// Each Subscribe says that the keyboard is on the list as its row does:
    /// without it, the next row, less than half in sight, didn't take Tab,
    /// and the keyboard left the list.
    #[test]
    fn tab_goes_down_the_channels_page_row_by_row() {
        use crate::backend::testing::frame;
        use slint::platform::Key;
        let folder = Folder::new("tab-channels");
        let (window, session, controller) = section(&folder);
        window
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 752.0));
        let prefs = Preferences {
            ytdl_path: folder.0.join("no-such-yt-dlp").display().to_string(),
            ..Default::default()
        };
        for n in 0..40 {
            let mut info = ChannelInfo::new(ChannelId::parse(&format!("UC{n:022}")).unwrap());
            info.title = format!("Channel {n:02}");
            session.subscribe(&prefs, info);
        }
        controller.open();
        controller.navigate("channels");
        window.show().unwrap();
        frame(window.window());
        let titles: HashMap<String, usize> = controller
            .lines
            .iter()
            .enumerate()
            .map(|(index, line)| (line.channel.title.to_string(), index))
            .collect();
        let mut stops: Vec<usize> = Vec::new();
        let mut wrong = Vec::new();
        for tab in 0..200 {
            press(&window, Key::Tab, false);
            let Some(channel) = focused_card(&window, &titles) else {
                if !stops.is_empty() {
                    wrong.push(format!("tab {tab}: the keyboard left the list"));
                    break;
                }
                continue;
            };
            if !wholly_in_sight(&window, &channel) {
                wrong.push(format!("tab {tab}: {channel} isn't wholly in sight"));
            }
            stops.push(titles[&channel]);
            if stops.len() == 60 {
                break;
            }
        }
        let expected: Vec<usize> = (0..30).flat_map(|line| [line, line]).collect();
        if stops != expected {
            wrong.push(format!("Tab stopped on the lines {stops:?}"));
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        window.hide().unwrap();
    }

    /// On a channel's page scrolled down, Tab and Shift+Tab among what is
    /// above the list (its Subscribe and the like) leave the list where it
    /// is: they take the keyboard as a card does, and the list moved 8
    /// pixels for each.
    #[test]
    fn what_is_above_the_list_moves_it_not() {
        use crate::backend::testing::frame;
        use slint::platform::{Key, WindowEvent};
        let folder = Folder::new("above-list");
        let (window, _session, controller) = section(&folder);
        window
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 752.0));
        controller.open();
        controller.open_channel(A);
        let id = ChannelId::parse(A).unwrap();
        let mut info = ChannelInfo::new(id.clone());
        info.title = "Channel".to_owned();
        let serial = controller.channel_serial.get();
        controller.channel_arrived(
            &id,
            serial,
            Ok(super::super::Listing {
                channel: Some(info),
                videos: (0..80)
                    .map(|n| video(&format!("v{n:010}"), &format!("Video {n}")))
                    .collect(),
            }),
        );
        window.show().unwrap();
        frame(window.window());
        let titles = card_lines(&controller);
        let position = slint::LogicalPosition::new(600.0, 500.0);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        for _ in 0..8 {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position,
                    delta_x: 0.0,
                    delta_y: -120.0,
                });
            frame(window.window());
        }
        // Presses Tab or Shift+Tab, and says whether the keyboard is then in
        // the list, and how far the list moved.
        let tab = |shift: bool| {
            let top = controller.sight.get().top;
            press(&window, Key::Tab, shift);
            (focus_in_list(&window), controller.sight.get().top - top)
        };
        let mut moves = Vec::new();
        // Into the list from the top, back out of it and on up, and back in.
        for (shift, most, until_in) in [
            (false, 60, Some(true)),
            (true, 60, Some(false)),
            (true, 2, None),
            (false, 60, Some(true)),
        ] {
            for _ in 0..most {
                let (in_list, moved) = tab(shift);
                if !in_list {
                    moves.push(moved);
                }
                if until_in == Some(in_list) {
                    break;
                }
            }
        }
        assert!(
            focused_card(&window, &titles).is_some(),
            "Tab reached no card"
        );
        assert!(
            moves.len() > 4,
            "the keyboard was out of the list only {moves:?}"
        );
        assert!(
            moves.iter().all(|moved| moved.abs() < 0.5),
            "the keyboard out of the list moved it {moves:?}"
        );
        window.hide().unwrap();
    }
}
