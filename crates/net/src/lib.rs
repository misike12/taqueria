//! Lumen's network layer. A hidden WebView2 page sits on `https://www.instagram.com/robots.txt`
//! (a few bytes, Instagram's own origin) and runs same-origin `fetch()` calls with the user's own
//! session cookies. Instagram's web app is never loaded, which keeps WebView2 slim. Login happens
//! once, on Instagram's real login page, in a window WebView2 shows only when there is no session.
//!
//! Everything WebView2 touches lives on one STA thread (`host`); this module is the thread-safe
//! handle the app talks to.

/// The name people see: window title, tray, notifications. Internal names stay Lumen.
pub const APP_NAME: &str = "taqueria";

pub mod accent;
pub mod memory;
pub mod api;
pub mod capture;
pub mod cdn;
pub mod docids;
pub mod emoji;
pub mod health;
pub mod hotkey;
pub mod media;
mod host;
pub mod session;
pub mod taskbar;
pub mod toast;
pub mod tray;
pub mod update;
pub mod watch;

use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
};

pub use host::BRIDGE_JS;

/// The web client's app id, from Instagram's own page config (`"X-IG-App-ID":"936619743392459"`
/// in the captured index.html). Instagram's JS isn't loaded on the idle page, so we send it ourselves.
pub const IG_APP_ID: &str = "936619743392459";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Response {
    /// HTTP status; 0 when the fetch itself failed (offline, CORS, aborted).
    pub status: u16,
    pub body: String,
}

/// Session and lifecycle notifications, delivered on the WebView2 thread; forward them, don't block.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// WebView2 is up and idle on the slim page.
    Ready { user_id: Option<String> },
    /// The login window is showing; the user signs in on Instagram's own page.
    LoginShown,
    /// A session cookie appeared after login; the window is hidden again.
    LoggedIn { user_id: String },
    /// The user closed the login window without signing in.
    LoginClosed,
    /// WebView2 couldn't start (runtime missing, profile locked…). The string is for logs.
    Failed(String),
    /// Instagram's chat socket (in the hidden realtime page) just carried something: check DMs now.
    Realtime,
    /// A line from the calls probe (`LUMEN_CALL_PROBE=1` only; see `call_probe.js`).
    Probe(String),
    /// Something happened in a call (see `CallEvent`).
    Call(CallEvent),
    /// Someone started (`on`) or stopped typing. `thread` is the chat's `thread_id`, `sender` their user pk.
    Typing { thread: String, sender: String, on: bool },
    /// Activity status Instagram knows, per messaging id (`interop_messaging_user_fbid`):
    /// (id, active now, last active unix s). Empty while your own activity status is off.
    Presence(Vec<(String, bool, i64)>),
}

/// Calls run Instagram's own call page in a hidden webview.
#[derive(Debug, Clone, PartialEq)]
pub enum CallEvent {
    /// Someone is calling you (Instagram's ring dialog appeared); `caller` is its text.
    Ringing { caller: String, video: bool },
    /// An already ongoing call was found on another device or chat client.
    Ongoing { thread_fbid: String, video: bool },
    /// The ring dialog went away (answered elsewhere, declined, or the caller hung up).
    RingEnded,
    /// The call page's phase: "precall", "connecting", "connected", "reconnecting", "failed", "ended".
    State(String),
    /// Your microphone is muted on Instagram's side.
    Muted(bool),
    /// Who's talking, when it changes: you, and the others by stream id.
    Speaking { me: bool, peers: Vec<String> },
    /// Everyone else in the call: (stream id, name if the page shows one).
    Peers(Vec<(String, String)>),
    /// Your camera: whether Instagram lets you turn it on in this call, and whether it's on.
    Camera { available: bool, on: bool },
    /// Someone's video appeared (`true`) or stopped.
    Video { peer: String, on: bool },
    /// A small JPEG video frame: someone's (`peer`) or your self view (`me`).
    Frame { me: bool, peer: String, jpeg: Vec<u8> },
    /// Mics, cameras and speakers the call can use: (kind, id, label); kind is the browser's
    /// "audioinput" / "videoinput" / "audiooutput".
    Devices(Vec<(String, String, String)>),
    /// Your screen share started or stopped; `error` says why it couldn't start.
    Sharing { on: bool, error: Option<String> },
}

/// Your saved call devices as JSON (`{"mic":…,"cam":…,"speaker":…}`), handed to the next call page.
pub static CALL_DEVICES: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Standard base64 (call frames come from the page as base64 JPEG). `None` on bad input.
pub(crate) fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let s = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.chunks(4) {
        let v: Vec<u8> = chunk.iter().map(|&c| val(c)).collect::<Option<_>>()?;
        let n = v.iter().enumerate().fold(0u32, |n, (i, &x)| n | (x as u32) << (18 - 6 * i));
        out.extend_from_slice(&n.to_be_bytes()[1..v.len()]);
    }
    Some(out)
}

#[test]
fn base64_round_trip() {
    assert_eq!(base64_decode("aGVsbG8="), Some(b"hello".to_vec()));
    assert_eq!(base64_decode("aGk="), Some(b"hi".to_vec()));
    assert_eq!(base64_decode("YWJj"), Some(b"abc".to_vec()));
    assert_eq!(base64_decode("a$=="), None);
}

pub(crate) enum Command {
    Request { method: Method, path: String, body: Option<String>, headers: Vec<(String, String)>, reply: Sender<Result<Response, String>> },
    ShowLogin,
    /// Probe only: show the window on `url` (the bridge page is gone until restart).
    DebugOpen(String),
    /// Open Instagram's call page (hidden, lean) on `url`; `start`: press its Start/Join button.
    CallOpen { url: String, start: bool },
    /// Run `window.__lumenCall.cmd(<cmd>)` in the call page.
    CallCmd(String),
    /// Close the call webview (after the call ended).
    CallClose,
    /// Answer (`true`) or decline the ring dialog on the realtime page.
    CallAnswer(bool),
    /// Tell a 1:1 chat (its thread fbid) you're typing or stopped.
    Typing { thread: String, on: bool },
    Shutdown,
}

/// Handle to the WebView2 thread. Cheap to clone; dropping the last one does not stop the thread,
/// call [`Net::shutdown`].
#[derive(Clone)]
pub struct Net {
    tx: Sender<Command>,
    thread_id: u32,
}

impl Net {
    /// Start WebView2 on its own thread with a persistent profile in `profile_dir`.
    pub fn start(profile_dir: PathBuf, on_event: impl Fn(Event) + Send + 'static) -> Net {
        let (tx, rx) = mpsc::channel();
        let (id_tx, id_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("webview2".into())
            .spawn(move || host::run(profile_dir, rx, id_tx, Box::new(on_event)))
            .expect("spawn webview2 thread");
        let thread_id = id_rx.recv().expect("webview2 thread id");
        Net { tx, thread_id }
    }

    /// Default profile folder: `%LOCALAPPDATA%\Lumen\WebView2`.
    pub fn default_profile_dir() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        base.join("Lumen").join("WebView2")
    }

    /// Same-origin request to `path` (must start with `/`). Blocks only the caller of `recv()`.
    pub fn request(&self, method: Method, path: &str, body: Option<String>, headers: &[(&str, &str)]) -> Receiver<Result<Response, String>> {
        let (reply, rx) = mpsc::channel();
        // Trust boundary: the session cookies must only ever go to instagram.com itself.
        if !is_same_origin_path(path) {
            let _ = reply.send(Err(format!("refusing non-same-origin path {path:?}")));
            return rx;
        }
        let headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        self.send(Command::Request { method, path: path.into(), body, headers, reply });
        rx
    }

    /// GET an Instagram web API path with the headers Instagram's own web client sends.
    pub fn api_get(&self, path: &str) -> Receiver<Result<Response, String>> {
        self.request(Method::Get, path, None, &[("x-ig-app-id", IG_APP_ID)])
    }

    /// Show Instagram's own login page in a small window; it hides itself once a session exists.
    pub fn show_login(&self) {
        self.send(Command::ShowLogin);
    }

    /// Call the chat whose fbid (`InboxThread::id`) is `thread_fbid`. Rings the other side.
    pub fn call_start(&self, thread_fbid: &str, video: bool) {
        if thread_fbid.bytes().all(|b| b.is_ascii_digit()) && !thread_fbid.is_empty() {
            let url = format!("https://www.instagram.com/call/?has_video={video}&ig_thread_id={thread_fbid}");
            self.send(Command::CallOpen { url, start: true });
        }
    }

    /// "mute", "unmute", "deafen", "undeafen", "camera-on", "camera-off" or "end".
    pub fn call_cmd(&self, cmd: &str) {
        // Only commands call.js knows; device ids are the browser's own (hex / base64).
        let device = cmd.strip_prefix("device:").and_then(|d| d.split_once(':')).is_some_and(|(kind, id)| {
            matches!(kind, "audioinput" | "videoinput" | "audiooutput") && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=_-".contains(&b))
        });
        if device || matches!(cmd, "mute" | "unmute" | "deafen" | "undeafen" | "end" | "camera-on" | "camera-off" | "share-on" | "share-off") {
            self.send(Command::CallCmd(cmd.to_owned()));
        }
    }

    pub fn call_close(&self) {
        self.send(Command::CallClose);
    }

    /// Join (`true`) or decline the incoming call.
    pub fn call_answer(&self, join: bool) {
        self.send(Command::CallAnswer(join));
    }

    /// Typing indicator for the chat whose fbid (`InboxThread::id`) is `thread_fbid`.
    pub fn typing(&self, thread_fbid: &str, on: bool) {
        if !thread_fbid.is_empty() && thread_fbid.bytes().all(|b| b.is_ascii_digit()) {
            self.send(Command::Typing { thread: thread_fbid.to_owned(), on });
        }
    }

    /// Development probe: show the webview window on `url`. Breaks API requests until restart.
    #[doc(hidden)]
    pub fn debug_open(&self, url: &str) {
        self.send(Command::DebugOpen(url.to_owned()));
    }

    pub fn shutdown(&self) {
        self.send(Command::Shutdown);
    }

    fn send(&self, cmd: Command) {
        if self.tx.send(cmd).is_ok() {
            host::wake(self.thread_id);
        }
    }
}

/// Seconds to add to UTC for local wall-clock time (Windows time zone, DST included).
pub fn local_utc_offset() -> i64 {
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    let mut tz = TIME_ZONE_INFORMATION::default();
    // 2 = TIME_ZONE_ID_DAYLIGHT; 0/1 = no DST / standard time; 0xFFFFFFFF = failure.
    let id = unsafe { GetTimeZoneInformation(&mut tz) };
    let bias = match id {
        2 => tz.Bias + tz.DaylightBias,
        0 | 1 => tz.Bias + tz.StandardBias,
        _ => 0,
    };
    // Windows bias is UTC − local, in minutes.
    -(bias as i64) * 60
}

/// Standard base64 (multipart uploads go to the page as text).
pub fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// `/api/...` yes; `//evil.com`, `https://…`, `\\host` or empty no.
fn is_same_origin_path(path: &str) -> bool {
    path.starts_with('/') && !path.starts_with("//") && !path.starts_with("/\\") && !path.contains(['\r', '\n'])
}

/// The JS call that performs request `id`; arguments are JSON-encoded so nothing can break out.
pub(crate) fn fetch_script(id: u64, method: Method, path: &str, body: Option<&str>, headers: &[(String, String)]) -> String {
    let headers: serde_json::Map<String, serde_json::Value> = headers.iter().map(|(k, v)| (k.clone(), v.clone().into())).collect();
    format!(
        "window.__lumen && window.__lumen.fetch({id}, {}, {}, {}, {});",
        serde_json::to_string(method.as_str()).unwrap(),
        serde_json::to_string(path).unwrap(),
        serde_json::to_string(&body).unwrap(),
        serde_json::Value::Object(headers),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xFF, 0xEE, 0x01]), "/+4B");
    }

    #[test]
    fn only_same_origin_paths_pass() {
        assert!(is_same_origin_path("/api/v1/direct_v2/inbox/"));
        assert!(is_same_origin_path("/graphql/query"));
        for bad in ["", "api/v1", "//evil.com/x", "/\\evil.com", "https://evil.com/", "/a\r\nb"] {
            assert!(!is_same_origin_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn script_escapes_every_argument() {
        let s = fetch_script(7, Method::Post, "/x\");alert(1);//", Some("a\"b"), &[("x-h".into(), "v\"".into())]);
        assert_eq!(s, r#"window.__lumen && window.__lumen.fetch(7, "POST", "/x\");alert(1);//", "a\"b", {"x-h":"v\""});"#);
    }
}
