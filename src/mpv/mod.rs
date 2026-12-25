//! A small safe wrapper over the parts of libmpv's client API Patina uses.

pub mod ffi;
mod node;
pub mod render;

pub use node::Node;

use std::ffi::{CString, c_char, c_int, c_void};
use std::fmt;
use std::ptr::NonNull;
use std::sync::Mutex;

/// An mpv API error code with a description of what was being done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: i32,
    pub context: String,
}

impl Error {
    fn new(code: c_int, context: impl Into<String>) -> Self {
        Self {
            code,
            context: context.into(),
        }
    }

    pub fn description(&self) -> String {
        error_string(self.code)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.context.is_empty() {
            f.write_str(&self.description())
        } else {
            write!(f, "{}: {}", self.context, self.description())
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// The text mpv gives an error code.
/// Which libmpv this is, for `patina --version`: where it was loaded from,
/// its mpv version, and whether it can run Patina (Lua is what provides the
/// `osc` option Patina switches off). Starts and stops a headless core, so
/// it also proves the library and everything it links load.
pub fn describe() -> std::result::Result<String, String> {
    let builder = Mpv::builder()?;
    for (name, value) in [
        ("vo", "null"),
        ("ao", "null"),
        ("config", "no"),
        ("terminal", "no"),
    ] {
        builder
            .set_option(name, value)
            .map_err(|error| error.to_string())?;
    }
    let lua = builder.set_option("osc", false).is_ok();
    let mpv = builder.initialize().map_err(|error| error.to_string())?;
    let version = mpv
        .get_property("mpv-version")
        .ok()
        .and_then(|node| node.as_str().map(str::to_owned))
        .unwrap_or_else(|| "mpv".into());
    let path = ffi::loaded_from()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    Ok(format!(
        "{version}{} ({path})",
        if lua { "" } else { ", without Lua" }
    ))
}

pub fn error_string(code: i32) -> String {
    match ffi::api() {
        // SAFETY: mpv_error_string accepts any value and returns a static string.
        Ok(api) => unsafe { node::string_from_ptr((api.mpv_error_string)(code)) },
        Err(_) => format!("mpv error {code}"),
    }
}

fn check(code: c_int, context: impl FnOnce() -> String) -> Result<()> {
    if code >= 0 {
        Ok(())
    } else {
        Err(Error::new(code, context()))
    }
}

fn cstring(value: &str) -> Result<CString> {
    CString::new(value).map_err(|_| Error::new(-4, format!("{value:?} contains a NUL byte")))
}

/// A value for an option or property.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    String(String),
    Flag(bool),
    Int(i64),
    Double(f64),
    /// A list of strings, as string-list options take.
    List(Vec<String>),
    /// Keys and their values, as key-value list options take: set as a
    /// string, a value holding a comma or an equals sign would be misread.
    Map(Vec<(String, String)>),
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Value::String(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Value::String(value)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Value::Flag(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Value::Int(value)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Value::Double(value)
    }
}

/// A value that must not reach a log or an error message: a header
/// carrying a sign-in's token. The setters put the value they failed to
/// set into their errors, which `Mpv::set_property_secret` doesn't, and
/// Debug shows only that there is one.
#[derive(Clone, PartialEq)]
pub struct Secret(pub Value);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(hidden)")
    }
}

/// Calls `f` with the value in the representation mpv's setters expect.
fn with_raw_value<R>(
    value: &Value,
    f: impl FnOnce(ffi::mpv_format, *mut c_void) -> R,
) -> Result<R> {
    Ok(match value {
        Value::String(text) => {
            let text = cstring(text)?;
            let mut ptr = text.as_ptr();
            f(ffi::MPV_FORMAT_STRING, (&raw mut ptr).cast())
        }
        Value::Flag(flag) => {
            let mut flag = c_int::from(*flag);
            f(ffi::MPV_FORMAT_FLAG, (&raw mut flag).cast())
        }
        Value::Int(int) => {
            let mut int = *int;
            f(ffi::MPV_FORMAT_INT64, (&raw mut int).cast())
        }
        Value::Double(double) => {
            let mut double = *double;
            f(ffi::MPV_FORMAT_DOUBLE, (&raw mut double).cast())
        }
        Value::List(items) => {
            let items = items
                .iter()
                .map(|item| cstring(item))
                .collect::<Result<Vec<_>>>()?;
            let mut values: Vec<ffi::mpv_node> = items
                .iter()
                .map(|item| ffi::mpv_node {
                    u: ffi::mpv_node_u {
                        string: item.as_ptr().cast_mut(),
                    },
                    format: ffi::MPV_FORMAT_STRING,
                })
                .collect();
            let mut list = ffi::mpv_node_list {
                num: c_int::try_from(values.len()).unwrap_or(c_int::MAX),
                values: values.as_mut_ptr(),
                keys: std::ptr::null_mut(),
            };
            let mut node = ffi::mpv_node {
                u: ffi::mpv_node_u {
                    list: &raw mut list,
                },
                format: ffi::MPV_FORMAT_NODE_ARRAY,
            };
            f(ffi::MPV_FORMAT_NODE, (&raw mut node).cast())
        }
        Value::Map(entries) => {
            let keys = entries
                .iter()
                .map(|(key, _)| cstring(key))
                .collect::<Result<Vec<_>>>()?;
            let items = entries
                .iter()
                .map(|(_, value)| cstring(value))
                .collect::<Result<Vec<_>>>()?;
            let mut keys: Vec<*mut c_char> =
                keys.iter().map(|key| key.as_ptr().cast_mut()).collect();
            let mut values: Vec<ffi::mpv_node> = items
                .iter()
                .map(|item| ffi::mpv_node {
                    u: ffi::mpv_node_u {
                        string: item.as_ptr().cast_mut(),
                    },
                    format: ffi::MPV_FORMAT_STRING,
                })
                .collect();
            let mut list = ffi::mpv_node_list {
                num: c_int::try_from(values.len()).unwrap_or(c_int::MAX),
                values: values.as_mut_ptr(),
                keys: keys.as_mut_ptr(),
            };
            let mut node = ffi::mpv_node {
                u: ffi::mpv_node_u {
                    list: &raw mut list,
                },
                format: ffi::MPV_FORMAT_NODE_MAP,
            };
            f(ffi::MPV_FORMAT_NODE, (&raw mut node).cast())
        }
    })
}

/// A NULL-terminated argument vector for mpv commands.
struct Args {
    _owned: Vec<CString>,
    pointers: Vec<*const c_char>,
}

impl Args {
    fn new(args: &[&str]) -> Result<Self> {
        let owned = args
            .iter()
            .map(|arg| cstring(arg))
            .collect::<Result<Vec<_>>>()?;
        let mut pointers: Vec<*const c_char> = owned.iter().map(|arg| arg.as_ptr()).collect();
        pointers.push(std::ptr::null());
        Ok(Self {
            _owned: owned,
            pointers,
        })
    }

    fn as_mut_ptr(&mut self) -> *mut *const c_char {
        self.pointers.as_mut_ptr()
    }
}

/// Options whose values may carry proxy passwords, HTTP auth headers, or
/// yt-dlp credentials that must stay out of error messages, logs, and the
/// Inspector's Watch tab.
pub fn is_secret_option(name: &str) -> bool {
    const LIST_SUFFIXES: &[&str] = &[
        "-append", "-add", "-pre", "-set", "-remove", "-del", "-clr", "-toggle",
    ];
    name.trim().split('/').any(|part| {
        if part.eq_ignore_ascii_case("http-proxy") {
            return true;
        }
        let lower = part.to_ascii_lowercase();
        let base = LIST_SUFFIXES
            .iter()
            .find_map(|suffix| lower.strip_suffix(suffix))
            .unwrap_or(&lower);
        matches!(base, "ytdl-raw-options" | "http-header-fields")
    })
}

/// An mpv core that has not been initialized yet; options are set here.
pub struct Builder {
    mpv: Mpv,
}

impl Builder {
    pub fn set_option(&self, name: &str, value: impl Into<Value>) -> Result<()> {
        let value = value.into();
        let cname = cstring(name)?;
        let secret = is_secret_option(name);
        let context = || {
            if secret {
                format!("option {name} (the value is hidden)")
            } else {
                format!("option {name}={value:?}")
            }
        };
        let code = with_raw_value(&value, |format, data| {
            // SAFETY: the handle is valid; `data` points to a value of `format`
            // that outlives the call, and mpv copies it.
            unsafe { (self.mpv.api.mpv_set_option)(self.mpv.ptr(), cname.as_ptr(), format, data) }
        })
        .map_err(|error| {
            if secret {
                Error::new(error.code, context())
            } else {
                error
            }
        })?;
        check(code, context)
    }

    pub fn initialize(self) -> Result<Mpv> {
        // SAFETY: valid, not yet initialized handle.
        let code = unsafe { (self.mpv.api.mpv_initialize)(self.mpv.ptr()) };
        check(code, || "initializing mpv".to_owned())?;
        Ok(self.mpv)
    }
}

/// An initialized mpv core.
///
/// libmpv's client API is thread-safe, so `Mpv` can be shared between threads.
/// Only `wait_event` has an extra rule (one caller at a time), which an
/// internal lock enforces.
pub struct Mpv {
    handle: NonNull<ffi::mpv_handle>,
    api: &'static ffi::Api,
    event_lock: Mutex<()>,
    /// The level of log messages asked for, which `set_property_secret`
    /// lowers while it sets a secret; held meanwhile.
    log_level: Mutex<String>,
}

// SAFETY: every mpv_handle function used here is documented as thread-safe;
// the one exception, mpv_wait_event, is serialized by `event_lock`.
unsafe impl Send for Mpv {}
// SAFETY: see above.
unsafe impl Sync for Mpv {}

impl Mpv {
    /// Creates a new core. Set options on the builder, then initialize it.
    pub fn builder() -> std::result::Result<Builder, String> {
        let api = ffi::api()?;
        // mpv parses numbers using the C locale; a different LC_NUMERIC breaks
        // option parsing. Rust programs never call setlocale themselves, so the
        // process stays in the "C" locale mpv requires.
        // SAFETY: mpv_create has no preconditions.
        let handle = unsafe { (api.mpv_create)() };
        let handle = NonNull::new(handle).ok_or("mpv_create failed (out of memory?)")?;
        Ok(Builder {
            mpv: Mpv {
                handle,
                api,
                event_lock: Mutex::new(()),
                log_level: Mutex::new("no".to_owned()),
            },
        })
    }

    fn ptr(&self) -> *mut ffi::mpv_handle {
        self.handle.as_ptr()
    }

    pub(crate) fn api(&self) -> &'static ffi::Api {
        self.api
    }

    pub(crate) fn raw(&self) -> *mut ffi::mpv_handle {
        self.ptr()
    }

    /// Runs a command and waits for it to finish.
    pub fn command(&self, args: &[&str]) -> Result<()> {
        let mut argv = Args::new(args)?;
        // SAFETY: valid handle and NULL-terminated argument vector.
        let code = unsafe { (self.api.mpv_command)(self.ptr(), argv.as_mut_ptr()) };
        check(code, || args.join(" "))
    }

    /// Queues a command without waiting. The outcome arrives later as an
    /// [`Event::CommandReply`] carrying `userdata`.
    pub fn command_async(&self, userdata: u64, args: &[&str]) -> Result<()> {
        let mut argv = Args::new(args)?;
        // SAFETY: valid handle and argument vector; mpv copies the arguments.
        let code = unsafe { (self.api.mpv_command_async)(self.ptr(), userdata, argv.as_mut_ptr()) };
        check(code, || args.join(" "))
    }

    /// Sets a property without waiting; the reply arrives as
    /// [`Event::SetPropertyReply`].
    pub fn set_property_async(
        &self,
        userdata: u64,
        name: &str,
        value: impl Into<Value>,
    ) -> Result<()> {
        let value = value.into();
        let cname = cstring(name)?;
        let secret = is_secret_option(name);
        let context = || {
            if secret {
                format!("setting {name} (the value is hidden)")
            } else {
                format!("setting {name} to {value:?}")
            }
        };
        let code = with_raw_value(&value, |format, data| {
            // SAFETY: valid handle; mpv copies the value before returning.
            unsafe {
                (self.api.mpv_set_property_async)(
                    self.ptr(),
                    userdata,
                    cname.as_ptr(),
                    format,
                    data,
                )
            }
        })
        .map_err(|error| {
            if secret {
                Error::new(error.code, context())
            } else {
                error
            }
        })?;
        check(code, context)
    }

    /// Sets a property, waiting for mpv. Never call this on the UI thread.
    pub fn set_property(&self, name: &str, value: impl Into<Value>) -> Result<()> {
        let value = value.into();
        let cname = cstring(name)?;
        let secret = is_secret_option(name);
        let context = || {
            if secret {
                format!("setting {name} (the value is hidden)")
            } else {
                format!("setting {name} to {value:?}")
            }
        };
        let code = with_raw_value(&value, |format, data| {
            // SAFETY: valid handle; `data` matches `format` and outlives the call.
            unsafe { (self.api.mpv_set_property)(self.ptr(), cname.as_ptr(), format, data) }
        })
        .map_err(|error| {
            if secret {
                Error::new(error.code, context())
            } else {
                error
            }
        })?;
        check(code, context)
    }

    /// Sets a property as `set_property` does, with the value left out of
    /// any error: an error names only the property. mpv itself logs every
    /// property it sets, value and all, at its verbose level, to the
    /// terminal and to the log messages asked for (as `--verbose` asks for
    /// both); meanwhile its own messages go no further than info there.
    /// mpv's log file (`log-file`) records the debug level whatever the
    /// levels say, so it gets the value all the same: this refuses while a
    /// log file is active, or if lowering the log levels fails.
    pub fn set_property_secret(&self, name: &str, value: &Secret) -> Result<()> {
        let cname = cstring(name)?;
        let hidden = || format!("setting {name} (the value is hidden)");
        let level = self
            .log_level
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match self.get_property("log-file") {
            Ok(Node::None) => {}
            Ok(Node::String(path)) if path.is_empty() => {}
            Ok(_) => {
                return Err(Error::new(
                    -20,
                    format!("refusing to set {name}: mpv log-file is active"),
                ));
            }
            Err(error) => {
                return Err(Error::new(
                    error.code,
                    format!("refusing to set {name}: could not read log-file"),
                ));
            }
        }
        // A key-value list, which reads as a map and is set as a string.
        let terminal = match self.get_property("msg-level") {
            Ok(Node::Map(levels)) => levels
                .iter()
                .filter_map(|(module, level)| Some(format!("{module}={}", level.as_str()?)))
                .collect::<Vec<_>>()
                .join(","),
            Ok(Node::None) => String::new(),
            Ok(_) => {
                return Err(Error::new(
                    -20,
                    format!("refusing to set {name}: unexpected msg-level value"),
                ));
            }
            Err(error) => {
                return Err(Error::new(
                    error.code,
                    format!("refusing to set {name}: could not read msg-level"),
                ));
            }
        };
        let quiet = if terminal.is_empty() {
            "cplayer=info".to_owned()
        } else {
            format!("{terminal},cplayer=info")
        };
        let verbose = matches!(level.as_str(), "v" | "debug" | "trace");
        self.set_property("msg-level", quiet.as_str())
            .map_err(|error| {
                Error::new(
                    error.code,
                    format!("refusing to set {name}: could not quiet msg-level"),
                )
            })?;
        if verbose && let Err(error) = self.request_level("info") {
            let _ = self.set_property("msg-level", terminal.as_str());
            return Err(Error::new(
                error.code,
                format!("refusing to set {name}: could not quiet log messages"),
            ));
        }
        let code = with_raw_value(&value.0, |format, data| {
            // SAFETY: valid handle; `data` matches `format` and outlives the call.
            unsafe { (self.api.mpv_set_property)(self.ptr(), cname.as_ptr(), format, data) }
        })
        // A NUL byte in the value: cstring's error would quote it.
        .map_err(|error| Error::new(error.code, hidden()));
        if verbose && let Err(error) = self.request_level(&level) {
            log::debug!("{error}");
        }
        if let Err(error) = self.set_property("msg-level", terminal.as_str()) {
            log::debug!("{error}");
        }
        check(code?, hidden)
    }

    /// Reads a property, waiting for mpv. Never call this on the UI thread.
    pub fn get_property(&self, name: &str) -> Result<Node> {
        let cname = cstring(name)?;
        let mut raw = std::mem::MaybeUninit::<ffi::mpv_node>::zeroed();
        // SAFETY: valid handle; MPV_FORMAT_NODE writes an mpv_node.
        let code = unsafe {
            (self.api.mpv_get_property)(
                self.ptr(),
                cname.as_ptr(),
                ffi::MPV_FORMAT_NODE,
                raw.as_mut_ptr().cast(),
            )
        };
        check(code, || format!("reading {name}"))?;
        // SAFETY: mpv initialized the node on success; copy and free it.
        unsafe {
            let mut raw = raw.assume_init();
            let node = Node::from_raw(&raw);
            (self.api.mpv_free_node_contents)(&mut raw);
            Ok(node)
        }
    }

    /// Reads a property without waiting; the value arrives as
    /// [`Event::GetPropertyReply`] carrying `userdata`.
    pub fn get_property_async(&self, userdata: u64, name: &str) -> Result<()> {
        let cname = cstring(name)?;
        // SAFETY: valid handle and property name.
        let code = unsafe {
            (self.api.mpv_get_property_async)(
                self.ptr(),
                userdata,
                cname.as_ptr(),
                ffi::MPV_FORMAT_NODE,
            )
        };
        check(code, || format!("reading {name}"))
    }

    /// Asks mpv to pause at hook `name` (such as `on_preloaded`) and send an
    /// [`Event::Hook`]; mpv waits there until [`Mpv::hook_continue`].
    pub fn hook_add(&self, userdata: u64, name: &str, priority: i32) -> Result<()> {
        let cname = cstring(name)?;
        // SAFETY: valid handle and hook name.
        let code =
            unsafe { (self.api.mpv_hook_add)(self.ptr(), userdata, cname.as_ptr(), priority) };
        check(code, || format!("adding the {name} hook"))
    }

    /// Lets mpv carry on after the hook event with this `id`.
    pub fn hook_continue(&self, id: u64) -> Result<()> {
        // SAFETY: valid handle; mpv ignores ids it doesn't know.
        let code = unsafe { (self.api.mpv_hook_continue)(self.ptr(), id) };
        check(code, || "continuing a hook".into())
    }

    /// Reports changes of `name` as [`Event::PropertyChange`] with `userdata`.
    pub fn observe_property(&self, userdata: u64, name: &str) -> Result<()> {
        let cname = cstring(name)?;
        // SAFETY: valid handle and property name.
        let code = unsafe {
            (self.api.mpv_observe_property)(
                self.ptr(),
                userdata,
                cname.as_ptr(),
                ffi::MPV_FORMAT_NODE,
            )
        };
        check(code, || format!("observing {name}"))
    }

    pub fn request_log_messages(&self, min_level: &str) -> Result<()> {
        let mut level = self
            .log_level
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.request_level(min_level)?;
        *level = min_level.to_owned();
        Ok(())
    }

    fn request_level(&self, min_level: &str) -> Result<()> {
        let level = cstring(min_level)?;
        // SAFETY: valid handle and level name.
        let code = unsafe { (self.api.mpv_request_log_messages)(self.ptr(), level.as_ptr()) };
        check(code, || format!("log level {min_level}"))
    }

    /// Waits up to `timeout` seconds (negative: forever) for the next event.
    pub fn wait_event(&self, timeout: f64) -> Option<Event> {
        let _guard = self
            .event_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // SAFETY: valid handle; the lock ensures a single caller. The returned
        // event stays valid until the next call, and is copied before unlocking.
        unsafe {
            let event = (self.api.mpv_wait_event)(self.ptr(), timeout);
            if event.is_null() {
                return None;
            }
            Event::from_raw(&*event)
        }
    }
}

/// Synchronous calls the tests use to inspect a core directly. The player
/// itself never blocks on mpv.
#[cfg(test)]
impl Mpv {
    /// Runs a command, waits for it, and returns its result.
    pub fn command_ret(&self, args: &[&str]) -> Result<Node> {
        let mut argv = Args::new(args)?;
        let mut result = std::mem::MaybeUninit::<ffi::mpv_node>::zeroed();
        // SAFETY: valid handle, argument vector and output node.
        let code = unsafe {
            (self.api.mpv_command_ret)(self.ptr(), argv.as_mut_ptr(), result.as_mut_ptr())
        };
        check(code, || args.join(" "))?;
        // SAFETY: on success mpv initialized `result`; we copy, then free it.
        unsafe {
            let mut raw = result.assume_init();
            let node = Node::from_raw(&raw);
            (self.api.mpv_free_node_contents)(&mut raw);
            Ok(node)
        }
    }

    pub fn get_f64(&self, name: &str) -> Result<f64> {
        let node = self.get_property(name)?;
        node.as_f64()
            .ok_or_else(|| Error::new(-9, format!("{name} is {node:?}, not a number")))
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        // SAFETY: the handle is valid and this is its last use. Render contexts
        // hold an Arc<Mpv>, so none can outlive the core.
        unsafe { (self.api.mpv_terminate_destroy)(self.ptr()) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndFileReason {
    Eof,
    Stop,
    Quit,
    Error,
    Redirect,
    Unknown(i32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct LogMessage {
    pub prefix: String,
    pub level: String,
    pub text: String,
}

/// An owned copy of an mpv event.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Shutdown,
    Log(LogMessage),
    GetPropertyReply {
        userdata: u64,
        result: Result<(String, Node)>,
    },
    SetPropertyReply {
        userdata: u64,
        result: Result<()>,
    },
    CommandReply {
        userdata: u64,
        result: Result<Node>,
    },
    StartFile {
        playlist_entry_id: i64,
    },
    EndFile {
        reason: EndFileReason,
        error: Option<Error>,
        playlist_entry_id: i64,
    },
    FileLoaded,
    ClientMessage(Vec<String>),
    VideoReconfig,
    AudioReconfig,
    Seek,
    PlaybackRestart,
    PropertyChange {
        userdata: u64,
        name: String,
        value: Node,
    },
    QueueOverflow,
    Hook {
        userdata: u64,
        name: String,
        id: u64,
    },
    Other(i32),
}

impl Event {
    /// # Safety
    /// `event` must be a valid event returned by `mpv_wait_event`.
    unsafe fn from_raw(event: &ffi::mpv_event) -> Option<Event> {
        let status = |context: &str| check(event.error, || context.to_owned());
        // SAFETY (whole block): the `data` pointer's type is determined by
        // `event_id` as documented in client.h, and is valid for this event.
        unsafe {
            Some(match event.event_id {
                ffi::MPV_EVENT_NONE => return None,
                ffi::MPV_EVENT_SHUTDOWN => Event::Shutdown,
                ffi::MPV_EVENT_LOG_MESSAGE => {
                    let message = event.data.cast::<ffi::mpv_event_log_message>().as_ref()?;
                    Event::Log(LogMessage {
                        prefix: node::string_from_ptr(message.prefix),
                        level: node::string_from_ptr(message.level),
                        text: node::string_from_ptr(message.text),
                    })
                }
                ffi::MPV_EVENT_GET_PROPERTY_REPLY => {
                    if let Some(property) = event.data.cast::<ffi::mpv_event_property>().as_ref() {
                        let name = node::string_from_ptr(property.name);
                        Event::GetPropertyReply {
                            userdata: event.reply_userdata,
                            result: status(&name)
                                .map(|()| (name.clone(), property_value(property))),
                        }
                    } else {
                        Event::GetPropertyReply {
                            userdata: event.reply_userdata,
                            result: status("property")
                                .and_then(|()| Err(Error::new(-1, "missing property reply data"))),
                        }
                    }
                }
                ffi::MPV_EVENT_SET_PROPERTY_REPLY => Event::SetPropertyReply {
                    userdata: event.reply_userdata,
                    result: status("setting property"),
                },
                ffi::MPV_EVENT_COMMAND_REPLY => Event::CommandReply {
                    userdata: event.reply_userdata,
                    result: status("command").map(|()| {
                        event
                            .data
                            .cast::<ffi::mpv_event_command>()
                            .as_ref()
                            .map_or(Node::None, |command| Node::from_raw(&command.result))
                    }),
                },
                ffi::MPV_EVENT_START_FILE => {
                    let start = event.data.cast::<ffi::mpv_event_start_file>().as_ref()?;
                    Event::StartFile {
                        playlist_entry_id: start.playlist_entry_id,
                    }
                }
                ffi::MPV_EVENT_END_FILE => {
                    let end = event.data.cast::<ffi::mpv_event_end_file>().as_ref()?;
                    let reason = match end.reason {
                        ffi::MPV_END_FILE_REASON_EOF => EndFileReason::Eof,
                        ffi::MPV_END_FILE_REASON_STOP => EndFileReason::Stop,
                        ffi::MPV_END_FILE_REASON_QUIT => EndFileReason::Quit,
                        ffi::MPV_END_FILE_REASON_ERROR => EndFileReason::Error,
                        ffi::MPV_END_FILE_REASON_REDIRECT => EndFileReason::Redirect,
                        other => EndFileReason::Unknown(other),
                    };
                    Event::EndFile {
                        reason,
                        error: (reason == EndFileReason::Error)
                            .then(|| Error::new(end.error, "playback")),
                        playlist_entry_id: end.playlist_entry_id,
                    }
                }
                ffi::MPV_EVENT_FILE_LOADED => Event::FileLoaded,
                ffi::MPV_EVENT_CLIENT_MESSAGE => {
                    let message = event
                        .data
                        .cast::<ffi::mpv_event_client_message>()
                        .as_ref()?;
                    let args = if message.args.is_null() {
                        Vec::new()
                    } else {
                        std::slice::from_raw_parts(message.args, message.num_args.max(0) as usize)
                            .iter()
                            .map(|arg| node::string_from_ptr(*arg))
                            .collect()
                    };
                    Event::ClientMessage(args)
                }
                ffi::MPV_EVENT_VIDEO_RECONFIG => Event::VideoReconfig,
                ffi::MPV_EVENT_AUDIO_RECONFIG => Event::AudioReconfig,
                ffi::MPV_EVENT_SEEK => Event::Seek,
                ffi::MPV_EVENT_PLAYBACK_RESTART => Event::PlaybackRestart,
                ffi::MPV_EVENT_PROPERTY_CHANGE => {
                    let property = event.data.cast::<ffi::mpv_event_property>().as_ref()?;
                    Event::PropertyChange {
                        userdata: event.reply_userdata,
                        name: node::string_from_ptr(property.name),
                        value: property_value(property),
                    }
                }
                ffi::MPV_EVENT_QUEUE_OVERFLOW => Event::QueueOverflow,
                ffi::MPV_EVENT_HOOK => {
                    let hook = event.data.cast::<ffi::mpv_event_hook>().as_ref()?;
                    Event::Hook {
                        userdata: event.reply_userdata,
                        name: node::string_from_ptr(hook.name),
                        id: hook.id,
                    }
                }
                other => Event::Other(other),
            })
        }
    }
}

/// # Safety
/// `property` must come from a live property event.
unsafe fn property_value(property: &ffi::mpv_event_property) -> Node {
    // SAFETY: with MPV_FORMAT_NODE, `data` points to an mpv_node; other formats
    // are only produced by observers registered with them, which Patina does
    // not use.
    unsafe {
        match property.format {
            ffi::MPV_FORMAT_NODE if !property.data.is_null() => {
                Node::from_raw(&*property.data.cast::<ffi::mpv_node>())
            }
            _ => Node::None,
        }
    }
}

/// Helpers for tests that need a real (headless) mpv core.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::time::{Duration, Instant};

    /// Ends a test early for want of `what`, unless the environment
    /// variable `require` is 1, as CI sets it: then the test fails, so a
    /// missing libmpv or ffmpeg can't pass for a green run.
    pub fn skip(require: &str, what: &str) {
        if std::env::var_os(require).is_some_and(|value| value == "1") {
            panic!("{what} ({require}=1)");
        }
        eprintln!("skipping: {what}");
    }

    /// A headless core, or None when libmpv is not installed.
    pub fn headless() -> Option<Mpv> {
        let builder = match Mpv::builder() {
            Ok(builder) => builder,
            Err(error) => {
                skip("PATINA_TEST_REQUIRE_MPV", &error);
                return None;
            }
        };
        for (name, value) in [
            ("vo", "null"),
            ("ao", "null"),
            ("idle", "yes"),
            ("config", "no"),
            ("terminal", "no"),
        ] {
            builder.set_option(name, value).unwrap();
        }
        Some(builder.initialize().unwrap())
    }

    pub fn wait_for(mpv: &Mpv, mut matches: impl FnMut(&Event) -> bool) -> Event {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(event) = mpv.wait_event(0.5)
                && matches(&event)
            {
                return event;
            }
        }
        panic!("timed out waiting for an mpv event");
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{headless, wait_for};
    use super::*;

    #[test]
    fn properties_round_trip_and_errors_are_described() {
        let Some(mpv) = headless() else { return };
        mpv.set_property("volume", 42.5).unwrap();
        assert_eq!(mpv.get_f64("volume").unwrap(), 42.5);
        mpv.set_property("pause", true).unwrap();
        assert_eq!(mpv.get_property("pause").unwrap(), Node::Flag(true));

        let error = mpv.get_property("no-such-property").unwrap_err();
        assert_eq!(error.code, -8);
        assert!(error.to_string().contains("no-such-property"));
        assert!(mpv.command(&["definitely-not-a-command"]).is_err());
    }

    #[test]
    fn event_from_raw_handles_null_data_pointers() {
        let failed_reply = ffi::mpv_event {
            event_id: ffi::MPV_EVENT_COMMAND_REPLY,
            error: -4,
            reply_userdata: 42,
            data: std::ptr::null_mut(),
        };
        // SAFETY: testing null data pointer handling on a failed command reply.
        let event = unsafe { Event::from_raw(&failed_reply) };
        assert!(matches!(
            event,
            Some(Event::CommandReply {
                userdata: 42,
                result: Err(Error { code: -4, .. })
            })
        ));

        let null_log = ffi::mpv_event {
            event_id: ffi::MPV_EVENT_LOG_MESSAGE,
            error: 0,
            reply_userdata: 0,
            data: std::ptr::null_mut(),
        };
        // SAFETY: testing null data pointer handling on log event.
        assert_eq!(unsafe { Event::from_raw(&null_log) }, None);
    }

    #[test]
    fn a_secret_stays_out_of_errors() {
        let secret = Secret(Value::List(vec!["Authorization: Token=\"abc123\"".into()]));
        assert!(!format!("{secret:?}").contains("abc123"));
        let Some(mpv) = headless() else { return };
        mpv.set_property_secret("http-header-fields", &secret)
            .unwrap();
        let set = mpv.get_property("http-header-fields").unwrap();
        assert_eq!(
            set.as_array().first().and_then(Node::as_str),
            Some("Authorization: Token=\"abc123\"")
        );
        // Refused for want of a file, and for a NUL byte: neither error
        // quotes the value, unlike a non-secret property on the plain setter.
        let error = mpv
            .set_property_secret("file-local-options/http-header-fields", &secret)
            .unwrap_err();
        assert!(!error.to_string().contains("abc123"), "{error}");
        assert!(
            !mpv.set_property("file-local-options/http-header-fields", secret.0.clone())
                .unwrap_err()
                .to_string()
                .contains("abc123")
        );
        assert!(
            mpv.set_property("file-local-options/user-agent", "abc123")
                .unwrap_err()
                .to_string()
                .contains("abc123")
        );
        let nul = Secret(Value::List(vec!["Token=\"abc\x00123\"".into()]));
        let error = mpv
            .set_property_secret("http-header-fields", &nul)
            .unwrap_err();
        assert!(!error.to_string().contains("abc"), "{error}");

        // Sensitive options (http-proxy, ytdl-raw-options) never quote their
        // values in option or property errors.
        let builder = Mpv::builder().unwrap();
        let err = builder
            .set_option("http-proxy", "http://user:proxy-secret@host\x00:8080")
            .unwrap_err();
        assert!(!err.to_string().contains("proxy-secret"), "{err}");
        let err = mpv
            .set_property_async(0, "ytdl-raw-options", "proxy=http://u:ytdl-secret@h\x00")
            .unwrap_err();
        assert!(!err.to_string().contains("ytdl-secret"), "{err}");

        for name in [
            "http-proxy",
            "options/HTTP-Proxy",
            "file-local-options/http-proxy",
            "ytdl-raw-options",
            "ytdl-raw-options-append",
            "file-local-options/ytdl-raw-options-add",
            "http-header-fields",
            "options/HTTP-Header-Fields",
            "file-local-options/http-header-fields-append",
            "http-header-fields/0",
        ] {
            assert!(is_secret_option(name), "{name}");
        }
        assert!(!is_secret_option("user-agent"));
        assert!(!is_secret_option("volume"));
    }

    #[test]
    fn a_secret_stays_out_of_mpvs_log() {
        let Some(mpv) = headless() else { return };
        mpv.request_log_messages("v").unwrap();
        mpv.set_property("msg-level", "all=v").unwrap();
        let secret = Secret(Value::List(vec!["Authorization: Token=\"abc123\"".into()]));
        mpv.set_property_secret("http-header-fields", &secret)
            .unwrap();
        // A property set after it is logged, as every one is at this level.
        mpv.set_property("user-agent", "after the secret").unwrap();
        let mut logged = Vec::new();
        wait_for(&mpv, |event| match event {
            Event::Log(message) => {
                logged.push(message.text.clone());
                message.text.contains("after the secret")
            }
            _ => false,
        });
        assert!(
            logged.iter().all(|line| !line.contains("abc123")),
            "{logged:?}"
        );
        assert_eq!(
            mpv.get_property("msg-level").unwrap(),
            Node::Map(vec![("all".into(), Node::String("v".into()))]),
            "the terminal's levels are put back"
        );
    }

    #[test]
    fn set_property_secret_refuses_when_log_file_is_active() {
        let Some(mpv) = headless() else { return };
        let dir =
            std::env::temp_dir().join(format!("patina-mpv-secret-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("mpv.log");
        mpv.set_property("log-file", log_path.to_string_lossy().as_ref())
            .unwrap();
        let secret = Secret(Value::List(vec![
            "Authorization: Token=\"s3cr3t99\"".into(),
        ]));
        let err = mpv
            .set_property_secret("http-header-fields", &secret)
            .unwrap_err();
        assert!(err.context.contains("log-file"), "{err}");
        assert!(!err.to_string().contains("s3cr3t99"), "{err}");
        assert_eq!(
            mpv.get_property("http-header-fields").unwrap(),
            Node::Array(Vec::new())
        );
        mpv.set_property("log-file", "").unwrap();
        mpv.set_property_secret("http-header-fields", &secret)
            .unwrap();
        let contents = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(!contents.contains("s3cr3t99"), "secret leaked to log-file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn observed_properties_and_async_replies_arrive_as_events() {
        let Some(mpv) = headless() else { return };
        mpv.observe_property(7, "speed").unwrap();
        // The initial value is reported right after observing.
        let initial = wait_for(&mpv, |event| {
            matches!(event, Event::PropertyChange { userdata: 7, .. })
        });
        assert_eq!(
            initial,
            Event::PropertyChange {
                userdata: 7,
                name: "speed".into(),
                value: Node::Double(1.0)
            }
        );

        mpv.set_property_async(11, "speed", 1.5).unwrap();
        let reply = wait_for(&mpv, |event| {
            matches!(event, Event::SetPropertyReply { .. })
        });
        assert_eq!(
            reply,
            Event::SetPropertyReply {
                userdata: 11,
                result: Ok(())
            }
        );
        let changed = wait_for(&mpv, |event| {
            matches!(event, Event::PropertyChange { userdata: 7, .. })
        });
        assert!(
            matches!(changed, Event::PropertyChange { value: Node::Double(speed), .. } if speed == 1.5)
        );

        mpv.command_async(12, &["expand-text", "${speed}"]).unwrap();
        let reply = wait_for(&mpv, |event| matches!(event, Event::CommandReply { .. }));
        let Event::CommandReply {
            userdata: 12,
            result: Ok(Node::String(text)),
        } = reply
        else {
            panic!("unexpected reply {reply:?}");
        };
        assert_eq!(text.parse::<f64>(), Ok(1.5));
    }

    #[test]
    fn structured_properties_convert_to_nodes() {
        let Some(mpv) = headless() else { return };
        let node = mpv.command_ret(&["expand-path", "~~/"]).unwrap();
        assert!(node.as_str().is_some());
        let options = mpv.get_property("options/vo").unwrap();
        assert_eq!(
            options.as_array().first().and_then(|vo| vo.get("name")),
            Some(&Node::String("null".into()))
        );
    }
}
