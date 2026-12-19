//! Two-pane messages: virtualized inbox + virtualized thread with grouping, reactions, typing,
//! and an auto-growing composer whose sent bubble flies into place.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    task::{Poll, Waker},
    time::Duration,
};

use ui::px;
use gpui_kit::StyledImage as _;
use gpui_kit::{
    AnyElement, AppContext as _, ClickEvent, Context, ElementId, Entity, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, ListAlignment, ListState, MouseButton, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Task, Window,
    base::input::{Input, InputEvent, InputState, Textarea, TextareaState},
    div, list, prelude::FluentBuilder, relative,
};
use mock::{Message, MessageBody, Thread};
use motion::{Animated, Spring};
use ui::{IconButton, Pressable, Type, TypeExt, emoji_only, emoji_text, radius, skeleton, theme};

use crate::{
    data::{Data, user},
    widgets::{photo, user_avatar},
};

const INBOX_W: f32 = 397.;
/// Drag limits for the DM list (Telegram-style splitter); the chat keeps at least `CHAT_MIN_W`.
const INBOX_MIN_W: f32 = 280.;
const CHAT_MIN_W: f32 = 380.;
const ROW_H: f32 = 72.;
/// Messages closer than this (same sender) form one group.
const GROUP_GAP: i64 = 300;
/// A centered time row appears after a silence longer than this.
const TIME_GAP: i64 = 900;
/// The reaction set.
const REACTIONS: [char; 6] = mock::REACTIONS;
/// Inner (joined) bubble corner.
const JOINED: gpui_kit::Pixels = gpui_kit::px(4.);

enum Row {
    /// Big avatar + "View profile" at the very top of the thread.
    Top,
    /// Older messages exist above: loads them when it scrolls into view.
    Older,
    /// "New messages": where you stopped reading when you opened the chat.
    Divider,
    Time(SharedString),
    Msg { ix: usize, first: bool, last: bool, seen: bool },
    Typing,
}

/// What `MessagesView::recent` keeps of a chat you left.
struct Recent {
    messages: Vec<Message>,
    older_cursor: Option<String>,
    top: gpui_kit::ListOffset,
    following: bool,
    draft: String,
}

const RECENT_CHATS: usize = 6;

struct Pane {
    thread: Thread,
    messages: Vec<Message>,
    rows: Vec<Row>,
    list: ListState,
    loading: bool,
    /// Switch crossfade: 0 → 1.
    appear: Animated<f32>,
    typing: bool,
    /// Typing row grows/shrinks its own height so the bottom of the list moves smoothly.
    typing_h: Animated<f32>,
    /// Spring-driven scroll to the end after a send: (scroll progress in px, px already applied).
    scroll: Option<(Animated<f32>, f32)>,
    /// Message briefly outlined after jumping to it from a reply.
    flash: Option<u64>,
    /// Row hovered for the React · Reply · More actions, and their appearance.
    hovered: Option<usize>,
    bar: Animated<f32>,
    /// Row whose full emoji picker ("+" on the reaction bar) is open.
    full_picker: Option<usize>,
    /// Row whose "who reacted" list is open.
    reactors_open: Option<usize>,
    /// Row whose emoji picker was opened from React, and the picker's appearance.
    picker: Option<usize>,
    pick: Animated<f32>,
    /// Row carrying "Seen", so it can be remeasured when that moves.
    seen_row: Option<usize>,
    /// Reaction pop per message id.
    pops: HashMap<u64, Animated<f32>>,
    /// Newest sent message id and its flight from the composer (1 → 0 offset).
    flight: Option<(u64, Animated<f32>)>,
    /// Sent messages Instagram refused ("Couldn't send · Retry").
    failed: HashSet<u64>,
    /// Row whose More menu is open.
    menu: Option<usize>,
    /// Messages that arrived while scrolled up, and the "New messages" pill / jump-down circle springs.
    unread: usize,
    pill: Animated<f32>,
    down: Animated<f32>,
    /// Cursor of the next older page (`None`: the whole chat is loaded), a fetch in flight, and
    /// when a failed fetch may retry.
    older_cursor: Option<String>,
    loading_older: bool,
    older_retry: Option<std::time::Instant>,
    /// The first message you hadn't read when you opened the chat (the divider goes above it).
    unread_from: Option<u64>,
    /// Why the messages didn't load (rate limited, offline); shown while the chat is empty.
    load_err: Option<String>,
}

impl Pane {
    fn new(thread: Thread) -> Self {
        Self {
            thread,
            messages: Vec::new(),
            rows: Vec::new(),
            list: ListState::new(0, ListAlignment::Bottom, px(600.)),
            loading: true,
            appear: Animated::fade(0.0, Spring::QUICK),
            typing: false,
            typing_h: Animated::new(0.0, Spring::MORPH),
            scroll: None,
            flash: None,
            hovered: None,
            bar: Animated::fade(0.0, Spring::SNAPPY),
            picker: None,
            pick: Animated::fade(0.0, Spring::MORPH),
            seen_row: None,
            pops: HashMap::new(),
            flight: None,
            failed: HashSet::new(),
            full_picker: None,
            reactors_open: None,
            menu: None,
            unread: 0,
            pill: Animated::fade(0.0, Spring::SNAPPY),
            down: Animated::fade(0.0, Spring::SNAPPY),
            older_cursor: None,
            loading_older: false,
            older_retry: None,
            unread_from: None,
            load_err: None,
        }
    }

    fn rebuild_rows(&mut self) {
        let old = self.rows.len();
        self.rows.clear();
        self.rows.push(if self.older_cursor.is_some() { Row::Older } else { Row::Top });
        let mut prev: Option<&Message> = None;
        for (ix, m) in self.messages.iter().enumerate() {
            // Chat events read like Instagram's: a centered grey line between the bubbles.
            if let MessageBody::Event(text) = &m.body {
                self.rows.push(Row::Time(text.clone().into()));
                prev = None;
                continue;
            }
            if self.unread_from == Some(m.id) {
                self.rows.push(Row::Divider);
                prev = None;
            }
            let pause = prev.is_none_or(|p| m.sent_at - p.sent_at > TIME_GAP);
            if pause {
                self.rows.push(Row::Time(mock::time_break_label(m.sent_at).into()));
            }
            let joins = !pause && prev.is_some_and(|p| p.from_me == m.from_me && p.sender == m.sender && m.sent_at - p.sent_at <= GROUP_GAP);
            if joins && let Some(Row::Msg { last, .. }) = self.rows.last_mut() {
                *last = false;
            }
            self.rows.push(Row::Msg { ix, first: !joins, last: true, seen: false });
            prev = Some(m);
        }
        let old_seen = self.seen_row.take();
        if let Some(r) = self.rows.iter().rposition(|r| matches!(r, Row::Msg { ix, .. } if self.messages[*ix].from_me))
            && let Row::Msg { seen, .. } = &mut self.rows[r]
        {
            *seen = true;
            self.seen_row = Some(r);
        }
        if self.typing || self.typing_h.value() > 0.01 {
            self.rows.push(Row::Typing);
        }
        // Only the tail changes on send/typing, so splice instead of remeasuring 2,000 rows.
        let keep = old.min(self.rows.len()).saturating_sub(3);
        self.list.splice(keep..old, self.rows.len() - keep);
        // "Seen" left an older row: that one shrinks too.
        if let Some(r) = old_seen.filter(|r| *r < keep && Some(*r) != self.seen_row) {
            self.list.remeasure_items(r..r + 1);
        }
    }
}

impl Pane {
    /// An older page goes on top; the rows you're reading stay where they are on screen.
    fn prepend(&mut self, older: Vec<Message>, next: Option<String>) {
        let top = self.list.logical_scroll_top();
        let old_len = self.rows.len();
        let mut older: Vec<Message> = older.into_iter().filter(|m| !self.messages.iter().any(|o| o.id == m.id)).collect();
        older.append(&mut self.messages);
        self.messages = older;
        self.older_cursor = next;
        // Row indices all shift: close anything pinned to one.
        (self.hovered, self.picker, self.full_picker, self.reactors_open, self.menu) = (None, None, None, None, None);
        self.rebuild_rows();
        // The old rows keep their order at the end; everything above them is new.
        let added = self.rows.len().saturating_sub(old_len);
        self.list.reset(self.rows.len());
        self.list.set_follow_mode(gpui_kit::FollowMode::Normal);
        self.list.scroll_to(gpui_kit::ListOffset { item_ix: top.item_ix + added, offset_in_item: top.offset_in_item });
    }

    fn remeasure_message(&self, id: u64) {
        if let Some(r) = self.rows.iter().position(|r| matches!(r, Row::Msg { ix, .. } if self.messages[*ix].id == id)) {
            self.list.remeasure_items(r..r + 1);
        }
    }
}

/// Instagram's list plus our optimistic bubbles it doesn't have yet (matched by text).
fn merge_pending(local: &[Message], mut server: Vec<Message>) -> Vec<Message> {
    let pending: Vec<Message> = local.iter().filter(|m| m.id > LOCAL_IDS && !server.iter().any(|s| s.from_me && same_text(s, m))).cloned().collect();
    // The refresh is only the newest messages: keep the older ones already on screen, so new
    // messages only ever add to the end and the rows you're reading don't shift.
    let first = server.first().map(|m| m.sent_at);
    let mut out: Vec<Message> = local.iter().filter(|m| m.id <= LOCAL_IDS && first.is_some_and(|f| m.sent_at < f) && !server.iter().any(|s| s.id == m.id)).cloned().collect();
    out.append(&mut server);
    out.extend(pending);
    out
}

/// Instagram's inbox sometimes lists a single member for a group; a group name (only groups get
/// one) marks it too.
fn is_group(t: &Thread) -> bool {
    t.members.len() > 1 || t.title.is_some()
}

impl Pane {
    /// Everyone else in the chat: the inbox's list plus whoever sent the loaded messages.
    fn people(&self) -> Vec<u64> {
        let mut out = self.thread.members.clone();
        for m in self.messages.iter().filter(|m| !m.from_me && m.sender != 0) {
            if !out.contains(&m.sender) {
                out.push(m.sender);
            }
        }
        out
    }
}

/// A group's name, else its members' names ("Ana, Bo and 2 others"), else the other person's name.
/// Instagram's bubble cap (measured on instagram.com: `max-width: 564px`, 12 px side padding).
const BUBBLE_MAX: f32 = 564.;
const BUBBLE_PAD_X: f32 = 12.;

/// (lines, widest line, last line) of `text` wrapped at `w` layout px, in layout px.
fn wrapped(text: &str, w: f32, window: &Window) -> (usize, f32, f32) {
    let z = ui::zoom::zoom();
    let (size, _, weight) = Type::Message.metrics();
    let font = gpui_kit::Font { weight, ..gpui_kit::font(ui::FONT) };
    let run = gpui_kit::TextRun { len: text.len(), font, color: gpui_kit::black(), background_color: None, underline: None, strikethrough: None };
    let Ok(lines) = window.text_system().shape_text(text.to_owned().into(), gpui_kit::px(size * z), &[run], Some(gpui_kit::px(w * z)), None) else { return (1, w, w) };
    let (mut count, mut widest, mut last) = (0, 0f32, 0f32);
    for l in &lines {
        // A wrapped line starts at its boundary glyph; the last one ends at the text's width.
        let starts: Vec<f32> = std::iter::once(0.).chain(l.wrap_boundaries.iter().filter_map(|b| Some(l.unwrapped_layout.runs.get(b.run_ix)?.glyphs.get(b.glyph_ix)?.position.x.as_f32()))).collect();
        let end = l.unwrapped_layout.width.as_f32();
        for (i, s) in starts.iter().enumerate() {
            last = starts.get(i + 1).copied().unwrap_or(end) - s;
            widest = widest.max(last);
        }
        count += starts.len();
    }
    (count, widest / z, last / z)
}

/// The width a message's text gets, at most `max` layout px. The bubble hugs its widest line
/// instead of filling the column, and when a short last line would dangle (one or two words under
/// a long line) the text is balanced: the narrowest width that keeps the same number of lines, so
/// the lines come out even. Cached per text and width, since shaping is the expensive part.
fn fit_width(text: &str, max: f32, window: &Window) -> f32 {
    thread_local!(static FIT: std::cell::RefCell<HashMap<(u64, u32, u32), f32>> = Default::default());
    let key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        (h.finish(), max.round() as u32, (ui::zoom::zoom() * 100.) as u32)
    };
    if let Some(w) = FIT.with(|f| f.borrow().get(&key).copied()) {
        return w;
    }
    let (n, widest, last) = wrapped(text, max, window);
    let w = if (2..=4).contains(&n) && last < widest * 0.3 {
        let (mut lo, mut hi) = (max * 0.4, max);
        for _ in 0..7 {
            let mid = (lo + hi) / 2.;
            if wrapped(text, mid, window).0 == n { hi = mid } else { lo = mid }
        }
        wrapped(text, hi, window).1
    } else {
        widest
    };
    // +1: the text element must wrap at the same places it was measured at.
    let w = (w.ceil() + 1.).min(max);
    FIT.with(|f| {
        let mut f = f.borrow_mut();
        if f.len() > 4096 {
            f.clear();
        }
        f.insert(key, w);
    });
    w
}

/// Minutes since the other person in a 1:1 was active (0 = now): Instagram's live activity status.
fn active_of(cx: &gpui_kit::App, t: &Thread) -> Option<i64> {
    (t.members.len() <= 1).then(|| crate::presence::active_ago(cx, t.user)).flatten().or(t.active_ago)
}

/// Someone's nickname in this chat, if one is set.
fn nickname_of(t: &Thread, u: u64) -> Option<&str> {
    t.nicknames.iter().find(|(who, _)| *who == u).map(|(_, n)| n.as_str())
}

fn thread_name(cx: &gpui_kit::App, t: &Thread) -> String {
    if let Some(title) = &t.title {
        return title.clone();
    }
    let names: Vec<String> = t.members.iter().map(|&u| nickname_of(t, u).map(str::to_owned).unwrap_or_else(|| user(cx, u).name.to_string())).collect();
    match names.len() {
        0 => user(cx, t.user).name.to_string(),
        1 | 2 => names.join(" and "),
        n => format!("{}, {} and {} others", names[0], names[1], n - 2),
    }
}

/// New chats you start get ids from this range until Instagram creates the real thread.
const DRAFTS: u64 = 0xD0 << 56;

fn draft_id(user: u64) -> u64 {
    DRAFTS | (user & ((1 << 56) - 1))
}

fn is_draft(id: u64) -> bool {
    id >> 56 == 0xD0
}

/// Unread, unmuted threads whose newest message is someone else's and arrived since `old`.
fn new_incoming<'a>(old: &[Thread], new: &'a [Thread]) -> Vec<&'a Thread> {
    new.iter()
        .filter(|t| t.unread && !t.muted && !t.last_from_me)
        .filter(|t| old.iter().find(|o| o.id == t.id).is_none_or(|o| t.last_at > o.last_at))
        .collect()
}

fn same_text(a: &Message, b: &Message) -> bool {
    matches!((&a.body, &b.body), (MessageBody::Text(x), MessageBody::Text(y)) if x.trim() == y.trim())
}

impl MessagesView {
    /// Users of the most recent threads (one face per conversation), for the Messages pill.
    pub fn recent_people(&self, n: usize) -> Vec<u64> {
        self.threads.iter().flatten().take(n).map(|t| t.user).collect()
    }

    /// The chat open in the pane, if any.
    pub fn open_thread_id(&self) -> Option<u64> {
        self.pane.as_ref().map(|p| p.thread.id)
    }

    pub fn unread_threads(&self) -> u32 {
        self.threads.iter().flatten().filter(|t| t.unread).count() as u32
    }
}

// Ctrl+V in the composer (bound in main.rs over the text box's own Paste, which runs before any key
// listener): attach a copied image or files, else paste the text.
gpui_kit::actions!(messages, [PasteMedia]);

pub struct MessagesView {
    threads: Option<Vec<Thread>>,
    /// Your music note's 30 s preview (your note itself is `my_note`).
    my_note_audio: Option<String>,
    inbox_w: f32,
    /// Splitter drag in progress: (pointer x, width) at mouse-down, logical px.
    split_drag: Option<(f32, f32)>,
    inbox: ListState,
    pane: Option<Pane>,
    /// Previous pane fading out during a switch.
    leaving: Option<(Pane, Animated<f32>)>,
    /// The last few chats you left, newest last: reopening one shows it at once, where you were,
    /// with your unsent text, while it refreshes.
    recent: Vec<(u64, Recent)>,
    /// Messages that failed while offline: sent again, in order, once the connection is back.
    offline: Vec<(Thread, u64, String, Option<Message>)>,
    /// The inbox row under the mouse, and chats being fetched ahead because of it.
    hovered: Option<u64>,
    prefetching: std::collections::HashSet<u64>,
    /// When the last hover preload went out: sweeping the mouse over the inbox mustn't fire one
    /// message-list query per row (Instagram rate limits that query).
    last_prefetch: Option<std::time::Instant>,
    composer: Entity<TextareaState>,
    send: Animated<f32>,
    has_text: bool,
    /// Messages is the screen on show.
    visible: bool,
    /// Lumen's window is focused; new messages notify in-app then, through Windows otherwise.
    focused: bool,
    /// "Message requests" instead of the inbox list.
    requests: bool,
    /// Conversation details column beside the thread: your choice, else shown when the window is wide.
    details: Option<bool>,
    /// Local mute toggles by thread id.
    mute: HashMap<u64, bool>,
    /// "Replying to <name>" above the composer.
    reply_to: Option<SharedString>,
    /// The message being replied to (sent with Instagram's reply link).
    reply_msg: Option<Message>,
    /// The "Requests" folder; `None` until loaded.
    request_threads: Option<Vec<Thread>>,
    request_err: Option<String>,
    /// Composer emoji picker.
    emoji_open: bool,
    emoji_p: Animated<f32>,
    new_msg: Option<NewMessage>,
    /// Your current note, shown first in the notes tray.
    my_note: Option<String>,
    /// Everyone's notes from Instagram's notes tray: (user, note, music url). Popup id = the user.
    tray: Vec<(u64, String, Option<String>)>,
    /// GIF / sticker panel over the composer.
    gifs: Option<GifPanel>,
    /// Photos / videos waiting in the composer (sent with the next Send, like Discord).
    attachments: Vec<Attachment>,
    /// Your message being edited (its id); Send saves the edit.
    editing: Option<u64>,
    /// Message being forwarded (picker open).
    forwarding: Option<Message>,
    /// Ctrl+F in the open chat.
    search: Option<ThreadSearch>,
    /// Voice note being recorded (the recorder lives on a worker; `None` until it started).
    recording: Option<Recording>,
    /// Note popup: `Some(0)` yours, else the thread whose partner's note is open.
    note_open: Option<u64>,
    /// "Send message" box under someone's note.
    note_reply: Option<Entity<InputState>>,
    /// Note popup open / close (scrim fade, card spring).
    note_anim: Animated<f32>,
    /// The popup is animating out (dropped once it's gone).
    note_closing: bool,
    live: Option<LiveWatch>,
    /// Filter box above the chat list.
    inbox_query: Entity<InputState>,
    /// What's typed in it, trimmed and lowercased.
    inbox_filter: String,
    /// Cursor of the next page of chats; `None` once they're all loaded.
    inbox_next: Option<String>,
    /// Chats from later pages, kept when a refresh brings the first page again.
    older_threads: Vec<Thread>,
    loading_older: bool,
    _load: Task<()>,
    _subs: Vec<gpui_kit::Subscription>,
}

/// Optimistic sent messages get ids from the top of the range so they never collide with loaded ones.
const LOCAL_IDS: u64 = u64::MAX / 2;

/// "New message" dialog: search people, pick one to open your conversation with them.
struct NewMessage {
    input: Entity<InputState>,
    hits: Vec<u64>,
    _search: Option<Task<()>>,
    _sub: gpui_kit::Subscription,
}

/// The composer's GIF / sticker picker.
struct GifPanel {
    stickers: bool,
    input: Entity<InputState>,
    /// `None` while searching.
    results: Option<Vec<crate::data::GifItem>>,
    /// Why the search came back empty (offline, logged out…).
    error: Option<String>,
    thumbs: HashMap<String, Arc<gpui_kit::RenderImage>>,
    _search: Option<Task<()>>,
    _sub: gpui_kit::Subscription,
}

/// Ctrl+F: matching messages (ids, oldest first) and the one on screen.
struct ThreadSearch {
    input: Entity<InputState>,
    hits: Vec<u64>,
    at: usize,
    _sub: gpui_kit::Subscription,
}

/// Pinned chats first, otherwise Instagram's order.
fn pin_sort(list: &mut [Thread]) {
    list.sort_by_key(|t| !t.pinned);
}

/// A file waiting to be sent.
struct Attachment {
    id: u64,
    name: String,
    mime: &'static str,
    bytes: Arc<Vec<u8>>,
    /// Small preview for images (`None` for videos, or until decoded).
    preview: Option<Arc<gpui_kit::RenderImage>>,
}

/// File type Instagram takes, from the name or the bytes.
fn media_mime(name: &str, bytes: &[u8]) -> Option<&'static str> {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "heic" => "image/heic",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        _ => match bytes {
            [0x89, b'P', b'N', b'G', ..] => "image/png",
            [0xFF, 0xD8, ..] => "image/jpeg",
            [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
            _ => return None,
        },
    })
}

struct Recording {
    started: std::time::Instant,
    recorder: Arc<Mutex<Option<net::capture::Recorder>>>,
}

/// What the dm-watch thread fetched, handed to the UI task.
#[derive(Default)]
struct Mailbox {
    inbox: Option<Vec<Thread>>,
    thread: Option<(u64, Vec<Message>)>,
    /// Clicks and replies from Windows notifications.
    actions: Vec<net::toast::Action>,
    waker: Option<Waker>,
}

/// Live mode: `net::watch::Watch` polling through the DataSource while the window is focused.
struct LiveWatch {
    watch: net::watch::Watch,
    toasts: net::toast::Toasts,
    /// The thread the watch fetches (the closure needs the whole `Thread`, Watch only passes an id).
    open: Arc<Mutex<Option<Thread>>>,
    _rx: Task<()>,
}

impl LiveWatch {
    fn start(data: Arc<dyn crate::data::DataSource>, cx: &mut Context<MessagesView>) -> Self {
        use net::api::{DirectMessage, InboxThread, Page};
        let open: Arc<Mutex<Option<Thread>>> = Arc::default();
        let mail: Arc<Mutex<Mailbox>> = Arc::default();
        // Fetched data waits here until Watch says it changed; Watch compares the Debug fingerprints.
        let fetched_inbox: Arc<Mutex<Option<Vec<Thread>>>> = Arc::default();
        let fetched_thread: Arc<Mutex<Option<(u64, Vec<Message>)>>> = Arc::default();
        let (d1, fi) = (data.clone(), fetched_inbox.clone());
        let inbox = move || {
            let threads = d1.threads();
            // The fingerprint rides in the cursor so this doesn't depend on InboxThread's fields.
            let page: Page<InboxThread> = Page { items: vec![], next_cursor: Some(format!("{threads:?}")) };
            *fi.lock().unwrap() = Some(threads);
            Ok(page)
        };
        let (o, ft) = (open.clone(), fetched_thread.clone());
        let thread = move |_: &str| {
            let Some(th) = o.lock().unwrap().clone() else { return Ok(Vec::new()) };
            let messages = data.messages(&th);
            let fp = vec![DirectMessage { id: th.id.to_string(), sender_fbid: String::new(), text: Some(format!("{messages:?}")), timestamp_ms: 0, ..Default::default() }];
            *ft.lock().unwrap() = Some((th.id, messages));
            Ok(fp)
        };
        let m = mail.clone();
        let on_update = move |u: net::watch::Update| {
            let mut mb = m.lock().unwrap();
            match u {
                net::watch::Update::Inbox(_) => mb.inbox = fetched_inbox.lock().unwrap().take(),
                net::watch::Update::Thread { .. } => mb.thread = fetched_thread.lock().unwrap().take(),
                net::watch::Update::Error(e) => return eprintln!("[dm-watch] {e}"),
            }
            if let Some(w) = mb.waker.take() {
                w.wake();
            }
        };
        let watch = net::watch::Watch::start(net::watch::Timing::default(), inbox, thread, on_update);
        let m = mail.clone();
        let toasts = net::toast::Toasts::start(move |a| {
            let mut mb = m.lock().unwrap();
            mb.actions.push(a);
            if let Some(w) = mb.waker.take() {
                w.wake();
            }
        });
        let rx = cx.spawn(async move |this, cx| {
            loop {
                let (inbox, thread, actions) = std::future::poll_fn(|c| {
                    let mut mb = mail.lock().unwrap();
                    if mb.inbox.is_some() || mb.thread.is_some() || !mb.actions.is_empty() {
                        Poll::Ready((mb.inbox.take(), mb.thread.take(), std::mem::take(&mut mb.actions)))
                    } else {
                        mb.waker = Some(c.waker().clone());
                        Poll::Pending
                    }
                })
                .await;
                let alive = this.update(cx, |v, cx| {
                    if let Some(t) = inbox {
                        v.apply_inbox(t, cx);
                    }
                    if let Some((id, m)) = thread {
                        v.apply_thread(id, m, cx);
                    }
                    for a in actions {
                        v.toast_action(a, cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        LiveWatch { watch, toasts, open, _rx: rx }
    }
}

impl MessagesView {
    /// Zoom changed: thread rows re-measure; the inbox's fixed row height is rebuilt.
    pub fn on_zoom(&mut self) {
        if let Some(p) = &self.pane {
            p.list.remeasure();
        }
        let n = self.threads.as_ref().map_or(0, |t| t.len());
        self.inbox = ListState::new(n, ListAlignment::Top, px(400.)).with_uniform_item_height(px(ROW_H));
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 6).placeholder("Message...").submit_on_enter(true));
        let sub = cx.subscribe_in(&composer, window, |this, input, ev: &InputEvent, window, cx| match ev {
            InputEvent::Change => {
                let has = !input.read(cx).value().trim().is_empty();
                this.set_has_text(has, cx);
                // Only your keystrokes say "typing", not a draft or a cleared box after sending.
                if let Some(p) = this.pane.as_ref().filter(|_| gpui_kit::Focusable::focus_handle(input.read(cx), cx).is_focused(window)) {
                    crate::presence::typed(cx, &p.thread.clone(), !has);
                }
            }
            InputEvent::PressEnter { shift: false, .. } => this.send_message(window, cx),
            _ => {}
        });
        let inbox_query = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let query_sub = cx.subscribe(&inbox_query, |this, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                this.inbox_filter = input.read(cx).value().trim().to_lowercase();
                cx.notify();
            }
        });
        let data = cx.global::<Data>().0.clone();
        let live = Some(LiveWatch::start(data.clone(), cx));
        if let Some(l) = &live {
            l.watch.set_focused(window.is_window_active());
        }
        let load = cx.spawn(async move |this, cx| {
            let fresh = cx.background_spawn({
                let data = data.clone();
                async move { (data.threads_page(), data.my_note(), data.notes_tray()) }
            });
            // Last launch's inbox from disk, until the real one lands.
            let cached = cx.background_spawn(async move { data.cached_threads() }).await;
            if !cached.is_empty() {
                this.update(cx, |v, cx| {
                    if v.threads.is_some() {
                        return;
                    }
                    crate::data::refresh_users(cx);
                    let mut threads = cached;
                    pin_sort(&mut threads);
                    v.inbox.reset(threads.len());
                    v.threads = Some(threads);
                    cx.notify();
                })
                .ok();
            }
            let ((threads, next), my_note, tray) = fresh.await;
            this.update(cx, |v, cx| {
                crate::data::refresh_users(cx);
                v.my_note = my_note;
                v.my_note_audio = tray.iter().find(|(u, ..)| *u == 0).and_then(|(.., a)| a.clone());
                v.tray = tray.into_iter().filter(|(u, ..)| *u != 0).collect();
                v.inbox_next = next;
                let mut threads = threads;
                pin_sort(&mut threads);
                v.inbox.reset(threads.len());
                v.threads = Some(threads);
                cx.notify();
            })
            .ok();
        });
        Self {
            threads: None,
            my_note_audio: None,
            inbox_w: crate::settings::inbox_w().unwrap_or(INBOX_W),
            split_drag: None,
            inbox: ListState::new(0, ListAlignment::Top, px(400.)).with_uniform_item_height(px(ROW_H)),
            pane: None,
            leaving: None,
            recent: Vec::new(),
            offline: Vec::new(),
            hovered: None,
            prefetching: Default::default(),
            last_prefetch: None,
            composer,
            send: Animated::new(0.0, Spring::MORPH),
            has_text: false,
            visible: false,
            focused: window.is_window_active(),
            requests: false,
            details: None,
            mute: HashMap::new(),
            reply_to: None,
            reply_msg: None,
            request_threads: None,
            request_err: None,
            emoji_open: false,
            emoji_p: Animated::fade(0.0, Spring::SNAPPY),
            new_msg: None,
            my_note: None,
            tray: Vec::new(),
            gifs: None,
            attachments: Vec::new(),
            editing: None,
            forwarding: None,
            search: None,
            recording: None,
            note_open: None,
            note_reply: None,
            note_anim: Animated::fade(0.0, Spring::SMOOTH),
            note_closing: false,
            live,
            inbox_query,
            inbox_filter: String::new(),
            inbox_next: None,
            older_threads: Vec::new(),
            loading_older: false,
            _load: load,
            _subs: vec![sub, query_sub],
        }
    }

    /// Fetch the next page of chats (once at a time) and add the ones not listed yet.
    fn load_older(&mut self, cx: &mut Context<Self>) {
        let Some(cursor) = self.inbox_next.clone().filter(|_| !self.loading_older && self.threads.is_some()) else { return };
        self.loading_older = true;
        let data = cx.global::<Data>().0.clone();
        cx.spawn(async move |this, cx| {
            let (more, next) = cx.background_spawn(async move { data.more_threads(&cursor) }).await;
            this.update(cx, |v, cx| {
                crate::data::refresh_users(cx);
                v.loading_older = false;
                let Some(threads) = v.threads.as_mut() else { return };
                let fresh: Vec<Thread> = more.into_iter().filter(|t| !threads.iter().any(|x| x.id == t.id)).collect();
                // A page with nothing new means the end (or a cursor Instagram ignored).
                v.inbox_next = next.filter(|_| !fresh.is_empty());
                if !fresh.is_empty() {
                    let old = threads.len();
                    threads.extend(fresh.iter().cloned());
                    v.older_threads.extend(fresh);
                    v.inbox.splice(old..old, threads.len() - old);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Chats whose name or members match the filter box, as indexes into `threads`.
    fn inbox_hits(&self, cx: &gpui_kit::App) -> Vec<usize> {
        let q = &self.inbox_filter;
        self.threads
            .iter()
            .flatten()
            .enumerate()
            .filter(|(_, t)| {
                thread_name(cx, t).to_lowercase().contains(q)
                    || std::iter::once(t.user).chain(t.members.iter().copied()).any(|u| {
                        let u = user(cx, u);
                        u.username.to_lowercase().contains(q) || u.name.to_lowercase().contains(q)
                    })
            })
            .map(|(ix, _)| ix)
            .collect()
    }

    fn set_has_text(&mut self, has: bool, cx: &mut Context<Self>) {
        if has != self.has_text {
            self.has_text = has;
            self.send.animate_to(if has { 1.0 } else { 0.0 });
            cx.notify();
        }
    }

    /// The shell says whether Messages is on screen: thread polling runs only then.
    pub fn set_visible(&mut self, on: bool, _cx: &mut Context<Self>) {
        if self.visible == on {
            return;
        }
        self.visible = on;
        if let Some(l) = &self.live {
            l.watch.set_thread(self.pane.as_ref().filter(|_| on).map(|p| p.thread.id.to_string()));
        }
    }

    /// Window focus: full-speed polling while focused, a slow inbox check otherwise.
    pub fn set_focused(&mut self, on: bool) {
        self.focused = on;
        if let Some(l) = &self.live {
            l.watch.set_focused(on);
        }
    }

    pub fn open_thread(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        crate::presence::stop_typing(cx);
        if self.pane.as_ref().is_some_and(|p| p.thread.id == id) {
            return;
        }
        crate::media::stop(cx);
        let Some(thread) = self.threads.as_ref().and_then(|t| t.iter().find(|t| t.id == id)).cloned() else { return };
        if let Some(t) = self.threads.as_mut().and_then(|t| t.iter_mut().find(|t| t.id == id)) {
            t.unread = false;
            t.unread_count = 0;
        }
        let draft = self.composer.read(cx).value().to_string();
        if let Some(old) = self.pane.take() {
            if !old.loading && !is_draft(old.thread.id) {
                self.recent.retain(|(i, _)| *i != old.thread.id);
                let recent = Recent { messages: old.messages.clone(), older_cursor: old.older_cursor.clone(), top: old.list.logical_scroll_top(), following: old.list.is_following_tail(), draft };
                self.recent.push((old.thread.id, recent));
                if self.recent.len() > RECENT_CHATS {
                    self.recent.remove(0);
                }
            }
            let mut fade = Animated::fade(1.0, Spring::SMOOTH);
            fade.animate_to(0.0);
            self.leaving = Some((old, fade));
        }
        self.reply_to = None;
        let mut pane = Pane::new(thread.clone());
        pane.appear.animate_to(1.0);
        // Seen recently: show it right away, where you left it, while it refreshes below.
        let cached = self.recent.iter().position(|(i, _)| *i == id).map(|ix| self.recent.remove(ix).1);
        let draft = cached.as_ref().map(|c| c.draft.clone()).unwrap_or_default();
        if let Some(c) = &cached {
            pane.messages = c.messages.clone();
            pane.older_cursor = c.older_cursor.clone();
            pane.loading = false;
            pane.rebuild_rows();
            if c.following || thread.unread {
                pane.list.set_follow_mode(gpui_kit::FollowMode::Tail);
            } else {
                pane.list.set_follow_mode(gpui_kit::FollowMode::Normal);
                pane.list.scroll_to(c.top);
            }
        }
        let was_cached = cached.is_some();
        self.pane = Some(pane);
        // Each chat keeps its own unsent text.
        self.composer.update(cx, |c, cx| c.set_value(draft.as_str(), window, cx));
        self.set_has_text(!draft.trim().is_empty() || !self.attachments.is_empty(), cx);
        if let Some(l) = &self.live {
            *l.open.lock().unwrap() = Some(thread.clone());
            l.watch.set_thread(self.visible.then(|| id.to_string()));
            l.watch.poke();
        }
        let data = cx.global::<Data>().0.clone();
        let (was_unread, read_at) = (thread.unread, thread.read_at);
        cx.spawn_in(window, async move |this, cx| {
            let ((messages, older), err) = cx
                .background_spawn(async move {
                    net::health::track(|| {
                        let m = data.messages_page(&thread);
                        // Live needs the newest message id, known only once messages have loaded.
                        if thread.unread {
                            data.mark_thread_read(&thread);
                        }
                        m
                    })
                })
                .await;
            this.update(cx, |v, cx| {
                // An empty chat with a reason is a failed load, not an empty chat: say so in the chat.
                if let Some(p) = v.pane.as_mut().filter(|p| p.thread.id == id) {
                    p.load_err = err.filter(|_| messages.is_empty());
                }
                let unread_from = read_at.filter(|_| was_unread).and_then(|r| messages.iter().find(|m| !m.from_me && m.sent_at > r).map(|m| m.id));
                if was_cached {
                    // Already on screen from memory: merge the fresh page in without moving you.
                    if let Some(p) = v.pane.as_mut().filter(|p| p.thread.id == id) {
                        p.unread_from = unread_from;
                    }
                    v.apply_thread(id, messages, cx);
                    if let Some(p) = v.pane.as_mut().filter(|p| p.thread.id == id && p.unread_from.is_some())
                        && let Some(row) = p.rows.iter().position(|r| matches!(r, Row::Divider))
                    {
                        p.list.set_follow_mode(gpui_kit::FollowMode::Normal);
                        p.list.scroll_to(gpui_kit::ListOffset { item_ix: row, offset_in_item: px(0.) });
                    }
                    return;
                }
                if let Some(p) = v.pane.as_mut().filter(|p| p.thread.id == id) {
                    // Opened with unread messages: start at the first one, under a "New messages" line.
                    p.unread_from = unread_from;
                    p.messages = messages;
                    p.older_cursor = older;
                    p.loading = false;
                    p.rebuild_rows();
                    p.list.set_follow_mode(gpui_kit::FollowMode::Tail);
                    if let Some(row) = p.rows.iter().position(|r| matches!(r, Row::Divider)) {
                        p.list.set_follow_mode(gpui_kit::FollowMode::Normal);
                        p.list.scroll_to(gpui_kit::ListOffset { item_ix: row, offset_in_item: px(0.) });
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Resting on a chat row for 80 ms loads its newest page into `recent` (without marking it
    /// read), so clicking it shows the chat at once. Same slots as chats you left, same cap.
    fn prefetch(&mut self, id: u64, cx: &mut Context<Self>) {
        if is_draft(id) || self.pane.as_ref().is_some_and(|p| p.thread.id == id) || self.recent.iter().any(|(i, _)| *i == id) || self.prefetching.contains(&id) {
            return;
        }
        let Some(thread) = self.threads.as_ref().and_then(|t| t.iter().find(|t| t.id == id)).cloned() else { return };
        let data = cx.global::<Data>().0.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(80)).await;
            let go = this
                .update(cx, |v, _| {
                    let spaced = v.last_prefetch.is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
                    let go = spaced && v.hovered == Some(id) && v.prefetching.insert(id);
                    if go {
                        v.last_prefetch = Some(std::time::Instant::now());
                    }
                    go
                })
                .unwrap_or(false);
            if !go {
                return;
            }
            let (messages, older_cursor) = cx.background_spawn(async move { data.messages_page(&thread) }).await;
            this.update(cx, |v, _| {
                v.prefetching.remove(&id);
                // Opened meanwhile, or nothing came back: nothing to keep.
                if messages.is_empty() || v.pane.as_ref().is_some_and(|p| p.thread.id == id) || v.recent.iter().any(|(i, _)| *i == id) {
                    return;
                }
                v.recent.push((id, Recent { messages, older_cursor, top: Default::default(), following: true, draft: String::new() }));
                if v.recent.len() > RECENT_CHATS {
                    v.recent.remove(0);
                }
            })
            .ok();
        })
        .detach();
    }

    /// The page above what's loaded, when the top of the chat scrolls into view. A failed fetch
    /// waits 3 s before trying again.
    fn load_older_messages(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.pane.as_mut() else { return };
        if p.loading || p.loading_older || p.older_retry.is_some_and(|t| t > std::time::Instant::now()) {
            return;
        }
        let Some(cursor) = p.older_cursor.clone() else { return };
        p.loading_older = true;
        let (data, thread, id) = (cx.global::<Data>().0.clone(), p.thread.clone(), p.thread.id);
        cx.spawn(async move |this, cx| {
            let c = cursor.clone();
            let (older, next) = cx.background_spawn(async move { data.older_messages(&thread, &c) }).await;
            this.update(cx, |v, cx| {
                let Some(p) = v.pane.as_mut().filter(|p| p.thread.id == id) else { return };
                p.loading_older = false;
                if older.is_empty() && next.as_deref() == Some(cursor.as_str()) {
                    p.older_retry = Some(std::time::Instant::now() + Duration::from_secs(3));
                    return;
                }
                if let (Some(first), Some(newest)) = (p.messages.first(), older.iter().map(|m| m.sent_at).max())
                    && newest > first.sent_at
                {
                    eprintln!("[dm] older page isn't older ({newest} > {}): check the paging direction", first.sent_at);
                }
                p.prepend(older, next);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Live inbox refresh: newest list from Instagram, the open thread stays read.
    fn apply_inbox(&mut self, mut threads: Vec<Thread>, cx: &mut Context<Self>) {
        crate::data::refresh_users(cx);
        // A new chat you started: once Instagram lists the real thread, the pane moves onto it.
        if let Some(p) = self.pane.as_mut().filter(|p| is_draft(p.thread.id) && !threads.iter().any(|t| t.id == p.thread.id))
            && let Some(real) = threads.iter().find(|t| t.members == p.thread.members)
        {
            p.thread = real.clone();
            if let Some(l) = &self.live {
                *l.open.lock().unwrap() = Some(real.clone());
                l.watch.set_thread(self.visible.then(|| real.id.to_string()));
                l.watch.poke();
            }
        }
        // Keep a draft listed until then.
        if let Some(p) = self.pane.as_ref().filter(|p| is_draft(p.thread.id) && !threads.iter().any(|t| t.id == p.thread.id)) {
            threads.insert(0, p.thread.clone());
        }
        let on_screen = self.pane.as_ref().map(|p| p.thread.id).filter(|_| self.visible && self.focused);
        if let Some(old) = &self.threads {
            for t in new_incoming(old, &threads).into_iter().filter(|t| Some(t.id) != on_screen) {
                eprintln!("[dm] new message shown {:?}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() % 100_000).unwrap_or(0));
                let name = thread_name(cx, t);
                if self.focused {
                    let id = t.id;
                    crate::shell::toast_open(cx, name, t.preview.clone(), 2, move |cx| crate::shell::open_thread(cx, id));
                } else {
                    net::taskbar::flash();
                    // Game mode: the badge and flash only, no pop-up over the game.
                    if let Some(l) = self.live.as_ref().filter(|_| !net::taskbar::game_running()) {
                        l.toasts.show(&t.id.to_string(), &name, &t.preview);
                    }
                }
            }
        }
        // The open thread counts as read only while you can actually see it.
        if let Some(t) = on_screen.and_then(|id| threads.iter_mut().find(|t| t.id == id)) {
            if t.unread {
                let (data, th) = (cx.global::<Data>().0.clone(), t.clone());
                cx.background_spawn(async move { data.mark_thread_read(&th) }).detach();
            }
            t.unread = false;
            t.unread_count = 0;
        }
        pin_sort(&mut threads);
        // The refresh is the first page only: keep the older chats loaded by scrolling.
        self.older_threads.retain(|o| !threads.iter().any(|t| t.id == o.id));
        threads.extend(self.older_threads.iter().cloned());
        // Rows have one fixed height, so only a change in count touches the list; splicing the whole
        // range on every refresh reset the scroll position (the inbox jumped and flickered).
        let (old, new) = (self.threads.as_ref().map_or(0, |t| t.len()), threads.len());
        if new > old {
            self.inbox.splice(old..old, new - old);
        } else if new < old {
            self.inbox.splice(new..old, 0);
        }
        self.threads = Some(threads);
        cx.notify();
    }

    /// A Windows notification was clicked (open that chat) or answered from its Reply box.
    fn toast_action(&mut self, a: net::toast::Action, cx: &mut Context<Self>) {
        let (tag, reply) = match a {
            net::toast::Action::Open { tag } => (tag, None),
            net::toast::Action::Reply { tag, text } => (tag, Some(text)),
            // Call toasts come from `crate::call`'s own notifier.
            net::toast::Action::Call { .. } | net::toast::Action::CallIgnore => return,
        };
        let Some(thread) = tag.parse::<u64>().ok().and_then(|id| self.threads.iter().flatten().find(|t| t.id == id).cloned()) else { return };
        let Some(text) = reply else {
            crate::shell::open_thread(cx, thread.id);
            crate::shell::bring_to_front(cx);
            return;
        };
        let data = cx.global::<Data>().0.clone();
        cx.spawn(async move |this, cx| {
            let (th, t) = (thread.clone(), text.clone());
            let result = cx.background_spawn(async move { data.send_message(&th, &t) }).await;
            this.update(cx, |v, cx| match result {
                Ok(()) => {
                    if let Some(l) = &v.live {
                        l.watch.poke();
                    }
                }
                Err(e) => {
                    eprintln!("[action] notification reply: {e}");
                    let name = thread_name(cx, &thread);
                    match (&v.live, v.focused) {
                        (Some(l), false) => l.toasts.show(&thread.id.to_string(), &format!("Couldn't send to {name}"), &text),
                        _ => crate::shell::toast(cx, "Couldn't send message", format!("Your reply to {name} wasn't sent."), 3),
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Live thread refresh: merge in place; Tail follow keeps the bottom pinned only if you're there.
    fn apply_thread(&mut self, id: u64, server: Vec<Message>, cx: &mut Context<Self>) {
        let watching = self.visible && self.focused;
        let Some(p) = self.pane.as_mut().filter(|p| p.thread.id == id && !p.loading) else { return };
        // Read receipts: a new message from them while you're looking at the chat is read.
        let newest_theirs = server.iter().filter(|m| !m.from_me).map(|m| m.id).last();
        let had = |mid: u64| p.messages.iter().any(|m| m.id == mid);
        if watching && newest_theirs.is_some_and(|mid| !had(mid)) {
            let (data, th) = (cx.global::<Data>().0.clone(), p.thread.clone());
            cx.background_spawn(async move { data.mark_thread_read(&th) }).detach();
        }
        let merged = merge_pending(&p.messages, server);
        // Same list: nothing to do (re-laying out every row is what made the chat flicker).
        let fp = |m: &Message| format!("{m:?}");
        if merged.len() == p.messages.len() && merged.iter().zip(&p.messages).all(|(a, b)| fp(a) == fp(b)) {
            return;
        }
        // Reactions or edits change an older row's height: remeasure just those.
        let changed: Vec<u64> = merged.iter().filter(|m| p.messages.iter().find(|o| o.id == m.id).is_some_and(|o| fp(o) != fp(m))).map(|m| m.id).collect();
        // Scrolled up reading: stay on the same message instead of being pulled to the bottom.
        let following = p.list.is_following_tail();
        let top = p.list.logical_scroll_top();
        let anchor = p.rows.get(top.item_ix..).into_iter().flatten().find_map(|r| match r {
            Row::Msg { ix, .. } => Some(p.messages[*ix].id),
            _ => None,
        });
        if !following && p.scroll.is_none() {
            p.unread += merged.iter().filter(|m| !m.from_me && !had(m.id)).count();
        }
        p.messages = merged;
        p.rebuild_rows();
        for id in changed {
            p.remeasure_message(id);
        }
        if !following
            && let Some(id) = anchor
            && let Some(row) = p.rows.iter().position(|r| matches!(r, Row::Msg { ix, .. } if p.messages[*ix].id == id))
            && row != top.item_ix
        {
            p.list.scroll_to(gpui_kit::ListOffset { item_ix: row, offset_in_item: top.offset_in_item });
        }
        cx.notify();
    }

    fn send_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::presence::stop_typing(cx);
        let text = self.composer.read(cx).value().trim().to_string();
        if !self.attachments.is_empty() {
            self.send_attachments(cx);
            if text.is_empty() {
                self.set_has_text(false, cx);
                return;
            }
        }
        if text.is_empty() {
            return;
        }
        if let Some(mid) = self.editing.take() {
            self.composer.update(cx, |c, cx| c.set_value("", window, cx));
            self.set_has_text(false, cx);
            return self.save_edit(mid, text, cx);
        }
        let Some(p) = self.pane.as_mut().filter(|p| !p.loading) else { return };
        let id = u64::MAX - p.messages.len() as u64;
        p.messages.push(Message {
            id,
            thread: p.thread.id,
            from_me: true,
            sender: 0,
            sent_at: mock::now(),
            body: MessageBody::Text(text.clone()),
            reactions: Vec::new(),
            reactors: Vec::new(),
            nickname: None,
            reply: self.reply_msg.as_ref().map(|r| (if r.from_me { "you".into() } else { r.nickname.clone().unwrap_or_default() }, match &r.body { MessageBody::Text(t) => t.clone(), _ => "Attachment".into() })),
            reply_id: self.reply_msg.as_ref().map(|r| r.id),
            quote: None,
        });
        let mut fly = Animated::new(1.0, Spring::MORPH);
        fly.animate_to(0.0);
        p.flight = Some((id, fly));
        p.rebuild_rows();
        // Scroll with a spring instead of tail-follow's instant jump; the target is refined
        // each frame from the new row's measured bounds.
        p.list.set_follow_mode(gpui_kit::FollowMode::Normal);
        let mut s = Animated::new(0.0, Spring::SMOOTH);
        s.animate_to(48.0);
        p.scroll = Some((s, 0.0));
        let thread = p.thread.clone();
        // The conversation jumps to the top of the inbox with the new preview.
        if let Some(list) = self.threads.as_mut()
            && let Some(i) = list.iter().position(|t| t.id == thread.id)
        {
            let mut t = list.remove(i);
            t.preview = format!("You: {text}");
            t.last_at = mock::now();
            list.insert(0, t);
            // Top of the unpinned ones: pinned chats stay above (the sort is stable).
            pin_sort(list);
        }
        self.reply_to = None;
        let reply = self.reply_msg.take();
        self.composer.update(cx, |c, cx| c.set_value("", window, cx));
        self.set_has_text(false, cx);
        self.deliver(thread, id, text, reply, cx);
        cx.notify();
    }

    /// Send (or resend) an optimistic bubble; on failure it shows "Couldn't send · Retry".
    fn deliver(&mut self, thread: Thread, id: u64, text: String, reply: Option<Message>, cx: &mut Context<Self>) {
        let data = cx.global::<Data>().0.clone();
        let tid = thread.id;
        let (thread_again, text_again, reply_again) = (thread.clone(), text.clone(), reply.clone());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    match &reply {
                        Some(m) => data.send_reply(&thread, &text, m),
                        None => data.send_message(&thread, &text),
                    }
                })
                .await;
            this.update(cx, |v, cx| {
                match result {
                    Ok(()) => {
                        if let Some(l) = &v.live {
                            l.watch.poke();
                        }
                    }
                    Err(e) => {
                        eprintln!("[action] send message: {e}");
                        if let Some(p) = v.pane.as_mut().filter(|p| p.thread.id == tid) {
                            p.failed.insert(id);
                            p.remeasure_message(id);
                        }
                        if net::health::state() == net::health::Health::Offline {
                            // It goes out by itself when the connection is back.
                            v.offline.push((thread_again, id, text_again, reply_again));
                        } else {
                            crate::shell::toast(cx, "Couldn't send message", "Check your connection and try again.", 3);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Three panes on a wide window: the details column shows by itself once the chat would
    /// still have 700 px beside it, unless you closed it.
    fn details_shown(&self, window: &Window) -> bool {
        self.details.unwrap_or_else(|| f32::from(ui::zoom::viewport(window).width) - crate::shell::SIDEBAR_W - self.inbox_w >= 1000.)
    }

    /// Back online: send what waited, oldest first.
    pub fn flush_offline(&mut self, cx: &mut Context<Self>) {
        for (thread, id, text, reply) in std::mem::take(&mut self.offline) {
            if let Some(p) = self.pane.as_mut().filter(|p| p.thread.id == thread.id) {
                p.failed.remove(&id);
                p.remeasure_message(id);
            }
            self.deliver(thread, id, text, reply, cx);
        }
        cx.notify();
    }

    fn retry(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(p) = self.pane.as_mut() else { return };
        let Some(MessageBody::Text(text)) = p.messages.iter().find(|m| m.id == id).map(|m| m.body.clone()) else { return };
        p.failed.remove(&id);
        p.remeasure_message(id);
        let thread = p.thread.clone();
        self.deliver(thread, id, text, None, cx);
        cx.notify();
    }

    /// Open a note's popup (0: yours). A music note starts its song, like Instagram.
    fn open_note(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.note_open = Some(id);
        self.note_closing = false;
        self.note_anim.snap(0.0);
        self.note_anim.set_spring(Spring::SMOOTH);
        self.note_anim.animate_to(1.0);
        // Theirs: a reply box. Yours: the box for a new note (Instagram caps notes at 60 characters).
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(if id == 0 { "Share a thought..." } else { "Send message" }));
        let sub = cx.subscribe_in(&input, window, move |this, input, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                let text = input.read(cx).value().trim().to_string();
                if id == 0 {
                    this.post_note(text, cx);
                } else if !text.is_empty() {
                    this.reply_to_note(id, text, window, cx);
                }
            }
        });
        self._subs.push(sub);
        input.update(cx, |i, cx| i.focus(window, cx));
        self.note_reply = Some(input);
        // Yours too (id 0): a music note plays its song.
        if let Some(url) = self.note_of(id).and_then(|n| n.2) {
            crate::media::toggle_audio(cx, &format!("note-{id}"), &url);
        }
        cx.notify();
    }

    /// Close the note popup: it animates out, then `render` drops it.
    fn close_note(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.note_open {
            crate::media::stop_if(cx, &format!("note-{id}"));
        }
        // Everything stays until the card has faded out.
        self.note_closing = true;
        // Out faster than in, and done once it's nearly gone rather than fully settled.
        self.note_anim.set_spring(Spring::SNAPPY);
        self.note_anim.animate_to(0.0);
        cx.notify();
    }

    /// A note by popup id: a tray author's (user id) or a 1:1 thread's partner's: (user, note, music url).
    fn note_of(&self, id: u64) -> Option<(u64, Option<String>, Option<String>)> {
        if id == 0 {
            return Some((0, self.my_note.clone(), self.my_note_audio.clone()));
        }
        if let Some((u, n, a)) = self.tray.iter().find(|(u, ..)| *u == id) {
            return Some((*u, Some(n.clone()), a.clone()));
        }
        self.threads.iter().flatten().find(|t| t.id == id).map(|t| (t.user, t.note.clone(), t.note_audio.clone()))
    }

    /// Share `text` as your note (shown at once; put back with a toast if Instagram refuses).
    fn post_note(&mut self, text: String, cx: &mut Context<Self>) {
        let text: String = text.trim().chars().take(60).collect();
        if text.is_empty() {
            return;
        }
        let before = self.my_note.replace(text.clone());
        self.my_note_audio = None;
        self.close_note(cx);
        let data = cx.global::<Data>().0.clone();
        cx.spawn(async move |this, cx| {
            let res = cx.background_spawn(async move { data.post_note(&text) }).await;
            this.update(cx, |v, cx| match res {
                Ok(()) => crate::shell::toast(cx, "Note shared", "", 0),
                Err(e) => {
                    eprintln!("[action] note: {e}");
                    v.my_note = before;
                    crate::shell::toast(cx, "Couldn't share your note", "Try again in a moment.", 3);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn delete_note(&mut self, cx: &mut Context<Self>) {
        let (before, audio) = (self.my_note.take(), self.my_note_audio.take());
        self.close_note(cx);
        let data = cx.global::<Data>().0.clone();
        cx.spawn(async move |this, cx| {
            let res = cx.background_spawn(async move { data.delete_note() }).await;
            this.update(cx, |v, cx| match res {
                Ok(()) => crate::shell::toast(cx, "Note deleted", "", 0),
                Err(e) => {
                    eprintln!("[action] delete note: {e}");
                    (v.my_note, v.my_note_audio) = (before, audio);
                    crate::shell::toast(cx, "Couldn't delete your note", "Try again in a moment.", 3);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Reply to someone's note: it goes to your chat with them (a new one if there's none yet).
    fn reply_to_note(&mut self, id: u64, text: String, _: &mut Window, cx: &mut Context<Self>) {
        let Some((user, ..)) = self.note_of(id) else { return };
        let thread = self.threads.iter().flatten().find(|t| t.id == id || (t.user == user && t.members.len() == 1 && t.title.is_none())).cloned().unwrap_or_else(|| Thread {
            id: draft_id(user), user, members: vec![user], title: None, last_from_me: false, seen_at: None, preview: String::new(), last_at: mock::now(), unread: false, message_count: 0, muted: false, active_ago: None, unread_count: 0, note: None, note_audio: None, pinned: false, icon: None, read_at: None, nicknames: Vec::new(),
        });
        self.close_note(cx);
        let data = cx.global::<Data>().0.clone();
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { data.send_message(&thread, &text) }).await;
            this.update(cx, |v, cx| match result {
                Ok(()) => {
                    if let Some(l) = &v.live {
                        l.watch.poke();
                    }
                    crate::shell::toast(cx, "Sent", "", 0);
                }
                Err(e) => {
                    eprintln!("[action] note reply: {e}");
                    crate::shell::toast(cx, "Couldn't send message", "Try again in a moment.", 3);
                }
            })
            .ok();
        })
        .detach();
    }

    /// The note popup: bubble over a big avatar, then reply (theirs) or note actions (yours).
    fn note_popup(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.note_open?;
        let t = theme(cx).clone();
        let (who, note, audio) = if id == 0 {
            (user(cx, 0).clone(), self.my_note.clone(), None)
        } else {
            let (u, note, audio) = self.note_of(id)?;
            (user(cx, u).clone(), note, audio)
        };
        let key = format!("note-{id}");
        let playing = crate::media::is_playing(cx, &key);
        // Music notes are "♫ title · artist": title line, artist line.
        // A note is text, a song line ("♫ title · artist"), or text over a song line.
        let (body, song) = match note.as_deref() {
            Some(n) => (n.lines().find(|l| !l.starts_with('\u{266B}')).map(str::to_string), n.lines().find(|l| l.starts_with('\u{266B}')).map(|l| l.trim_start_matches('\u{266B}').trim().to_string())),
            None => (Some("Share a thought...".to_string()), None),
        };
        let (title, artist) = match song.as_deref().map(|s| s.split_once(" · ").map_or((s, None), |(a, b)| (a, Some(b)))) {
            Some((a, b)) => (Some(a.to_string()), b.map(str::to_string)),
            None => (None, None),
        };
        let bubble = div()
            .id("note-bubble")
            .max_w(px(300.))
            .px_4()
            .py_3()
            .rounded(px(24.))
            .bg(t.surface3)
            .shadow(t.e2())
            .flex()
            .flex_col()
            .items_center()
            .when_some(audio.clone(), |d, url| {
                let key = key.clone();
                d.cursor_pointer().on_click(move |_, _, cx| crate::media::toggle_audio(cx, &key, &url))
            })
            .gap_1()
            .when_some(body, |d, b| d.child(div().type_style(Type::Body).text_color(if note.is_some() { t.text } else { t.text_tertiary }).line_clamp(3).child(emoji_text(&b))))
            .when_some(title, |d, title| {
                d.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .when(audio.is_some(), |d| d.child(ui::icon(if playing { "pause" } else { "play" }, 16., t.text)))
                        .child(div().type_style(Type::CalloutStrong).text_color(t.text).line_clamp(1).child(format!("\u{266B} {title}"))),
                )
            })
            .when_some(artist, |d, a| d.child(div().type_style(Type::Callout).text_color(t.text_secondary).child(a)));
        let footer: AnyElement = if id == 0 {
            div()
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .when(note.is_some(), |d| d.child(div().type_style(Type::Caption).text_color(t.text_secondary).child("Shared with followers you follow back")))
                .when_some(self.note_reply.clone(), |d, input| {
                    d.child(div().w_full().h(px(44.)).px_4().rounded(radius::FULL).border_1().border_color(t.border_subtle).flex().items_center().type_style(Type::Body).child(Input::new(&input)))
                })
                .child(
                    Pressable::new("note-new")
                        .radius(radius::LG)
                        .fill(t.accent_fill)
                        .w_full()
                        .h(px(44.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            let text = this.note_reply.as_ref().map(|i| i.read(cx).value().to_string()).unwrap_or_default();
                            this.post_note(text, cx);
                        }))
                        .child(div().type_style(Type::BodyStrong).text_color(t.on_accent_fill).child(if note.is_some() { "Leave a new note" } else { "Share a note" })),
                )
                .when(note.is_some(), |d| {
                    d.child(
                        div()
                            .id("note-delete")
                            .cursor_pointer()
                            .type_style(Type::BodyStrong)
                            .text_color(t.accent)
                            .on_click(cx.listener(|this, _, _, cx| this.delete_note(cx)))
                            .child("Delete note"),
                    )
                })
                .into_any_element()
        } else {
            match &self.note_reply {
                Some(input) => div()
                    .w_full()
                    .h(px(44.))
                    .px_4()
                    .rounded(radius::FULL)
                    .border_1()
                    .border_color(t.border_subtle)
                    .flex()
                    .items_center()
                    .type_style(Type::Body)
                    .child(Input::new(input))
                    .into_any_element(),
                None => div().into_any_element(),
            }
        };
        let a = self.note_anim.value().clamp(0., 1.2);
        Some(
            div()
                .id("note-popup")
                .absolute()
                .inset_0()
                // Clicks reach the inbox again the moment you dismiss.
                .when(!self.note_closing, |d| d.occlude())
                .bg(gpui_kit::hsla(0., 0., 0., 0.6 * a.min(1.)))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| this.close_note(cx)))
                .child(
                    div()
                        .id("note-card")
                        .relative()
                        .top(px((1. - a) * 16.))
                        .opacity(a.min(1.))
                        .w(px(400. * (0.96 + 0.04 * a)))
                        .px_6()
                        .pt_6()
                        .pb_6()
                        .rounded(radius::XL)
                        .bg(t.surface1)
                        .shadow(t.e2())
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_4()
                        // Clicks inside the card don't close it.
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(div().relative().pt(px(56.)).flex().flex_col().items_center().child(user_avatar(&who, 180., window, cx)).child(div().absolute().top_0().child(bubble)))
                        .child(div().type_style(Type::Title2).font_weight(FontWeight::SEMIBOLD).text_color(t.text).child(if id == 0 { "Your note".to_string() } else { who.username.to_string() }))
                        .child(footer),
                )
                .into_any_element(),
        )
    }

    /// Edit: the message's text goes into the composer; Send saves it.
    fn start_edit(&mut self, mid: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.pane.as_ref().and_then(|p| p.messages.iter().find(|m| m.id == mid)).and_then(|m| match &m.body {
            MessageBody::Text(t) => Some(t.clone()),
            _ => None,
        }) else {
            return;
        };
        if let Some(p) = self.pane.as_mut() {
            p.menu = None;
        }
        self.editing = Some(mid);
        self.reply_to = None;
        self.reply_msg = None;
        self.composer.update(cx, |c, cx| {
            c.set_value(text, window, cx);
            c.focus(window, cx);
        });
        self.set_has_text(true, cx);
        cx.notify();
    }

    fn save_edit(&mut self, mid: u64, text: String, cx: &mut Context<Self>) {
        let Some(p) = self.pane.as_mut() else { return };
        let Some(m) = p.messages.iter_mut().find(|m| m.id == mid) else { return };
        let before = m.body.clone();
        m.body = MessageBody::Text(text.clone());
        let (msg, thread, tid) = (m.clone(), p.thread.clone(), p.thread.id);
        p.rebuild_rows();
        p.remeasure_message(mid);
        let this = cx.entity().downgrade();
        crate::data::act(
            cx,
            "edit the message",
            move |cx| {
                let _ = this.update(cx, |v, cx| {
                    if let Some(m) = v.pane.as_mut().filter(|p| p.thread.id == tid).and_then(|p| p.messages.iter_mut().find(|m| m.id == mid)) {
                        m.body = before;
                    }
                    cx.notify();
                });
            },
            move |d| d.edit_message(&thread, &msg, &text),
        );
        cx.notify();
    }

    /// Unsend one of your messages: gone at once, back if Instagram refuses.
    fn unsend(&mut self, mid: u64, cx: &mut Context<Self>) {
        let Some(p) = self.pane.as_mut() else { return };
        p.menu = None;
        let Some(i) = p.messages.iter().position(|m| m.id == mid) else { return };
        let msg = p.messages.remove(i);
        p.rebuild_rows();
        p.list.remeasure();
        let (thread, tid) = (p.thread.clone(), p.thread.id);
        let (this, back) = (cx.entity().downgrade(), msg.clone());
        crate::data::act(
            cx,
            "unsend the message",
            move |cx| {
                let _ = this.update(cx, |v, cx| {
                    if let Some(p) = v.pane.as_mut().filter(|p| p.thread.id == tid) {
                        p.messages.insert(i.min(p.messages.len()), back);
                        p.rebuild_rows();
                        p.list.remeasure();
                    }
                    cx.notify();
                });
            },
            move |d| d.unsend(&thread, &msg),
        );
        cx.notify();
    }

    fn forward_to(&mut self, to: Thread, cx: &mut Context<Self>) {
        let (Some(msg), Some(from)) = (self.forwarding.take(), self.pane.as_ref().map(|p| p.thread.clone())) else { return };
        let data = cx.global::<Data>().0.clone();
        let name = thread_name(cx, &to);
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { data.forward(&from, &msg, &to) }).await;
            this.update(cx, |_, cx| match result {
                Ok(()) => crate::shell::toast(cx, format!("Forwarded to {name}"), "", 0),
                Err(e) => crate::shell::toast(cx, "Couldn't forward", e, 3),
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Pin / unpin a chat (pinned ones sit on top).
    fn toggle_pin(&mut self, tid: u64, cx: &mut Context<Self>) {
        let Some(list) = self.threads.as_mut() else { return };
        let Some(t) = list.iter_mut().find(|t| t.id == tid) else { return };
        t.pinned = !t.pinned;
        let (thread, on) = (t.clone(), t.pinned);
        pin_sort(list);
        self.inbox.remeasure();
        let this = cx.entity().downgrade();
        crate::data::act(
            cx,
            if on { "pin the chat" } else { "unpin the chat" },
            move |cx| {
                let _ = this.update(cx, |v, cx| {
                    if let Some(list) = v.threads.as_mut() {
                        if let Some(t) = list.iter_mut().find(|t| t.id == tid) {
                            t.pinned = !on;
                        }
                        pin_sort(list);
                    }
                    cx.notify();
                });
            },
            move |d| d.pin_thread(&thread, on),
        );
        cx.notify();
    }

    /// Mute / unmute a chat's notifications (Instagram too).
    fn toggle_mute(&mut self, tid: u64, cx: &mut Context<Self>) {
        let Some(thread) = self.threads.iter().flatten().find(|t| t.id == tid).cloned() else { return };
        let on = !self.mute.get(&tid).copied().unwrap_or(thread.muted);
        self.mute.insert(tid, on);
        if let Some(t) = self.threads.as_mut().and_then(|l| l.iter_mut().find(|t| t.id == tid)) {
            t.muted = on;
        }
        crate::shell::toast(cx, if on { "Chat muted" } else { "Chat unmuted" }, "", 0);
        let this = cx.entity().downgrade();
        crate::data::act(
            cx,
            if on { "mute the chat" } else { "unmute the chat" },
            move |cx| {
                let _ = this.update(cx, |v, cx| {
                    v.mute.insert(tid, !on);
                    cx.notify();
                });
            },
            move |d| d.mute_thread(&thread, on),
        );
        cx.notify();
    }

    /// Delete a chat (for you): it leaves the list at once.
    fn delete_chat(&mut self, tid: u64, cx: &mut Context<Self>) {
        let Some(list) = self.threads.as_mut() else { return };
        let Some(i) = list.iter().position(|t| t.id == tid) else { return };
        let thread = list.remove(i);
        self.inbox.splice(i..i + 1, 0);
        if self.pane.as_ref().is_some_and(|p| p.thread.id == tid) {
            self.pane = None;
        }
        let (this, back) = (cx.entity().downgrade(), thread.clone());
        crate::data::act(
            cx,
            "delete the chat",
            move |cx| {
                let _ = this.update(cx, |v, cx| {
                    if let Some(list) = v.threads.as_mut() {
                        let at = i.min(list.len());
                        list.insert(at, back);
                        v.inbox.splice(at..at, 1);
                    }
                    cx.notify();
                });
            },
            move |d| d.delete_thread(&thread),
        );
        cx.notify();
    }

    /// Alt+Up / Alt+Down: the chat above / below in the list.
    fn step_chat(&mut self, dir: i32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(list) = self.threads.as_ref().filter(|l| !l.is_empty()) else { return };
        let at = self.pane.as_ref().and_then(|p| list.iter().position(|t| t.id == p.thread.id));
        let next = match at {
            Some(i) => (i as i32 + dir).clamp(0, list.len() as i32 - 1) as usize,
            None => 0,
        };
        let id = list[next].id;
        self.open_thread(id, window, cx);
    }

    /// Ctrl+F: search the open chat's loaded messages.
    fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pane.is_none() {
            return;
        }
        if let Some(sr) = &self.search {
            sr.input.update(cx, |i, cx| i.focus(window, cx));
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search this chat"));
        let sub = cx.subscribe_in(&input, window, |this, input, ev: &InputEvent, _, cx| match ev {
            InputEvent::Change => {
                let q = input.read(cx).value().trim().to_lowercase();
                let hits: Vec<u64> = match (this.pane.as_ref(), q.is_empty()) {
                    (Some(p), false) => p.messages.iter().filter(|m| matches!(&m.body, MessageBody::Text(t) if t.to_lowercase().contains(&q))).map(|m| m.id).collect(),
                    _ => Vec::new(),
                };
                if let Some(sr) = this.search.as_mut() {
                    sr.at = hits.len().saturating_sub(1);
                    sr.hits = hits;
                }
                this.reveal_hit(cx);
            }
            InputEvent::PressEnter { .. } => this.next_hit(-1, cx),
            _ => {}
        });
        input.update(cx, |i, cx| i.focus(window, cx));
        self.search = Some(ThreadSearch { input, hits: Vec::new(), at: 0, _sub: sub });
        cx.notify();
    }

    /// Move to the previous (`-1`, older) or next match and scroll to it.
    fn next_hit(&mut self, dir: i32, cx: &mut Context<Self>) {
        if let Some(sr) = self.search.as_mut().filter(|s| !s.hits.is_empty()) {
            sr.at = (sr.at as i32 + dir).rem_euclid(sr.hits.len() as i32) as usize;
        }
        self.reveal_hit(cx);
    }

    /// Click on a reply's quote: scroll to the message it answers and outline it for a moment.
    /// By the quoted message's id when Instagram gives it (photos, reels…), else the nearest
    /// earlier message with the quoted text.
    fn jump_to_quoted(&mut self, from: usize, mine_quoted: bool, quoted: String, cx: &mut Context<Self>) {
        let Some(p) = self.pane.as_mut() else { return };
        let by_id = p.messages.get(from).and_then(|m| m.reply_id).filter(|id| p.messages.iter().any(|m| m.id == *id));
        let target = by_id.or_else(|| p.messages[..from.min(p.messages.len())]
            .iter()
            .rev()
            .find(|m| matches!(&m.body, MessageBody::Text(t) if *t == quoted) && m.from_me == mine_quoted)
            .or_else(|| p.messages[..from.min(p.messages.len())].iter().rev().find(|m| matches!(&m.body, MessageBody::Text(t) if *t == quoted)))
            .map(|m| m.id));
        let Some(id) = target else {
            return crate::shell::toast(cx, "That message is further back", "Scroll up to load older messages.", 2);
        };
        if let Some(row) = p.rows.iter().position(|r| matches!(r, Row::Msg { ix, .. } if p.messages[*ix].id == id)) {
            p.list.set_follow_mode(gpui_kit::FollowMode::Normal);
            p.list.scroll_to_reveal_item(row);
        }
        p.flash = Some(id);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(1500)).await;
            this.update(cx, |v, cx| {
                if let Some(p) = v.pane.as_mut().filter(|p| p.flash == Some(id)) {
                    p.flash = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn reveal_hit(&mut self, cx: &mut Context<Self>) {
        let Some(mid) = self.search.as_ref().and_then(|s| s.hits.get(s.at)).copied() else { return cx.notify() };
        if let Some(p) = self.pane.as_mut()
            && let Some(row) = p.rows.iter().position(|r| matches!(r, Row::Msg { ix, .. } if p.messages[*ix].id == mid))
        {
            p.list.set_follow_mode(gpui_kit::FollowMode::Normal);
            p.list.scroll_to_reveal_item(row);
        }
        cx.notify();
    }

    /// Esc with a pasted / picked image waiting to send takes the newest one off. `false`: none.
    pub fn drop_attachment(&mut self, cx: &mut Context<Self>) -> bool {
        if self.attachments.pop().is_none() {
            return false;
        }
        let has = !self.composer.read(cx).value().trim().is_empty() || !self.attachments.is_empty();
        self.set_has_text(has, cx);
        cx.notify();
        true
    }

    /// Messages-wide keys: Ctrl+F, Alt+Up/Down, Ctrl+Shift+M, Esc closes search / menus.
    fn on_key(&mut self, e: &gpui_kit::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &e.keystroke;
        let ctrl = k.modifiers.control || k.modifiers.platform;
        match k.key.as_str() {
            "f" if ctrl && !k.modifiers.shift => self.open_search(window, cx),
            "m" if ctrl && k.modifiers.shift => {
                if let Some(tid) = self.pane.as_ref().map(|p| p.thread.id) {
                    self.toggle_mute(tid, cx);
                }
            }
            "up" if k.modifiers.alt => self.step_chat(-1, window, cx),
            "down" if k.modifiers.alt => self.step_chat(1, window, cx),
            "n" if ctrl && !k.modifiers.shift => self.open_new_message(window, cx),
            "p" if ctrl && k.modifiers.shift => {
                if let Some(tid) = self.pane.as_ref().map(|p| p.thread.id) {
                    self.toggle_pin(tid, cx);
                }
            }
            // The newest message (theirs first): Alt+R reply, Alt+L heart, Alt+F forward; Alt+E edits your last one.
            "r" | "l" | "f" if k.modifiers.alt && !ctrl => {
                let Some(p) = self.pane.as_ref() else { return };
                let Some(ix) = p.messages.iter().rposition(|m| !m.from_me).or(p.messages.len().checked_sub(1)) else { return };
                let m = p.messages[ix].clone();
                match k.key.as_str() {
                    "r" => {
                        let name = nickname_of(&p.thread, m.sender).map(str::to_owned).unwrap_or_else(|| crate::data::user(cx, m.sender).name.to_string());
                        self.reply_to = Some(if m.from_me { "yourself".into() } else { name.into() });
                        self.reply_msg = Some(m);
                        self.composer.update(cx, |c, cx| c.focus(window, cx));
                        cx.notify();
                    }
                    "l" => self.react(ix, '\u{2764}', cx),
                    _ => {
                        self.forwarding = Some(m);
                        cx.notify();
                    }
                }
            }
            "e" if k.modifiers.alt && !ctrl => {
                let Some(mid) = self.pane.as_ref().and_then(|p| p.messages.iter().rev().find(|m| m.from_me && matches!(m.body, MessageBody::Text(_)))).map(|m| m.id) else { return };
                self.start_edit(mid, window, cx);
            }
            "escape" if self.emoji_open || self.pane.as_ref().is_some_and(|p| p.full_picker.is_some()) => {
                if self.emoji_open {
                    self.toggle_emoji(false, cx);
                    self.composer.update(cx, |c, cx| c.focus(window, cx));
                } else if let Some(p) = self.pane.as_mut() {
                    p.full_picker = None;
                    cx.notify();
                }
            }
            "escape" if self.search.is_some() || self.forwarding.is_some() || self.editing.is_some() => {
                self.search = None;
                self.forwarding = None;
                if self.editing.take().is_some() {
                    self.composer.update(cx, |c, cx| c.set_value("", window, cx));
                    self.set_has_text(false, cx);
                }
                cx.notify();
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    /// Search bar over the open chat.
    fn search_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sr = self.search.as_ref()?;
        let a = crate::widgets::enter("search-in", Spring::SNAPPY, window, cx);
        let t = theme(cx).clone();
        let label = if sr.hits.is_empty() { "No results".to_string() } else { format!("{} of {}", sr.hits.len() - sr.at, sr.hits.len()) };
        Some(
            div()
                .flex_shrink_0()
                .opacity(a)
                .px_4()
                .py_2()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .border_b_1()
                .border_color(t.border_subtle)
                .child(ui::icon("search", 16., t.text_secondary))
                .child(div().flex_1().type_style(Type::Body).child(Input::new(&sr.input)))
                .child(div().type_style(Type::Caption).text_color(t.text_secondary).child(label))
                .child(IconButton::new("search-up", "chevron-left").side(16.).tooltip("Previous").on_click(cx.listener(|this, _, _, cx| this.next_hit(-1, cx))))
                .child(IconButton::new("search-down", "chevron-right").side(16.).tooltip("Next").on_click(cx.listener(|this, _, _, cx| this.next_hit(1, cx))))
                .child(IconButton::new("search-close", "x").side(16.).tooltip("Close search").on_click(cx.listener(|this, _, _, cx| {
                    this.search = None;
                    cx.notify();
                })))
                .into_any_element(),
        )
    }

    /// "Forward to…": your chats; click one.
    fn forward_view(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let fid = self.forwarding.as_ref()?.id;
        let a = crate::widgets::enter(ElementId::NamedInteger("fwd-in".into(), fid), Spring::SMOOTH, window, cx);
        let t = theme(cx).clone();
        let rows: Vec<AnyElement> = self
            .threads
            .iter()
            .flatten()
            .take(40)
            .map(|th| {
                let u = user(cx, th.user).clone();
                let (name, to) = (thread_name(cx, th), th.clone());
                div()
                    .id(ElementId::NamedInteger("fwd-to".into(), th.id))
                    .px_4()
                    .py_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme_hover()))
                    .on_click(cx.listener(move |this, _, _, cx| this.forward_to(to.clone(), cx)))
                    .child(user_avatar(&u, 40., window, cx))
                    .child(div().flex_1().min_w_0().type_style(Type::Body).text_color(t.text).truncate().child(name))
                    .into_any_element()
            })
            .collect();
        Some(
            div()
                .id("forward")
                .absolute()
                .inset_0()
                .occlude()
                .bg(gpui_kit::hsla(0., 0., 0., 0.6 * a))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.forwarding = None;
                    cx.notify();
                }))
                .child(
                    div()
                        .id("forward-card")
                        .relative()
                        .top(px((1. - a) * 16.))
                        .opacity(a)
                        .w(px(380.))
                        .max_h(px(520.))
                        .rounded(radius::XL)
                        .bg(t.surface2)
                        .shadow(t.e3())
                        .flex()
                        .flex_col()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(div().h(px(48.)).flex().items_center().justify_center().border_b_1().border_color(t.border).type_style(Type::BodyStrong).text_color(t.text).child("Forward to"))
                        .child(div().id("forward-list").flex_1().overflow_y_scroll().py_1().children(rows)),
                )
                .into_any_element(),
        )
    }

    /// After a photo / GIF / voice note went out: refresh the thread, or say why it didn't.
    fn sent(&mut self, what: &str, result: Result<(), String>, cx: &mut Context<Self>) {
        match result {
            Ok(()) => {
                if let Some(l) = &self.live {
                    l.watch.poke();
                }
            }
            Err(e) => {
                eprintln!("[action] send {what}: {e}");
                crate::shell::toast(cx, format!("Couldn't send {what}"), e, 3);
            }
        }
        cx.notify();
    }

    /// Photo button: pick photos / videos; they wait in the composer until you send.
    fn pick_photo(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(gpui_kit::PathPromptOptions { files: true, directories: false, multiple: true, prompt: None });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            this.update(cx, |v, cx| v.attach_paths(paths, cx)).ok();
        })
        .detach();
    }

    fn attach_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
            match std::fs::read(&path) {
                Ok(bytes) => self.attach(name, bytes, cx),
                Err(e) => crate::shell::toast(cx, "Couldn't read that file", e.to_string(), 3),
            }
        }
    }

    /// Add a file to the composer (photo button, paste, drag and drop).
    fn attach(&mut self, name: String, bytes: Vec<u8>, cx: &mut Context<Self>) {
        let Some(mime) = media_mime(&name, &bytes) else {
            return crate::shell::toast(cx, "That file type can't be sent", "Attach a photo or a video.", 3);
        };
        if bytes.len() > 25 * 1024 * 1024 {
            return crate::shell::toast(cx, "That file is too large", "Instagram takes files up to 25 MB.", 3);
        }
        if self.attachments.len() >= 10 {
            return crate::shell::toast(cx, "Up to 10 files at a time", "", 2);
        }
        let id = self.attachments.iter().map(|a| a.id).max().unwrap_or(0) + 1;
        let bytes = Arc::new(bytes);
        self.attachments.push(Attachment { id, name, mime, bytes: bytes.clone(), preview: None });
        if mime.starts_with("image/") {
            cx.spawn(async move |this, cx| {
                let preview = cx
                    .background_spawn(async move {
                        let img = image::load_from_memory(&bytes).ok()?;
                        Some(ui::assets::rgba_to_render_image(img.thumbnail(240, 240).into_rgba8()))
                    })
                    .await;
                this.update(cx, |v, cx| {
                    if let Some(a) = v.attachments.iter_mut().find(|a| a.id == id) {
                        a.preview = preview;
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        self.set_has_text(true, cx);
        cx.notify();
    }

    /// Ctrl+V with an image (or copied files) on the clipboard attaches it instead of pasting text.
    fn paste_media(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(item) = cx.read_from_clipboard() else { return false };
        let mut took = false;
        for entry in item.entries() {
            match entry {
                gpui_kit::ClipboardEntry::Image(img) => {
                    let ext = match img.format {
                        gpui_kit::ImageFormat::Png => Some("png"),
                        gpui_kit::ImageFormat::Jpeg => Some("jpg"),
                        gpui_kit::ImageFormat::Webp => Some("webp"),
                        gpui_kit::ImageFormat::Gif => Some("gif"),
                        _ => None,
                    };
                    match ext {
                        Some(ext) => self.attach(format!("image.{ext}"), img.bytes.clone(), cx),
                        // Screenshots and most apps put a bitmap on the Windows clipboard,
                        // which Instagram won't take: turn it into a PNG first.
                        None => {
                            let bytes = img.bytes.clone();
                            cx.spawn(async move |this, cx| {
                                let png = cx.background_spawn(async move { to_png(&bytes) }).await;
                                this.update(cx, |v, cx| match png {
                                    Some(png) => v.attach("image.png".into(), png, cx),
                                    None => crate::shell::toast(cx, "That image can't be pasted", "Try saving it and attaching the file.", 3),
                                })
                                .ok();
                            })
                            .detach();
                        }
                    }
                    took = true;
                }
                gpui_kit::ClipboardEntry::ExternalPaths(paths) => {
                    self.attach_paths(paths.paths().to_vec(), cx);
                    took = true;
                }
                _ => {}
            }
        }
        took
    }

    /// Send what's attached, one after another (Instagram sends each as its own message).
    fn send_attachments(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.pane.as_ref().map(|p| p.thread.clone()) else { return };
        let files = std::mem::take(&mut self.attachments);
        if files.is_empty() {
            return;
        }
        let data = cx.global::<Data>().0.clone();
        let n = files.len();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let mut failed = 0;
                    for f in &files {
                        if let Err(e) = data.send_photo(&thread, &f.bytes, &f.name, f.mime) {
                            eprintln!("[action] send {}: {e}", f.name);
                            failed += 1;
                        }
                    }
                    if failed == 0 { Ok(()) } else { Err(format!("{failed} of {n} didn't send.")) }
                })
                .await;
            this.update(cx, |v, cx| v.sent(if n == 1 { "the file" } else { "the files" }, result, cx)).ok();
        })
        .detach();
        cx.notify();
    }

    /// Discord-style tiles above the composer: preview, name, remove.
    fn attachment_tray(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.attachments.is_empty() {
            return None;
        }
        let t = theme(cx).clone();
        Some(
            div()
                .id("attachments")
                .mb_2()
                .p_2()
                .rounded(radius::XL)
                .bg(t.surface2)
                .flex()
                .flex_row()
                .gap_2()
                .overflow_x_scroll()
                .children(self.attachments.iter().map(|a| {
                    let id = a.id;
                    // Each tile drops in as it's added (morph).
                    let e = crate::widgets::enter(ElementId::NamedInteger("attachment-in".into(), id), Spring::MORPH, window, cx);
                    div()
                        .id(ElementId::NamedInteger("attachment".into(), id))
                        .relative()
                        .top(px((1. - e) * 10.))
                        .opacity(e)
                        .w(px(136.))
                        .flex_shrink_0()
                        .p_2()
                        .rounded(radius::LG)
                        .bg(t.surface3)
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .w_full()
                                .h(px(104.))
                                .rounded(radius::MD)
                                .overflow_hidden()
                                .bg(t.surface1)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(match &a.preview {
                                    Some(im) => gpui_kit::img(gpui_kit::ImageSource::Render(im.clone())).size_full().object_fit(gpui_kit::ObjectFit::Cover).into_any_element(),
                                    None => ui::icon(if a.mime.starts_with("video") { "video" } else { "image" }, 28., t.text_secondary).into_any_element(),
                                }),
                        )
                        .child(div().type_style(Type::Caption).text_color(t.text).truncate().child(a.name.clone()))
                        .child(
                            div()
                                .id(ElementId::NamedInteger("attachment-remove".into(), id))
                                .absolute()
                                .top(px(-6.))
                                .right(px(-6.))
                                .size(px(26.))
                                .rounded(radius::MD)
                                .bg(t.surface1)
                                .border_1()
                                .border_color(t.border_subtle)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.attachments.retain(|a| a.id != id);
                                    let has = !this.composer.read(cx).value().trim().is_empty() || !this.attachments.is_empty();
                                    this.set_has_text(has, cx);
                                    cx.notify();
                                }))
                                .child(ui::icon("x", 14., t.heart)),
                        )
                }))
                .into_any_element(),
        )
    }

    /// Sticker button: GIFs / stickers panel.
    fn toggle_gifs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.gifs.take().is_some() {
            return cx.notify();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search GIPHY"));
        let sub = cx.subscribe(&input, |this, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                let q = input.read(cx).value().to_string();
                this.search_gifs(q, cx);
            }
        });
        input.update(cx, |i, cx| i.focus(window, cx));
        self.gifs = Some(GifPanel { stickers: false, input, results: None, error: None, thumbs: HashMap::new(), _search: None, _sub: sub });
        self.search_gifs(String::new(), cx);
    }

    /// Debounced search; thumbnails (first frames) load in the background as results arrive.
    fn search_gifs(&mut self, query: String, cx: &mut Context<Self>) {
        let Some(g) = self.gifs.as_mut() else { return };
        let stickers = g.stickers;
        g.results = None;
        g.error = None;
        let q = if query.trim().is_empty() { if stickers { "love".to_owned() } else { "hello".to_owned() } } else { query.trim().to_owned() };
        let data = cx.global::<Data>().0.clone();
        g._search = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
            let (results, err) = cx.background_spawn(async move { net::health::track(|| data.gifs(&q, stickers)) }).await;
            // Stickers draw from their WebP directly; GIFs need a first frame from the MP4.
            let urls: Vec<(String, String)> = results.iter().take(30).filter(|g| g.still.is_none() && !g.url.is_empty()).map(|g| (g.id.clone(), g.url.clone())).collect();
            let ok = this
                .update(cx, |v, cx| {
                    if let Some(g) = v.gifs.as_mut() {
                        g.error = err.filter(|_| results.is_empty());
                        g.results = Some(results);
                    }
                    cx.notify();
                })
                .is_ok();
            if !ok {
                return;
            }
            for (id, url) in urls {
                let frame = cx.background_spawn(async move { net::capture::thumbnail(&url, 160) }).await;
                let Ok(f) = frame else { continue };
                let Some(img) = ui::assets::bgra_to_render_image(f.width, f.height, f.bgra) else { continue };
                let still_open = this
                    .update(cx, |v, cx| {
                        let Some(g) = v.gifs.as_mut() else { return false };
                        g.thumbs.insert(id, img);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !still_open {
                    return;
                }
            }
        }));
        cx.notify();
    }

    fn send_gif(&mut self, gif: crate::data::GifItem, cx: &mut Context<Self>) {
        let Some(thread) = self.pane.as_ref().map(|p| p.thread.clone()) else { return };
        let sticker = self.gifs.as_ref().is_some_and(|g| g.stickers);
        self.gifs = None;
        let data = cx.global::<Data>().0.clone();
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { data.send_gif(&thread, &gif, sticker) }).await;
            this.update(cx, |v, cx| v.sent(if sticker { "sticker" } else { "GIF" }, result, cx)).ok();
        })
        .detach();
        cx.notify();
    }

    fn gif_panel(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let a = crate::widgets::enter("gif-in", Spring::SNAPPY, window, cx);
        let g = self.gifs.as_ref()?;
        let t = theme(cx).clone();
        let skel = g.results.is_none().then(|| {
            crate::widgets::slow_skeleton("gif-skel", window, cx, |cx| {
                div().h(px(260.)).flex().flex_row().flex_wrap().gap_1().children((0..9).map(|_| ui::skeleton(cx).size(px(104.)).rounded(radius::MD))).into_any_element()
            })
        });
        let tab = |id: &'static str, label: &'static str, on: bool, stickers: bool| {
            div()
                .id(id)
                .px_3()
                .py_1()
                .rounded(radius::FULL)
                .when(on, |d| d.bg(t.surface2))
                .cursor_pointer()
                .type_style(Type::CalloutStrong)
                .text_color(if on { t.text } else { t.text_secondary })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let q = this.gifs.as_ref().map(|g| g.input.read(cx).value().to_string()).unwrap_or_default();
                    if let Some(g) = this.gifs.as_mut() {
                        g.stickers = stickers;
                        g.thumbs.clear();
                    }
                    this.search_gifs(q, cx);
                }))
                .child(label)
        };
        let grid: AnyElement = match &g.results {
            None => skel.unwrap_or_else(|| div().into_any_element()),
            Some(r) if r.is_empty() => match g.error.clone() {
                Some(why) => ui::error_state(
                    why,
                    crate::widgets::retry(cx, |this, cx| {
                        let q = this.gifs.as_ref().map(|g| g.input.read(cx).value().to_string()).unwrap_or_default();
                        this.search_gifs(q, cx);
                    }),
                    cx,
                ),
                None => ui::empty_state("search", "No results", "", None, cx),
            },
            Some(r) => div()
                .id("gif-grid")
                .h(px(260.))
                .overflow_y_scroll()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_1()
                .children(r.iter().take(30).enumerate().map(|(i, item)| {
                    let thumb = g.thumbs.get(&item.id).cloned();
                    let still = item.still.as_deref().map(crate::images::url_seed);
                    let it = item.clone();
                    div()
                        .id(ElementId::NamedInteger("gif".into(), i as u64))
                        .size(px(104.))
                        .rounded(radius::MD)
                        .overflow_hidden()
                        .bg(t.surface2)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| this.send_gif(it.clone(), cx)))
                        .when_some(thumb, |d, im| d.child(gpui_kit::img(gpui_kit::ImageSource::Render(im)).size_full().object_fit(gpui_kit::ObjectFit::Contain)))
                        .when_some(still, |d, seed| d.child(photo(ElementId::NamedInteger("gif-still".into(), i as u64), seed, 104., 104.)))
                }))
                .into_any_element(),
        };
        Some(
            div()
                .id("gif-panel")
                .absolute()
                .right(px(16.))
                .bottom(px(64. - (1. - a) * 8.))
                .opacity(a)
                .w(px(340.))
                .p_3()
                .rounded(radius::XL)
                .bg(t.surface3)
                .shadow(t.e2())
                .occlude()
                .flex()
                .flex_col()
                .gap_2()
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.gifs = None;
                    cx.notify();
                }))
                .child(div().flex().flex_row().gap_1().child(tab("gif-tab", "GIFs", !g.stickers, false)).child(tab("sticker-tab", "Stickers", g.stickers, true)))
                .child(div().h(px(36.)).px_3().rounded(radius::FULL).bg(t.surface2).flex().items_center().type_style(Type::Body).child(Input::new(&g.input)))
                .child(grid)
                .into_any_element(),
        )
    }

    /// Mic button: start recording (the recorder starts on a worker; Windows may ask for the mic).
    fn start_recording(&mut self, cx: &mut Context<Self>) {
        if self.recording.is_some() || self.pane.is_none() {
            return;
        }
        crate::media::stop(cx);
        let slot: Arc<Mutex<Option<net::capture::Recorder>>> = Arc::default();
        self.recording = Some(Recording { started: std::time::Instant::now(), recorder: slot.clone() });
        // Repaint the timer 4x a second until the recording ends.
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
            let going = this.update(cx, |v, cx| {
                cx.notify();
                v.recording.is_some()
            });
            if !matches!(going, Ok(true)) {
                break;
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let started = cx.background_spawn(async move { net::capture::Recorder::start().map(|r| *slot.lock().unwrap() = Some(r)) }).await;
            if let Err(e) = started {
                this.update(cx, |v, cx| {
                    v.recording = None;
                    crate::shell::toast(cx, "Couldn't record", e, 3);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
        cx.notify();
    }

    /// Stop recording; send it (`send`) or throw it away.
    fn stop_recording(&mut self, send: bool, cx: &mut Context<Self>) {
        let Some(rec) = self.recording.take() else { return };
        let Some(thread) = self.pane.as_ref().map(|p| p.thread.clone()) else { return };
        let data = cx.global::<Data>().0.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let recorder = rec.recorder.lock().unwrap().take().ok_or("recording hadn't started")?;
                    let clip = recorder.finish()?;
                    if !send {
                        return Ok(());
                    }
                    if clip.duration_ms < 700 {
                        return Err("Hold the recording a little longer.".to_owned());
                    }
                    data.send_voice(&thread, &clip.m4a, &clip.amplitudes)
                })
                .await;
            if send {
                this.update(cx, |v, cx| v.sent("voice message", result, cx)).ok();
            }
        })
        .detach();
        cx.notify();
    }

    /// Recording bar over the composer: red dot, timer, cancel, send.
    fn recording_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let rec = self.recording.as_ref()?;
        let t = theme(cx).clone();
        let ms = rec.started.elapsed().as_millis() as u64;
        let live = rec.recorder.lock().unwrap().is_some();
        let a = crate::widgets::enter("rec-in", Spring::SNAPPY, window, cx);
        Some(
            div()
                .opacity(a)
                .h(px(46.))
                .px_2()
                .rounded(px(23.))
                .bg(t.accent_fill)
                .occlude()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(IconButton::new("rec-cancel", "x").side(22.).tooltip("Cancel").color(t.on_accent_fill).on_click(cx.listener(|this, _, _, cx| this.stop_recording(false, cx))))
                .child(div().size(px(10.)).rounded(radius::FULL).bg(gpui_kit::hsla(0., 0.85, 0.55, if (ms / 500) % 2 == 0 { 1. } else { 0.4 })))
                .child(div().flex_1().type_style(Type::BodyStrong).text_color(t.on_accent_fill).child(if live { format!("{}:{:02}", ms / 60_000, ms / 1000 % 60) } else { "Starting microphone…".to_owned() }))
                .child(
                    Pressable::new("rec-send")
                        .tooltip("Send voice message")
                        .radius(radius::FULL)
                        .fill(t.on_accent_fill)
                        .size(px(34.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| this.stop_recording(true, cx)))
                        .child(ui::icon("send", 18., t.accent_fill)),
                )
                .into_any_element(),
        )
    }

    /// Open the "Requests" folder and load it.
    fn show_requests(&mut self, cx: &mut Context<Self>) {
        self.requests = true;
        self.request_threads = None;
        self.request_err = None;
        let data = cx.global::<Data>().0.clone();
        cx.spawn(async move |this, cx| {
            let (list, err) = cx.background_spawn(async move { net::health::track(|| data.requests()) }).await;
            this.update(cx, |v, cx| {
                crate::data::refresh_users(cx);
                v.request_err = err.filter(|_| list.is_empty());
                v.request_threads = Some(list);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Accept a message request: it moves to your inbox and opens.
    fn accept_request(&mut self, thread: Thread, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(l) = self.request_threads.as_mut() {
            l.retain(|t| t.id != thread.id);
        }
        let list = self.threads.get_or_insert_with(Vec::new);
        if !list.iter().any(|t| t.id == thread.id) {
            list.insert(0, thread.clone());
            pin_sort(list);
            self.inbox.splice(0..0, 1);
        }
        self.requests = false;
        self.open_thread(thread.id, window, cx);
        let data = cx.global::<Data>().0.clone();
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { data.accept_request(&thread) }).await;
            if let Err(e) = result {
                eprintln!("[action] accept request: {e}");
                this.update(cx, |_, cx| crate::shell::toast(cx, "Couldn't accept request", "Try again in a moment.", 3)).ok();
            }
        })
        .detach();
    }

    fn react(&mut self, ix: usize, emoji: char, cx: &mut Context<Self>) {
        let Some(p) = self.pane.as_mut() else { return };
        let (thread, tid) = (p.thread.clone(), p.thread.id);
        p.full_picker = None;
        let m = &mut p.messages[ix];
        let (before, before_who) = (m.reactions.clone(), m.reactors.clone());
        let mine_at = m.reactors.iter().position(|u| *u == 0);
        let previous = mine_at.map(|i| m.reactions[i]);
        // Same emoji again takes it back (Instagram's toggle); another one replaces yours.
        let adding = previous != Some(emoji);
        if let Some(i) = mine_at {
            m.reactions.remove(i);
            m.reactors.remove(i);
        }
        if adding {
            m.reactions.insert(0, emoji);
            m.reactors.insert(0, 0);
            let mut pop = Animated::new(0.0, Spring::BOUNCY);
            pop.animate_to(1.0);
            p.pops.insert(m.id, pop);
        }
        let (msg, mid) = (m.clone(), m.id);
        p.pick.animate_to(0.0);
        cx.notify();
        // Unsent bubbles have nothing to react to yet.
        if mid > LOCAL_IDS {
            return;
        }
        let this = cx.entity().downgrade();
        let sent = if adding { emoji } else { previous.unwrap_or(emoji) };
        crate::data::act(
            cx,
            if adding { "react" } else { "unreact" },
            move |cx| {
                let _ = this.update(cx, |v, cx| {
                    if let Some(m) = v.pane.as_mut().filter(|p| p.thread.id == tid).and_then(|p| p.messages.iter_mut().find(|m| m.id == mid)) {
                        m.reactions = before;
                        m.reactors = before_who;
                    }
                    cx.notify();
                });
            },
            move |d| d.react_message(&thread, &msg, sent, adding),
        );
    }

    /// Double-click a bubble: ❤ (like Instagram; a second double-click keeps it).
    fn heart(&mut self, ix: usize, cx: &mut Context<Self>) {
        let has = self.pane.as_ref().and_then(|p| p.messages.get(ix)).is_some_and(|m| m.reactors.iter().zip(&m.reactions).any(|(u, e)| *u == 0 && *e == '❤'));
        if !has {
            self.react(ix, '❤', cx);
        }
    }

    /// React button: open the emoji picker on that row (it closes on the next click outside).
    fn open_picker(&mut self, row_ix: usize, cx: &mut Context<Self>) {
        let Some(p) = self.pane.as_mut() else { return };
        if p.picker != Some(row_ix) {
            p.picker = Some(row_ix);
            p.pick.snap(0.0);
        }
        p.pick.animate_to(1.0);
        cx.notify();
    }

    fn toggle_emoji(&mut self, open: bool, cx: &mut Context<Self>) {
        self.emoji_open = open;
        self.emoji_p.animate_to(if open { 1.0 } else { 0.0 });
        cx.notify();
    }

    pub fn open_new_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search..."));
        input.update(cx, |i, cx| i.focus(window, cx));
        let sub = cx.subscribe(&input, |this, input, ev: &InputEvent, cx| {
            if !matches!(ev, InputEvent::Change) {
                return;
            }
            let q = input.read(cx).value().trim().to_string();
            let data = cx.global::<Data>().0.clone();
            let Some(n) = this.new_msg.as_mut() else { return };
            if q.is_empty() {
                n.hits.clear();
                n._search = None;
                return cx.notify();
            }
            // Replacing the task cancels the previous keystroke's search (debounce).
            n._search = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                let hits = cx.background_spawn(async move { data.search_users(&q) }).await;
                this.update(cx, |v, cx| {
                    crate::data::refresh_users(cx);
                    if let Some(n) = v.new_msg.as_mut() {
                        n.hits = hits.into_iter().take(30).collect();
                    }
                    cx.notify();
                })
                .ok();
            }));
        });
        self.new_msg = Some(NewMessage { input, hits: Vec::new(), _search: None, _sub: sub });
        cx.notify();
    }

    fn close_new_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        self.new_msg = None;
        cx.notify();
    }

    /// Picked someone in "New message": open your conversation with them, or a new empty one.
    fn start_chat(&mut self, user: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.close_new_message(window, cx);
        let data = cx.global::<Data>().0.clone();
        cx.spawn_in(window, async move |this, cx| {
            let thread = cx.background_spawn(async move { data.thread_for_user(user) }).await;
            this.update_in(cx, |v, window, cx| {
                match thread.filter(|id| v.threads.iter().flatten().any(|t| t.id == *id)) {
                    Some(id) => {
                        v.requests = false;
                        v.open_thread(id, window, cx);
                    }
                    // No conversation yet: an empty draft; your first message creates it on Instagram.
                    None => {
                        let id = draft_id(user);
                        if !v.threads.iter().flatten().any(|t| t.id == id) {
                            let draft = Thread { id, user, members: vec![user], title: None, last_from_me: false, seen_at: None, preview: String::new(), last_at: mock::now(), unread: false, message_count: 0, muted: false, active_ago: None, unread_count: 0, note: None, note_audio: None, pinned: false, icon: None, read_at: None, nicknames: Vec::new() };
                            let list = v.threads.get_or_insert_with(Vec::new);
                            list.insert(0, draft);
                            pin_sort(list);
                            v.inbox.splice(0..0, 1);
                        }
                        v.requests = false;
                        v.open_thread(id, window, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    // ------------------------------------------------------------------ inbox

    fn render_inbox_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // Drawing one of the last few chats: fetch the next page.
        if self.threads.as_ref().is_some_and(|v| ix + 4 >= v.len()) {
            self.load_older(cx);
        }
        let t = theme(cx).clone();
        let Some(thread) = self.threads.as_ref().and_then(|v| v.get(ix)).cloned() else {
            return div().into_any_element();
        };
        let open = self.pane.as_ref().filter(|p| p.thread.id == thread.id);
        let (selected, typing) = (open.is_some(), crate::presence::typing_in(cx, thread.id).is_some());
        let u = user(cx, thread.user).clone();
        let face = if thread.members.len() <= 1 { story_face(("inbox-story", thread.id), thread.user, 56., t.surface1, |s, cx| user_avatar(&u, s, window, cx).into_any_element(), cx) } else { group_face(&thread, 56., t.surface1, window, cx) };
        let active = active_of(cx, &thread);
        let avatar = presence(face, 56., active == Some(0), t.surface1, &t);
        let id = thread.id;
        // Instagram's snippet priority; the "· 19m" stamp only follows real message snippets.
        let (snippet, stamp) = match active {
            _ if typing => ("Typing...".to_string(), false),
            Some(a) if !thread.unread => (active_label(a), false),
            _ if thread.unread_count > 1 => (format!("{} new messages", thread.unread_count), true),
            _ => (thread.preview.clone(), true),
        };
        let pinned = thread.pinned;
        let pin_mark = pinned.then(|| crate::emoji_picker::emoji_image('\u{1F4CC}', 14., cx));
        div()
            .id(ElementId::NamedInteger("inbox-row".into(), id))
            .on_hover(cx.listener(move |this, h: &bool, _, cx| {
                this.hovered = h.then_some(id);
                if *h {
                    this.prefetch(id, cx);
                }
            }))
            .h(px(ROW_H))
            .px_2()
            // Right-click: Pin · Mute · Delete.
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, e: &gpui_kit::MouseDownEvent, _, cx| {
                let (pinned, muted) = (thread.pinned, this.mute.get(&id).copied().unwrap_or(thread.muted));
                let me = cx.weak_entity();
                let act = |f: fn(&mut Self, u64, &mut Context<Self>)| {
                    let me = me.clone();
                    move |cx: &mut gpui_kit::App| drop(me.update(cx, |this, cx| f(this, id, cx)))
                };
                let items = vec![
                    crate::ctxmenu::item(if pinned { "Unpin" } else { "Pin" }, act(Self::toggle_pin)),
                    crate::ctxmenu::item(if muted { "Unmute" } else { "Mute" }, act(Self::toggle_mute)),
                    crate::ctxmenu::item("Delete chat", act(Self::delete_chat)).danger(),
                ];
                crate::shell::context_menu(cx, e.position, items);
            }))
            .child(
                Pressable::new(ElementId::Integer(id))
                    .radius(radius::LG)
                    .selected(selected)
                    .size_full()
                    .px_4()
                    .py_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .on_click(cx.listener(move |this, _, window, cx| this.open_thread(id, window, cx)))
                    .child(avatar)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .type_style(Type::Body)
                                    .when(thread.unread, |d| d.font_weight(FontWeight::SEMIBOLD))
                                    .text_color(t.text)
                                    .truncate()
                                    .child(thread_name(cx, &thread)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .type_style(Type::Callout)
                                    .text_color(if thread.unread { t.text } else { t.text_secondary })
                                    .when(thread.unread, |d| d.font_weight(FontWeight::SEMIBOLD))
                                    .child(crate::widgets::emoji_line(&snippet, 15., cx))
                                    .when(stamp, |d| d.child(div().flex_shrink_0().child(format!(" · {}", mock::relative_time(thread.last_at))))),
                            ),
                    )
                    .children(pin_mark.map(|m| div().flex_shrink_0().child(m)))
                    .when(self.mute.get(&id).copied().unwrap_or(thread.muted), |d| d.child(ui::icon("bell-off", 16., t.text_secondary).flex_shrink_0()))
                    .when(thread.unread, |d| d.child(div().size(px(8.)).rounded(radius::FULL).bg(t.accent).flex_shrink_0())),
            )
            .into_any_element()
    }

    // ------------------------------------------------------------------ thread rows

    fn render_row(&mut self, row_ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // Near the top: fetch the page above before you reach it.
        if row_ix < 6 {
            self.load_older_messages(cx);
        }
        let Some(p) = self.pane.as_ref() else { return div().into_any_element() };
        match p.rows.get(row_ix) {
            Some(Row::Divider) => {
                let t = theme(cx);
                let line = || div().flex_1().h(px(1.)).bg(t.border_subtle);
                div()
                    .w_full()
                    .px_4()
                    .py(px(12.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.))
                    .child(line())
                    .child(div().type_style(Type::Caption).font_weight(gpui_kit::FontWeight::SEMIBOLD).text_color(t.text_secondary).child("New messages"))
                    .child(line())
                    .into_any_element()
            }
            Some(Row::Older) => {
                let t = theme(cx);
                div().w_full().h(px(52.)).flex().items_center().justify_center().type_style(Type::Caption).text_color(t.text_secondary).child("Loading older messages…").into_any_element()
            }
            Some(Row::Time(label)) => {
                let t = theme(cx);
                div()
                    .w_full()
                    .pt(px(20.))
                    .pb_2()
                    .flex()
                    .justify_center()
                    .type_style(Type::Caption)
                    .text_color(t.text_secondary)
                    .child(label.clone())
                    .into_any_element()
            }
            Some(Row::Top) => {
                let t = theme(cx).clone();
                let u = user(cx, p.thread.user).clone();
                div()
                    .w_full()
                    .pt(px(32.))
                    .pb_4()
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(user_avatar(&u, 96., window, cx))
                    .child(div().mt_3().type_style(Type::Title2).text_color(t.text).child(thread_name(cx, &p.thread)))
                    .child(div().type_style(Type::Callout).text_color(t.text_secondary).child(if is_group(&p.thread) { format!("{} members", p.people().len() + 1) } else { format!("{} · taqueria", u.username) }))
                    .when_some(p.load_err.clone().filter(|_| p.messages.is_empty()), |d, why| {
                        d.child(div().mt_3().max_w(px(360.)).text_center().type_style(Type::Callout).text_color(t.warning).child(format!("Couldn't load the messages. {why}")))
                    })
                    .child(
                        // Placeholder: Lumen has no profile route for chat partners yet; press state only.
                        Pressable::new("view-profile")
                            .radius(radius::MD)
                            .fill(t.surface3)
                            .on_click({
                                let user = u.id;
                                move |_, _, cx| crate::shell::open_profile(cx, user)
                            })
                            .mt_4()
                            .h(px(32.))
                            .px_4()
                            .flex()
                            .items_center()
                            .child(div().type_style(Type::CalloutStrong).text_color(t.text).child("View profile")),
                    )
                    .into_any_element()
            }
            Some(Row::Typing) => self.render_typing(window, cx),
            Some(&Row::Msg { ix, first, last, seen }) => self.render_message(row_ix, ix, first, last, seen, window, cx),
            None => div().into_any_element(),
        }
    }

    fn render_typing(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx).clone();
        let p = self.pane.as_ref().expect("pane");
        let h = p.typing_h.value().max(0.0);
        let other = user(cx, crate::presence::typing_in(cx, p.thread.id).unwrap_or(p.thread.user)).clone();
        // Instagram's wave: each dot lifts in turn, 1.2 s a cycle, 0.15 s apart.
        let t0 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0., |d| d.as_secs_f32() % 1.2);
        let dots: Vec<f32> = (0..3).map(|i| {
            let ph = ((t0 - i as f32 * 0.15).rem_euclid(1.2)) / 0.6;
            if ph < 1. { -3. * (ph * std::f32::consts::PI).sin() } else { 0. }
        }).collect();
        div()
            .h(px(36. * h))
            .opacity(h.min(1.0))
            .overflow_hidden()
            .px_4()
            .pt_2()
            .flex()
            .flex_row()
            .items_end()
            .child(div().w(px(35.)).flex_shrink_0().child(user_avatar(&other, 28., window, cx)))
            .child(
                div()
                    .mb(px(5.5))
                    .h(px(17.))
                    .px(px(8.))
                    .rounded(radius::FULL)
                    .bg(t.surface2)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(3.))
                    .children(dots.into_iter().map(|y| div().size(px(4.)).rounded(radius::FULL).bg(t.text_secondary).relative().top(px(y)))),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_message(&mut self, row_ix: usize, ix: usize, first: bool, last: bool, seen: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx).clone();
        // Widest a text bubble's text may be: Instagram's cap, or 70% of the chat pane.
        let pane_w = ui::zoom::viewport(window).width - crate::shell::SIDEBAR_W - self.inbox_w - if self.details_shown(window) { 300. } else { 0. };
        let text_max = (BUBBLE_MAX.min((pane_w - 32.) * 0.7) - 2. * BUBBLE_PAD_X).max(80.);
        let p = self.pane.as_mut().expect("pane");
        let m = p.messages[ix].clone();
        let mine = m.from_me;
        let hit = self.search.as_ref().and_then(|s| s.hits.get(s.at)) == Some(&m.id) || self.pane.as_ref().is_some_and(|p| p.flash == Some(m.id));
        let p = self.pane.as_mut().expect("pane");
        let menu_open = p.menu == Some(row_ix);
        let actions = if menu_open { 1.0 } else if p.hovered == Some(row_ix) { p.bar.value() } else { 0.0 };
        let failed = p.failed.contains(&m.id);
        let bar = if p.picker == Some(row_ix) { p.pick.value() } else { 0.0 };
        let pop = p.pops.get(&m.id).map_or(1.0, |a| a.value());
        let flight = p.flight.as_ref().filter(|(id, _)| *id == m.id).map_or(0.0, |(_, a)| a.value());
        let group = is_group(&p.thread);
        let seen_at = p.thread.seen_at;
        // In groups each incoming message shows who sent it.
        let other = user(cx, if group && !mine { m.sender } else { p.thread.user }).clone();
        // The chat's nickname for them beats Instagram's sender name and their username.
        let sender_name = nickname_of(&p.thread, other.id).map(str::to_owned).or_else(|| m.nickname.clone()).unwrap_or_else(|| other.username.to_string());

        let (big, inner, outer) = (radius::BUBBLE, JOINED, radius::BUBBLE);
        // Corners facing the sender's side tighten inside a group.
        let (tl, tr, bl, br) = if mine {
            (outer, if first { big } else { inner }, outer, if last { big } else { inner })
        } else {
            (if first { big } else { inner }, outer, if last { big } else { inner }, outer)
        };

        let bubble: AnyElement = match &m.body {
            MessageBody::Text(text) => match emoji_only(text) {
                Some(chars) => big_emoji(&chars, cx),
                None => div()
                    // Capped at the column so long text wraps instead of running off the pane.
                    .max_w_full()
                    // Plain text gets a measured width (emoji and @mentions wrap word by word).
                    .when(!crate::widgets::has_emoji(text) && ui::emoji_text::mention_spans(text).is_empty(), |d| {
                        d.w(px(fit_width(text, text_max, window) + 2. * BUBBLE_PAD_X))
                    })
                    .px(px(BUBBLE_PAD_X))
                    .py(px(8.))
                    .rounded_tl(tl)
                    .rounded_tr(tr)
                    .rounded_bl(bl)
                    .rounded_br(br)
                    .bg(if mine { t.bubble_out } else { t.surface2 })
                    .text_color(if mine { t.on_accent_fill } else { t.text })
                    .type_style(Type::Message)
                    .child(crate::widgets::selectable(ElementId::NamedInteger("msg-text".into(), m.id), text.clone(), 0, if mine { t.on_accent_fill } else { t.text }, Type::Message, cx))
                    .into_any_element(),
            },
            MessageBody::Image { seed, aspect } => {
                let w = 236f32.min(340. * aspect.ratio());
                let h = w / aspect.ratio();
                let seed = *seed;
                let (rect, tracker) = crate::media_view::track(ElementId::NamedInteger("mimg-rect".into(), m.id), window, cx);
                div()
                    .id(ElementId::Name(format!("mimg-open-{}", m.id).into()))
                    .relative()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Right, move |e, _, cx| crate::ctxmenu::media_menu(cx, e.position, seed, None, &format!("{seed:x}")))
                    .on_click(move |e, _, cx| {
                        let origin = rect.get().unwrap_or_else(|| crate::media_view::origin_around(e.position(), w, h));
                        let open = crate::media_view::MediaOpen { key: format!("photo-{seed}"), seed, ratio: w / h, video: None, origin };
                        crate::media_view::click(cx, e.click_count(), open);
                    })
                    .child(tracker)
                    .child(photo(ElementId::Name(format!("mimg-{}", m.id).into()), seed, w, h).radius(radius::BUBBLE))
                    .into_any_element()
            }
            MessageBody::Video { seed, aspect, url } => {
                let w = 236f32.min(340. * aspect.ratio());
                let h = w / aspect.ratio();
                let (seed, video) = (*seed, url.clone());
                let inner = match url {
                    Some(url) => crate::widgets::video_view(ElementId::Name(format!("mvid-{}", m.id).into()), format!("dm-{}", m.id), url.clone(), seed, w, h).radius(radius::BUBBLE).into_any_element(),
                    None => photo(ElementId::Name(format!("mvid-{}", m.id).into()), seed, w, h).radius(radius::BUBBLE).into_any_element(),
                };
                div().on_mouse_down(MouseButton::Right, move |e, _, cx| crate::ctxmenu::media_menu(cx, e.position, seed, video.clone(), &format!("{seed:x}"))).child(inner).into_any_element()
            }
            MessageBody::Voice { ms, url } => {
                let key = format!("voice-{}", m.id);
                let playing = crate::media::is_playing(cx, &key);
                let (pos, dur) = crate::media::progress(cx, &key).unwrap_or((0, *ms));
                let total = if dur > 0 { dur } else { *ms };
                // The progress line moves while it plays: redrawn on the player's audio tick.
                crate::media::watch(window, cx, &key);
                let shown = if crate::media::is_current(cx, &key) { pos } else { total };
                let fill = if total > 0 && crate::media::is_current(cx, &key) { (pos as f32 / total as f32).clamp(0., 1.) } else { 0. };
                let fg = if mine { t.on_accent_fill } else { t.text };
                let track = if mine { t.on_accent_fill.opacity(0.4) } else { t.text_tertiary };
                div()
                    .id(ElementId::Name(key.clone().into()))
                    .px(px(12.))
                    .py(px(8.))
                    .rounded_tl(tl)
                    .rounded_tr(tr)
                    .rounded_bl(bl)
                    .rounded_br(br)
                    .bg(if mine { t.bubble_out } else { t.surface2 })
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .when_some(url.clone(), |d, url| d.cursor_pointer().on_click(move |_, _, cx| crate::media::toggle_audio(cx, &key, &url)))
                    .child(ui::icon(if url.is_none() { "mic" } else if playing { "pause" } else { "play" }, 16., fg))
                    .child(div().relative().w(px(90.)).h(px(2.)).rounded(radius::FULL).bg(track).child(div().absolute().left_0().top_0().h(px(2.)).w(px(90. * fill)).rounded(radius::FULL).bg(fg)))
                    .child(div().type_style(Type::Caption).text_color(if mine { t.on_accent_fill } else { t.text_secondary }).child(if total == 0 { "Voice message".to_owned() } else { format!("{}:{:02}", shown / 60_000, shown / 1000 % 60) }))
                    .into_any_element()
            }
            MessageBody::Sticker { seed, aspect, anim } => {
                let w = 160f32.min(160. * aspect.ratio());
                let h = w / aspect.ratio();
                // Animated once its frames are decoded; the still until then.
                match anim.as_deref().and_then(|u| crate::anim::get(u, (w * 2.) as u32, cx)) {
                    Some(img) => gpui_kit::img(gpui_kit::ImageSource::Render(img)).w(px(w)).h(px(h)).rounded(radius::LG).object_fit(gpui_kit::ObjectFit::Contain).into_any_element(),
                    None => photo(ElementId::Name(format!("mstk-{}", m.id).into()), *seed, w, h).radius(radius::LG).into_any_element(),
                }
            }
            MessageBody::ViewOnce { replayable } => div()
                .px(px(12.))
                .py(px(8.))
                .rounded_tl(tl)
                .rounded_tr(tr)
                .rounded_bl(bl)
                .rounded_br(br)
                .border_1()
                .border_color(t.border_subtle)
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(ui::icon("camera", 18., t.text))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(div().type_style(Type::BodyStrong).text_color(t.text).child(if *replayable { "View twice" } else { "View once" }))
                        .child(div().type_style(Type::Caption).text_color(t.text_secondary).child("Open it in the Instagram app on your phone.")),
                )
                .into_any_element(),
            // Call-log row as Instagram's card: "Audio call started · 2:24 PM", round icon on the left.
            MessageBody::Call { video, ended, missed } => {
                let kind = if *video { "Video call" } else { "Audio call" };
                let title = if *missed { format!("Missed {}", kind.to_lowercase()) } else { format!("{kind} {}", if *ended { "ended" } else { "started" }) };
                div()
                    .px(px(14.))
                    .py(px(10.))
                    .rounded_tl(tl)
                    .rounded_tr(tr)
                    .rounded_bl(bl)
                    .rounded_br(br)
                    .bg(t.surface2)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(div().size(px(36.)).rounded(radius::FULL).bg(t.surface4).flex().items_center().justify_center().child(ui::icon(if *video { "video" } else { "phone" }, 18., if *missed { t.danger } else { t.text })))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(div().type_style(Type::BodyStrong).text_color(if *missed { t.danger } else { t.text }).child(title))
                            .child(div().type_style(Type::Caption).text_color(t.text_secondary).child(mock::time_break_label(m.sent_at))),
                    )
                    .into_any_element()
            }
            MessageBody::Share { seed, aspect, title, text, avatar, reel, media_id } => {
                let w = 220f32;
                let h = (w / aspect.ratio()).clamp(120., 390.);
                let media_id = media_id.clone();
                div()
                    .id(ElementId::Name(format!("mshare-{}", m.id).into()))
                    .w(px(w))
                    .rounded(radius::BUBBLE)
                    .overflow_hidden()
                    .bg(t.surface2)
                    .cursor_pointer()
                    .on_click(move |_, _, cx| open_shared(cx, media_id.clone()))
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .when_some(*avatar, |d, a| d.child(photo(ElementId::Name(format!("mshare-av-{}", m.id).into()), a, 24., 24.).radius(radius::FULL)))
                            .child(div().flex_1().min_w_0().truncate().type_style(Type::CalloutStrong).text_color(t.text).child(title.clone())),
                    )
                    .when_some(*seed, |d, sd| {
                        d.child(
                            div()
                                .relative()
                                // The card clips to a rectangle only: the photo rounds its own bottom when it ends the card.
                                .child({
                                    let b = if text.is_empty() { radius::BUBBLE } else { px(0.) };
                                    photo(ElementId::Name(format!("mshare-img-{}", m.id).into()), sd, w, h).corners(px(0.), px(0.), b, b)
                                })
                                .when(*reel, |d| d.child(div().absolute().top(px(8.)).right(px(8.)).child(ui::icon("clapperboard-fill", 20., gpui_kit::white())))),
                        )
                    })
                    .when(!text.is_empty(), |d| d.child(div().px_3().py_2().type_style(Type::Caption).text_color(t.text).line_clamp(2).child(text.clone())))
                    .into_any_element()
            }
            // Drawn as a centered row by `rebuild_rows`; plain text if one ever lands in a bubble.
            MessageBody::Event(text) => div().type_style(Type::Caption).text_color(t.text_secondary).child(text.clone()).into_any_element(),
            MessageBody::Notice(text) => div()
                .px(px(12.))
                .py(px(7.))
                .rounded_tl(tl)
                .rounded_tr(tr)
                .rounded_bl(bl)
                .rounded_br(br)
                .border_1()
                .border_color(t.border_subtle)
                .type_style(Type::Callout)
                .text_color(t.text_secondary)
                .child(text.clone())
                .into_any_element(),
        };

        let reactors_open = p.reactors_open == Some(row_ix);
        let mut distinct: Vec<char> = Vec::new();
        for e in &m.reactions {
            if !distinct.contains(e) {
                distinct.push(*e);
            }
        }
        let count = m.reactions.len();
        let reaction = (!m.reactions.is_empty()).then(|| {
            let row = row_ix;
            // On the sender's side, hanging 16 px below the bubble; opens "who reacted".
            div()
                .id("reaction-pill")
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(p) = this.pane.as_mut() {
                        p.reactors_open = if p.reactors_open == Some(row) { None } else { Some(row) };
                        cx.notify();
                    }
                }))
                .absolute()
                .bottom(px(-16.))
                .when(mine, |d| d.right(px(8.)))
                .when(!mine, |d| d.left(px(8.)))
                .h(px(22.))
                .min_w(px(26.))
                .px_1()
                .rounded(radius::FULL)
                .bg(t.surface3)
                .border_2()
                .border_color(t.bg_app)
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(1.))
                .children(distinct.iter().take(3).map(|e| emoji_image(*e, 14. * pop, cx)))
                .when(count > 1, |d| d.child(div().pl(px(2.)).type_style(Type::Caption).text_color(t.text_secondary).child(count.to_string())))
        });

        // "Reactions": who reacted with what; your own row takes it back.
        let ra = if reactors_open { crate::widgets::enter(ElementId::NamedInteger("reactors-in".into(), m.id), Spring::SNAPPY, window, cx) } else { 0. };
        let reactors_list = reactors_open.then(|| {
            let msg_ix = ix;
            let card = div()
                .id("reactors")
                .opacity(ra)
                .occlude()
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    if let Some(p) = this.pane.as_mut() {
                        p.reactors_open = None;
                        cx.notify();
                    }
                }))
                .mt(px((1. - ra) * 6.))
                .w(px(260.))
                .max_h(px(360.))
                .overflow_y_scroll()
                .py_2()
                .rounded(radius::XL)
                .bg(t.surface3)
                .shadow(t.e2())
                .flex()
                .flex_col()
                .child(div().px_4().pb_2().type_style(Type::Headline).text_color(t.text).child("Reactions"))
                .children(m.reactors.iter().zip(&m.reactions).enumerate().map(|(k, (u, e))| {
                    let (who, e, yours) = (user(cx, *u).clone(), *e, *u == 0);
                    div()
                        .id(ElementId::NamedInteger("reactor".into(), k as u64))
                        .px_4()
                        .py(px(6.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .when(yours, |d| {
                            d.cursor_pointer().hover(|s| s.bg(theme_hover())).on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(p) = this.pane.as_mut() {
                                    p.reactors_open = None;
                                }
                                this.react(msg_ix, e, cx);
                            }))
                        })
                        .child(user_avatar(&who, 32., window, cx))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(div().type_style(Type::Body).text_color(t.text).truncate().child(if yours { "You".to_string() } else { who.username.to_string() }))
                                .when(yours, |d| d.child(div().type_style(Type::Caption).text_color(t.text_secondary).child("Click to remove"))),
                        )
                        .child(emoji_image(e, 22., cx))
                }));
            // Drawn above the chat and the message box, and moved back inside the window near its edges.
            let corner = if mine { gpui_kit::Anchor::TopRight } else { gpui_kit::Anchor::TopLeft };
            div()
                .absolute()
                .top(px(-8.))
                .when(mine, |d| d.right(px(0.)))
                .when(!mine, |d| d.left(px(0.)))
                .child(gpui_kit::deferred(gpui_kit::anchored().anchor(corner).snap_to_window_with_margin(px(8.)).child(card)).with_priority(1))
        });

        // "+" on the reaction bar: any emoji.
        let fa = if p.full_picker == Some(row_ix) { crate::widgets::enter(ElementId::NamedInteger("react-picker-in".into(), m.id), Spring::SNAPPY, window, cx) } else { 0. };
        let p = self.pane.as_mut().expect("pane");
        let full_picker = (p.full_picker == Some(row_ix)).then(|| {
            let msg_ix = ix;
            let this = cx.entity().downgrade();
            div()
                .absolute()
                .bottom(px(44. - (1. - fa) * 8.))
                .opacity(fa)
                .when(mine, |d| d.right_0())
                .when(!mine, |d| d.left_0())
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    if let Some(p) = this.pane.as_mut() {
                        p.full_picker = None;
                        cx.notify();
                    }
                }))
                .child(crate::emoji_picker::picker("react-picker", move |e, _, cx| {
                    let _ = this.update(cx, |v, cx| v.react(msg_ix, e, cx));
                }, window, cx))
        });

        let reaction_bar = (bar > 0.01).then(|| {
            let id = row_ix;
            div()
                .id("picker")
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    if let Some(p) = this.pane.as_mut() {
                        p.pick.animate_to(0.0);
                        cx.notify();
                    }
                }))
                .absolute()
                .top(px(-44. + (1.0 - bar) * 6.))
                .when(mine, |d| d.right_0())
                .when(!mine, |d| d.left_0())
                .opacity(bar)
                .h(px(40.))
                .px_2()
                .rounded(radius::FULL)
                .bg(t.surface3)
                .shadow(t.e2())
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .children(REACTIONS.iter().enumerate().map(|(k, e)| {
                    let e = *e;
                    // Staggered grow (stagger): later emoji trail slightly.
                    let local = ((bar - k as f32 * 0.05) / (1.0 - 0.25)).clamp(0.0, 1.0);
                    div()
                        .id(ElementId::NamedInteger("react".into(), k as u64))
                        .size(px(30.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius::FULL)
                        .hover(|s| s.bg(theme_hover()))
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                            if let Some(&Row::Msg { ix, .. }) = this.pane.as_ref().and_then(|p| p.rows.get(id)) {
                                this.react(ix, e, cx);
                            }
                        }))
                        .child(emoji_image(e, 18. + 6. * local, cx))
                }))
                .child(
                    div()
                        .id("react-more")
                        .size(px(30.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius::FULL)
                        .bg(theme_hover())
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(p) = this.pane.as_mut() {
                                p.full_picker = Some(id);
                                p.pick.animate_to(0.0);
                                cx.notify();
                            }
                        }))
                        .child(ui::icon("plus", 18., t.text)),
                )
        });

        let avatar_slot = (!mine).then(|| {
            div().w(px(35.)).flex_shrink_0().when(last, |d| {
                d.child(crate::widgets::hover_card(ElementId::NamedInteger("msg-av-card".into(), m.id), other.id, crate::widgets::profile_link(ElementId::NamedInteger("msg-av".into(), m.id), other.id, user_avatar(&other, 28., window, cx))))
            })
        });

        // React · Reply · More beside the bubble on hover.
        let reply_name: SharedString = if mine { "yourself".into() } else { sender_name.clone().into() };
        let copy = match &m.body {
            MessageBody::Text(text) => Some(text.clone()),
            _ => None,
        };
        let can_edit = copy.is_some();
        let ma = if menu_open { crate::widgets::enter(ElementId::NamedInteger("msg-menu-in".into(), m.id), Spring::SNAPPY, window, cx) } else { 0. };
        let more_menu = menu_open.then(|| {
            let item = |id: &'static str, label: &'static str, enabled: bool| {
                div()
                    .id(id)
                    .h(px(36.))
                    .px_3()
                    .flex()
                    .items_center()
                    .rounded(radius::MD)
                    .type_style(Type::Callout)
                    .text_color(if enabled { t.text } else { t.text_tertiary })
                    .when(enabled, |d| d.cursor_pointer().hover(|s| s.bg(theme_hover())))
                    .child(label)
            };
            div()
                .id("msg-menu")
                .absolute()
                .bottom(px(36. - (1. - ma) * 6.))
                .opacity(ma)
                .when(mine, |d| d.right_0())
                .when(!mine, |d| d.left_0())
                .w(px(160.))
                .p_1()
                .rounded(radius::LG)
                .bg(t.surface3)
                .shadow(t.e2())
                .occlude()
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    if let Some(p) = this.pane.as_mut() {
                        p.menu = None;
                        cx.notify();
                    }
                }))
                .child(item("menu-copy", "Copy text", copy.is_some()).on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(text) = copy.clone() {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                    }
                    if let Some(p) = this.pane.as_mut() {
                        p.menu = None;
                    }
                    cx.notify();
                })))
                .when(mine && can_edit && m.id <= LOCAL_IDS, |d| {
                    let mid = m.id;
                    d.child(item("menu-edit", "Edit", true).on_click(cx.listener(move |this, _, window, cx| this.start_edit(mid, window, cx))))
                })
                .child(item("menu-forward", "Forward", m.id <= LOCAL_IDS).on_click({
                    let msg = m.clone();
                    cx.listener(move |this, _, _, cx| {
                        if let Some(p) = this.pane.as_mut() {
                            p.menu = None;
                        }
                        this.forwarding = Some(msg.clone());
                        cx.notify();
                    })
                }))
                .when(mine && m.id <= LOCAL_IDS, |d| {
                    let mid = m.id;
                    d.child(item("menu-unsend", "Unsend", true).on_click(cx.listener(move |this, _, _, cx| this.unsend(mid, cx))))
                })
        });
        let hover_actions = (actions > 0.01).then(|| {
            div()
                .relative()
                .w(px(96.))
                .flex_shrink_0()
                .self_center()
                .flex()
                .flex_row()
                .when(mine, |d| d.justify_end())
                .opacity(actions)
                .child(IconButton::new("react", "smile-plus").side(16.).tooltip("React").on_click(cx.listener(move |this, _, _, cx| this.open_picker(row_ix, cx))))
                .child(IconButton::new("reply", "reply").side(16.).tooltip("Reply").on_click(cx.listener(move |this, _, window, cx| {
                    this.reply_to = Some(reply_name.clone());
                    this.reply_msg = this.pane.as_ref().and_then(|p| p.messages.get(ix)).cloned();
                    // Type the reply straight away, like Instagram.
                    this.composer.update(cx, |c, cx| c.focus(window, cx));
                    cx.notify();
                })))
                .child(IconButton::new("more", "ellipsis").side(16.).tooltip("More").on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(p) = this.pane.as_mut() {
                        // Open only: a click on More while open is also the menu's click-outside.
                        p.menu = Some(row_ix);
                        cx.notify();
                    }
                })))
                .children(more_menu)
        });
        let (before, after) = if mine { (hover_actions, None) } else { (None, hover_actions) };
        let reacted = !m.reactions.is_empty();

        div()
            .id(ElementId::Integer(m.id))
            .w_full()
            .px_4()
            .pt(px(if first { 6. } else { 1. }))
            .pb(px(if reacted && !seen && !failed { 16. } else { 1. }))
            .flex()
            .flex_row()
            .items_end()
            .when(mine, |d| d.justify_end())
            // The sent bubble starts where the composer is and springs into place.
            .relative()
            .top(px(flight * 16.))
            .opacity(1.0 - flight * 0.8)
            .on_hover(cx.listener(move |this, h: &bool, _, cx| {
                let Some(p) = this.pane.as_mut() else { return };
                if *h && p.hovered != Some(row_ix) {
                    p.hovered = Some(row_ix);
                    p.bar.snap(0.0);
                    p.bar.animate_to(1.0);
                    cx.notify();
                } else if !*h && p.hovered == Some(row_ix) {
                    p.bar.animate_to(0.0);
                    cx.notify();
                }
            }))
            .children(avatar_slot)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .when(mine, |d| d.items_end()).when(!mine, |d| d.items_start())
                    .min_w_0()
                    .max_w(relative(0.7))
                    .when(group && !mine && first && m.reply.is_none(), |d| {
                        let label = div().pl(px(12.)).pb(px(2.)).type_style(Type::Caption).text_color(t.text_secondary).child(sender_name.clone());
                        d.child(crate::widgets::hover_card(ElementId::NamedInteger("msg-name-card".into(), m.id), other.id, crate::widgets::profile_link(ElementId::NamedInteger("msg-name".into(), m.id), other.id, label)))
                    })
                    // A reply to a story / repost / note: Instagram's line, then the thumbnail with the bar.
                    .when_some(m.quote.clone(), |d, (line, seed)| {
                        let thumb = match seed {
                            Some(s) => crate::widgets::photo(ElementId::NamedInteger("quote-thumb".into(), m.id), s, 72., 104.).radius(radius::LG).into_any_element(),
                            None => div().w(px(72.)).h(px(104.)).rounded(radius::LG).bg(t.surface2).into_any_element(),
                        };
                        let bar = div().w(px(3.)).rounded(radius::FULL).bg(t.border_subtle);
                        d.when(!line.is_empty(), |d| d.child(div().px(px(12.)).pb(px(2.)).type_style(Type::Caption).text_color(t.text_secondary).child(line)))
                            .child(div().flex().flex_row().gap(px(6.)).pb(px(4.)).opacity(0.85).children(if mine { [thumb, bar.into_any_element()] } else { [bar.into_any_element(), thumb] }))
                    })
                    // Instagram's reply: "X replied to Y" over a dimmed quote with a bar on the sender's side.
                    .when_some(m.reply.clone(), |d, (whose, quoted)| {
                        let who = if mine { "You".to_string() } else { sender_name.clone() };
                        let mine_quoted = whose == "you";
                        let whose = if whose.is_empty() { "a message".to_string() } else { whose };
                        let jump = quoted.clone();
                        let quote = div()
                            .id("reply-quote")
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| this.jump_to_quoted(ix, mine_quoted, jump.clone(), cx)))
                            .max_w(px(260.))
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(radius::BUBBLE)
                            .bg(t.surface2)
                            .opacity(0.7)
                            .type_style(Type::Callout)
                            .text_color(t.text_secondary)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(quoted);
                        let bar = div().w(px(3.)).rounded(radius::FULL).bg(t.border_subtle);
                        d.child(div().px(px(12.)).pb(px(2.)).type_style(Type::Caption).text_color(t.text_secondary).child(format!("{who} replied to {whose}")))
                            .child(div().flex().flex_row().gap(px(6.)).pb(px(2.)).children(if mine { [quote.into_any_element(), bar.into_any_element()] } else { [bar.into_any_element(), quote.into_any_element()] }))
                    })
                    // React · Reply · More sit beside the bubble itself, centered on it (not on the name
                    // or reply quote above it, which pulled them off-center).
                    .child(div().flex().flex_row().items_center().children(before).child(
                        div()
                            .id("bubble")
                            .relative()
                            // The Ctrl+F match on screen.
                            .when(hit, |d| d.rounded(radius::BUBBLE).border_2().border_color(t.accent))
                            .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                                if e.click_count() == 2 {
                                    this.heart(ix, cx);
                                }
                            }))
                            .child(bubble)
                            .children(reaction)
                            .children(reaction_bar)
                            .children(reactors_list)
                            .children(full_picker),
                    ).children(after))
                    .when(failed, |d| {
                        let id = m.id;
                        let waiting = self.offline.iter().any(|q| q.1 == id);
                        d.child(
                            div()
                                .id("retry")
                                .mt(px(if reacted { 18. } else { 4. }))
                                .type_style(Type::Caption)
                                .text_color(if waiting { t.text_secondary } else { t.heart })
                                .when(!waiting, |d| d.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.retry(id, cx))))
                                .child(if waiting { "Waiting for connection…" } else { "Couldn't send · Retry" }),
                        )
                    })
                    // Live: Instagram's read receipts. Mock: everything older than now was seen.
                    .when(seen && !failed, |d| {
                        let read = seen_at.map_or(m.sent_at < mock::now(), |at| at >= m.sent_at);
                        d.child(
                            div()
                                .mt(px(if reacted { 18. } else { 4. }))
                                .type_style(Type::Caption)
                                .text_color(t.text_secondary)
                                .child(if read { "Seen" } else { "Sent" }),
                        )
                    }),
            )
            .into_any_element()
    }

    /// Pill / circle click: spring-scroll to the newest message (the render loop finishes it).
    fn jump_down(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = self.pane.as_mut() {
            p.unread = 0;
            p.list.set_follow_mode(gpui_kit::FollowMode::Normal);
            let mut s = Animated::new(0.0, Spring::SMOOTH);
            s.animate_to(48.0);
            p.scroll = Some((s, 0.0));
        }
        cx.notify();
    }

    fn render_pane(&mut self, pane_is_leaving: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx).clone();
        let p = if pane_is_leaving { &self.leaving.as_ref().expect("leaving").0 } else { self.pane.as_ref().expect("pane") };
        let u = user(cx, p.thread.user).clone();
        let loading = p.loading;
        let list_state = p.list.clone();
        let group = is_group(&p.thread);
        let active = active_of(cx, &p.thread).filter(|_| !group);
        let subtitle = if group { format!("{} members", p.people().len() + 1) } else { active.map_or_else(|| u.username.to_string(), active_label) };
        let header = div()
            .min_h(px(44.))
            .flex_shrink_0()
            .p_4()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(t.border_subtle)
            .child(if group { group_face(&p.thread, 44., t.bg_app, window, cx).into_any_element() } else { presence(story_face(("header-story", u.id), u.id, 44., t.bg_app, |s, cx| crate::widgets::profile_link("thread-header-avatar", u.id, user_avatar(&u, s, window, cx)).into_any_element(), cx), 44., active == Some(0), t.bg_app, &t).into_any_element() })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().type_style(Type::Headline).text_color(t.text).truncate().child(thread_name(cx, &p.thread)))
                    .child(div().type_style(Type::Caption).text_color(t.text_secondary).child(subtitle)),
            )
            .when(!is_draft(p.thread.id), |d| {
                let thread = p.thread.clone();
                let ongoing = cx.global::<crate::call::Call>().ongoing_thread == Some(p.thread.id);
                d.child(IconButton::new("call-start", "phone").side(24.).color(if ongoing { t.success } else { t.text }).tooltip(if ongoing { "Join ongoing call" } else { "Start voice call" }).on_click(move |_, _, cx| {
                    if ongoing { crate::call::join(cx, &thread) } else { crate::call::start(cx, &thread) }
                }))
            })
            .child(IconButton::new("info", "info").side(24.).color(t.text).tooltip("Conversation information").on_click(cx.listener(|this, _, window, cx| {
                this.details = Some(!this.details_shown(window));
                cx.notify();
            })));
        let body: AnyElement = if loading {
            div()
                .flex_1()
                .p_4()
                .flex()
                .flex_col()
                .justify_end()
                .gap_2()
                .children((0..6).map(|i| {
                    let mine = i % 3 == 1;
                    div().flex().when(mine, |d| d.justify_end()).child(skeleton(cx).h(px(36.)).w(px(120. + (i * 37 % 140) as f32)).rounded(radius::BUBBLE))
                }))
                .into_any_element()
        } else {
            let (unread, pill, down) = (p.unread, p.pill.value(), p.down.value());
            let pill_el = (pill > 0.01).then(|| {
                let label = if unread > 1 { format!("{unread} new messages") } else { "New messages".to_owned() };
                div()
                    .absolute()
                    .bottom(px(12.))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("new-pill")
                            .opacity(pill)
                            .mb(px(-8. * (1. - pill)))
                            .h(px(32.))
                            .px_4()
                            .rounded(radius::FULL)
                            .bg(t.accent_fill)
                            .shadow(t.e2())
                            .flex()
                            .items_center()
                            .gap_1()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| this.jump_down(cx)))
                            .child(ui::icon("chevron-down", 14., t.on_accent_fill))
                            .child(div().type_style(Type::CalloutStrong).text_color(t.on_accent_fill).child(label)),
                    )
            });
            let down_el = (down > 0.01).then(|| {
                div().absolute().bottom(px(12.)).right(px(16.)).child(
                    div()
                        .id("jump-down")
                        .opacity(down)
                        .mb(px(-8. * (1. - down)))
                        .size(px(38.))
                        .rounded(radius::FULL)
                        .bg(t.surface3)
                        .shadow(t.e2())
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.jump_down(cx)))
                        .child(ui::icon("chevron-down", 18., t.text)),
                )
            });
            div()
                .flex_1()
                .min_h_0()
                .relative()
                .child(list(list_state.clone(), cx.processor(|this, ix, window, cx| this.render_row(ix, window, cx))).size_full())
                .child(gpui_kit::base::Scrollbar::vertical(&list_state))
                .children(pill_el)
                .children(down_el)
                .into_any_element()
        };
        let search = self.search_bar(window, cx);
        let pane_w = ui::zoom::viewport(window).width - crate::shell::SIDEBAR_W - self.inbox_w - if self.details_shown(window) { 300. } else { 0. };
        let call = crate::call::panel(p.thread.id, pane_w, false, window, cx);
        div().size_full().flex().flex_col().child(header).children(call).children(search).child(body).into_any_element()
    }

    /// Instagram's inbox header: account name, compose, a search pill, then "Messages · Requests".
    /// Notes tray: your own note first, then partners' notes; a note opens its thread.
    fn notes_tray(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let me = user(cx, 0).clone();
        let mut items = vec![note_item("note-me", &me, "Your note".into(), self.my_note.clone(), window, cx).on_click(cx.listener(|this, _, window, cx| this.open_note(0, window, cx)))];
        // Instagram's own tray has everyone; per-thread notes are only the fallback.
        for (u, note, _) in &self.tray {
            let (id, who) = (*u, user(cx, *u).clone());
            items.push(
                note_item(ElementId::NamedInteger("tray-note".into(), id), &who, who.username.clone().into(), Some(note.clone()), window, cx)
                    .on_click(cx.listener(move |this, _, window, cx| this.open_note(id, window, cx))),
            );
        }
        for th in self.threads.iter().flatten().filter(|th| th.note.is_some() && self.tray.is_empty()) {
            let u = user(cx, th.user).clone();
            let id = th.id;
            items.push(
                note_item(ElementId::NamedInteger("note".into(), id), &u, u.username.clone().into(), th.note.clone(), window, cx)
                    .on_click(cx.listener(move |this, _, window, cx| this.open_note(id, window, cx))),
            );
        }
        div().id("notes-tray").mx(px(-12.)).pt_2().overflow_x_scroll().flex().flex_row().children(items)
    }

    /// Instagram's inbox header: account name, compose, a search pill, notes, then "Messages · Requests".
    fn inbox_header(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let me = user(cx, 0).username.clone();
        div()
            .flex_shrink_0()
            .px(px(24.))
            .pt(px(36.))
            .pb(px(12.))
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("account-switch")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .cursor_pointer()
                            .on_click(|_, _, cx| crate::shell::open_accounts(cx))
                            .child(div().type_style(Type::Title2).text_color(t.text).child(me))
                            .child(ui::icon("chevron-down", 16., t.text)),
                    )
                    .child(div().flex_1())
                    .child(IconButton::new("compose", "square-pen").side(22.).color(t.text).tooltip("New message").on_click(cx.listener(|this, _, w, cx| this.open_new_message(w, cx)))),
            )
            .child(
                div()
                    .rounded(radius::FULL)
                    .bg(t.surface3)
                    .h(px(40.))
                    .px_4()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .type_style(Type::Body)
                    .text_color(t.text)
                    .child(ui::icon("search", 16., t.text_secondary))
                    .child(div().flex_1().min_w_0().child(Input::new(&self.inbox_query))),
            )
            .child(self.notes_tray(window, cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .child(div().type_style(Type::Headline).font_weight(FontWeight::BOLD).text_color(t.text).child("Messages"))
                    // No requests are loaded, so the link sits at Instagram's 70% "none" opacity.
                    .child(
                        div()
                            .id("requests")
                            .cursor_pointer()
                            .type_style(Type::CalloutStrong)
                            .text_color(t.accent)
                            .opacity(0.7)
                            .on_click(cx.listener(|this, _, _, cx| this.show_requests(cx)))
                            .child("Requests"),
                    ),
            )
    }

    /// "Message requests": Lumen doesn't load requests yet, so it's Instagram's empty state.
    fn requests_view(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let rows: Option<Vec<AnyElement>> = self.request_threads.clone().filter(|l| !l.is_empty()).map(|list| {
            list.into_iter()
                .map(|th| {
                    let u = user(cx, th.user).clone();
                    let name = thread_name(cx, &th);
                    let (open, accept) = (th.clone(), th.clone());
                    div()
                        .id(ElementId::NamedInteger("request".into(), th.id))
                        .px_4()
                        .py_2()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            // Opening shows the conversation without accepting it.
                            let list = this.threads.get_or_insert_with(Vec::new);
                            if !list.iter().any(|t| t.id == open.id) {
                                list.push(open.clone());
                                this.inbox.splice(list.len() - 1..list.len() - 1, 1);
                            }
                            this.open_thread(open.id, window, cx);
                        }))
                        .child(user_avatar(&u, 44., window, cx))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(div().type_style(Type::Body).text_color(t.text).truncate().child(name))
                                .child(div().type_style(Type::Caption).text_color(t.text_secondary).truncate().child(th.preview.clone())),
                        )
                        .child(
                            Pressable::new(ElementId::NamedInteger("accept".into(), th.id))
                                .radius(radius::MD)
                                .fill(t.accent_fill)
                                .h(px(30.))
                                .px_3()
                                .flex()
                                .items_center()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.accept_request(accept.clone(), window, cx);
                                }))
                                .child(div().type_style(Type::CalloutStrong).text_color(t.on_accent_fill).child("Accept")),
                        )
                        .into_any_element()
                })
                .collect()
        });
        let loading = self.request_threads.is_none();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(16.))
                    .pt(px(36.))
                    .pb(px(12.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(IconButton::new("requests-back", "arrow-left").side(22.).color(t.text).tooltip("Back").on_click(cx.listener(|this, _, _, cx| {
                        this.requests = false;
                        cx.notify();
                    })))
                    .child(div().type_style(Type::Title2).text_color(t.text).child("Message requests")),
            )
            .when_some(rows, |d, rows| d.child(div().id("request-list").flex_1().overflow_y_scroll().children(rows)))
            .when(loading, |d| {
                d.child(crate::widgets::slow_skeleton("requests-skel", window, cx, |cx| {
                    div()
                        .children((0..6).map(|_| {
                            div()
                                .px_4()
                                .py_2()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .child(ui::skeleton(cx).size(px(56.)).rounded(radius::FULL))
                                .child(div().flex().flex_col().gap(px(6.)).child(ui::skeleton(cx).w(px(140.)).h(px(12.))).child(ui::skeleton(cx).w(px(200.)).h(px(10.))))
                        }))
                        .into_any_element()
                }))
            })
            .when(self.request_threads.as_ref().is_some_and(|l| l.is_empty()), |d| {
                d.child(div().flex_1().flex().items_center().justify_center().child(match self.request_err.clone() {
                    Some(why) => ui::error_state(why, crate::widgets::retry(cx, |this, cx| this.show_requests(cx)), cx),
                    None => ui::empty_state("message-circle", "No message requests", "You don't have any message requests.", None, cx),
                }))
            })
    }

    /// Conversation details beside the thread: who it is, a local Mute toggle, their profile.
    fn details_view(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx).clone();
        let Some(p) = self.pane.as_ref() else { return div().into_any_element() };
        let (tid, uid) = (p.thread.id, p.thread.user);
        let u = user(cx, uid).clone();
        let muted = self.mute.get(&tid).copied().unwrap_or(p.thread.muted);
        let group = is_group(&p.thread);
        let people = p.people();
        let (title, subtitle) = if group { (thread_name(cx, &p.thread), format!("{} members", people.len() + 1)) } else { (u.name.to_string(), u.username.to_string()) };
        let members: Vec<AnyElement> = if group {
            people
                .iter()
                .map(|&id| {
                    let m = user(cx, id).clone();
                    Pressable::new(ElementId::NamedInteger("details-member".into(), id))
                        .radius(px(0.))
                        .h(px(56.))
                        .px_4()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .on_click(move |_, _, cx| crate::shell::open_profile(cx, id))
                        .child(user_avatar(&m, 40., window, cx))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(div().type_style(Type::Body).text_color(t.text).truncate().child(m.name.clone()))
                                .child(div().type_style(Type::Caption).text_color(t.text_secondary).truncate().child(m.username.clone())),
                        )
                        .into_any_element()
                })
                .collect()
        } else {
            Vec::new()
        };
        div()
            .w(px(300.))
            .h_full()
            .flex_shrink_0()
            .border_l_1()
            .border_color(t.border_subtle)
            .flex()
            .flex_col()
            .child(div().min_h(px(76.)).px_4().flex().items_center().border_b_1().border_color(t.border_subtle).type_style(Type::Headline).text_color(t.text).child("Details"))
            .child(
                div()
                    .py_6()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1()
                    .child(user_avatar(&u, 72., window, cx))
                    .child(div().mt_2().type_style(Type::Headline).text_color(t.text).child(title))
                    .child(div().type_style(Type::Callout).text_color(t.text_secondary).child(subtitle)),
            )
            .child(
                Pressable::new("details-mute")
                    .radius(px(0.))
                    .h(px(48.))
                    .px_4()
                    .flex()
                    .flex_row()
                    .items_center()
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_mute(tid, cx)))
                    .child(div().flex_1().type_style(Type::Body).text_color(t.text).child("Mute messages"))
                    .child(switch(muted, &t)),
            )
            .when(!group, |d| {
                d.child(
                    Pressable::new("details-profile")
                        .radius(px(0.))
                        .h(px(48.))
                        .px_4()
                        .flex()
                        .items_center()
                        .on_click(move |_, _, cx| crate::shell::open_profile(cx, uid))
                        .child(div().type_style(Type::Body).text_color(t.text).child("View profile")),
                )
            })
            .when(group, |d| {
                d.child(div().px_4().pt_3().pb_1().type_style(Type::CalloutStrong).text_color(t.text).child("Members"))
                    .child(div().id("details-members").max_h(px(280.)).overflow_y_scroll().flex().flex_col().children(members))
            })
            .child(self.shared_media(window, cx))
            .into_any_element()
    }

    /// Photos and videos in the loaded part of the chat, newest first; a tile opens the viewer.
    fn shared_media(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx).clone();
        let Some(p) = self.pane.as_ref() else { return div().into_any_element() };
        let items: Vec<(u64, u64, f32, Option<String>)> = p
            .messages
            .iter()
            .rev()
            .filter_map(|m| match &m.body {
                MessageBody::Image { seed, aspect } => Some((m.id, *seed, aspect.ratio(), None)),
                MessageBody::Video { seed, aspect, url } => Some((m.id, *seed, aspect.ratio(), url.clone())),
                _ => None,
            })
            .take(60)
            .collect();
        let tile = 92.;
        let _ = window;
        div()
            .id("shared-media")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .border_t_1()
            .border_color(t.border_subtle)
            .child(div().px_4().pt_4().pb_2().type_style(Type::BodyStrong).text_color(t.text).child("Media"))
            .child(if items.is_empty() {
                div().px_4().type_style(Type::Callout).text_color(t.text_secondary).child("Photos and videos you share appear here.").into_any_element()
            } else {
                div()
                    .px_2()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(2.))
                    .children(items.into_iter().map(|(mid, seed, ratio, video)| {
                        let is_video = video.is_some();
                        let (rect, tracker) = crate::media_view::track(ElementId::NamedInteger("shared-rect".into(), mid), window, cx);
                        div()
                            .id(ElementId::NamedInteger("shared".into(), mid))
                            .relative()
                            .size(px(tile))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Right, {
                                let video = video.clone();
                                move |e, _, cx| crate::ctxmenu::media_menu(cx, e.position, seed, video.clone(), &format!("{seed:x}"))
                            })
                            .on_click(move |e, _, cx| {
                                let key = if video.is_some() { format!("dm-{mid}") } else { format!("photo-{seed}") };
                                let origin = rect.get().unwrap_or_else(|| crate::media_view::origin_around(e.position(), tile, tile));
                                crate::shell::open_media(cx, crate::media_view::MediaOpen { key, seed, ratio, video: video.clone(), origin });
                            })
                            .child(tracker)
                            .child(photo(ElementId::NamedInteger("shared-img".into(), mid), seed, tile, tile))
                            .when(is_video, |d| d.child(div().absolute().top(px(6.)).right(px(6.)).child(ui::icon("play", 14., gpui_kit::white()))))
                    }))
                    .into_any_element()
            })
            .into_any_element()
    }

    /// The "New message" dialog over the Messages screen.
    fn new_message_view(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx).clone();
        let Some(n) = self.new_msg.as_ref() else { return div().into_any_element() };
        let appear = crate::widgets::spring_to("new-message-appear", 0.0, 1.0, Spring::SNAPPY, true, window, cx);
        let has_query = !n.input.read(cx).value().trim().is_empty();
        let rows: Vec<AnyElement> = n
            .hits
            .clone()
            .into_iter()
            .map(|id| {
                let u = user(cx, id).clone();
                Pressable::new(ElementId::NamedInteger("new-msg-hit".into(), id))
                    .radius(px(0.))
                    .px_4()
                    .py_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .on_click(cx.listener(move |this, _, w, cx| this.start_chat(id, w, cx)))
                    .child(user_avatar(&u, 44., window, cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(div().type_style(Type::BodyStrong).text_color(t.text).truncate().child(u.name.clone()))
                            .child(div().type_style(Type::Callout).text_color(t.text_secondary).truncate().child(u.username.clone())),
                    )
                    .into_any_element()
            })
            .collect();
        let empty = rows.is_empty();
        div()
            .id("new-message-layer")
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| this.close_new_message(w, cx)))
            .child(div().absolute().inset_0().bg(t.scrim).opacity(0.5 * appear))
            .child(
                div()
                    .id("new-message")
                    .absolute()
                    .top(px(80. - 8. * (1. - appear)))
                    .left(relative(0.5))
                    .ml(px(-274.))
                    .w(px(548.))
                    .h(px(460.))
                    .opacity(appear)
                    .rounded(radius::XL)
                    .bg(t.surface3)
                    .shadow(t.e3())
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .capture_key_down(cx.listener(|this, e: &KeyDownEvent, w, cx| {
                        if e.keystroke.key == "escape" {
                            this.close_new_message(w, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        div()
                            .h(px(44.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .relative()
                            .border_b_1()
                            .border_color(t.border_subtle)
                            .child(div().type_style(Type::Headline).text_color(t.text).child("New message"))
                            .child(div().absolute().right(px(4.)).child(IconButton::new("new-msg-close", "x").side(18.).color(t.text).tooltip("Close").on_click(cx.listener(|this, _, w, cx| this.close_new_message(w, cx))))),
                    )
                    .child(
                        div()
                            .h(px(44.))
                            .px_4()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .border_b_1()
                            .border_color(t.border_subtle)
                            .child(div().type_style(Type::BodyStrong).text_color(t.text).child("To:"))
                            .child(div().flex_1().type_style(Type::Body).text_color(t.text).child(Input::new(&n.input))),
                    )
                    .child(div().id("new-msg-hits").flex_1().min_h_0().overflow_y_scroll().py_2().children(rows).when(empty, |d| {
                        d.child(
                            div()
                                .px_4()
                                .py_3()
                                .type_style(Type::Callout)
                                .text_color(t.text_secondary)
                                .child(if has_query { "No account found." } else { "Search for people to message." }),
                        )
                    })),
            )
            .into_any_element()
    }

    fn composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let send = self.send.value();
        let tools = 1.0 - send;
        let pick = self.emoji_p.value();
        // The composer's emoji button: the full picker above the input.
        let picker = (pick > 0.01).then(|| {
            let this = cx.entity().downgrade();
            div()
                .id("composer-emoji")
                .absolute()
                .left(px(16.))
                .bottom(px(56. - (1.0 - pick) * 6.))
                .opacity(pick)
                .on_mouse_down_out(cx.listener(|this, _, _, cx| this.toggle_emoji(false, cx)))
                .child(crate::emoji_picker::picker("compose-picker", move |e, window, cx| {
                    let _ = this.update(cx, |v, cx| {
                        v.composer.update(cx, |c, cx| {
                            c.insert(e.to_string(), window, cx);
                            c.focus(window, cx);
                        });
                        v.set_has_text(true, cx);
                    });
                }, window, cx))
        });
        let editing_bar = self.editing.map(|_| {
            div()
                .px_2()
                .pb_2()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().flex_1().type_style(Type::Caption).text_color(t.accent).child("Editing message"))
                .child(IconButton::new("cancel-edit", "x").side(14.).tooltip("Cancel edit").on_click(cx.listener(|this, _, window, cx| {
                    this.editing = None;
                    this.composer.update(cx, |c, cx| c.set_value("", window, cx));
                    this.set_has_text(false, cx);
                    cx.notify();
                })))
        });
        let reply = self.reply_to.clone().map(|name| {
            div()
                .px_2()
                .pb_2()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().flex_1().min_w_0().truncate().type_style(Type::Caption).text_color(t.text_secondary).child(format!("Replying to {name}")))
                .child(IconButton::new("cancel-reply", "x").side(14.).tooltip("Cancel reply").on_click(cx.listener(|this, _, _, cx| {
                    this.reply_to = None;
                    this.reply_msg = None;
                    cx.notify();
                })))
        });
        let gif_panel = self.gif_panel(window, cx);
        let recording_bar = self.recording_bar(window, cx);
        div()
            .flex_shrink_0()
            .p_4()
            .relative()
            .children(picker)
            .children(gif_panel)
            .children(recording_bar)
            .children(self.attachment_tray(window, cx))
            .children(editing_bar)
            .children(reply)
            .key_context("Composer")
            .on_action(cx.listener(|this, _: &PasteMedia, window, cx| {
                if !this.paste_media(cx)
                    && let Some(text) = cx.read_from_clipboard().and_then(|c| c.text())
                {
                    this.composer.update(cx, |c, cx| c.replace(text, window, cx));
                }
            }))
            .when(self.recording.is_none(), |d| d.child(
                div()
                    .min_h(px(44.))
                    .px_1()
                    .py(px(1.))
                    .rounded(px(22.))
                    .border_1()
                    .border_color(t.border_strong)
                    .flex()
                    .flex_row()
                    .items_end()
                    .child(IconButton::new("emoji", "smile").side(24.).color(t.text).tooltip("Emoji").on_click(cx.listener(|this, _, _, cx| this.toggle_emoji(true, cx))))
                    .child(div().flex_1().min_w_0().px_1().py(px(10.)).type_style(Type::Message).text_color(t.text).child(Textarea::new(&self.composer)))
                    // Mic · photo · sticker morph into "Send": each slot springs its width and fades.
                    .when(tools > 0.01, |d| {
                        d.child(
                            div()
                                .w(px(120. * tools))
                                .flex_shrink_0()
                                .overflow_hidden()
                                .opacity(tools.min(1.0))
                                .flex()
                                .flex_row()
                                .child(IconButton::new("mic", "mic").side(24.).color(t.text).tooltip("Voice message").on_click(cx.listener(|this, _, _, cx| this.start_recording(cx))))
                                .child(IconButton::new("photo", "image").side(24.).color(t.text).tooltip("Attach photo").on_click(cx.listener(|this, _, _, cx| this.pick_photo(cx))))
                                .child(IconButton::new("sticker", "sticker").side(24.).color(t.text).tooltip("GIF").on_click(cx.listener(|this, _, window, cx| this.toggle_gifs(window, cx)))),
                        )
                    })
                    .when(send > 0.01, |d| {
                        d.child(
                            div().w(px(56. * send)).flex_shrink_0().overflow_hidden().opacity(send.min(1.0)).child(
                                Pressable::new("send")
                                    .radius(radius::MD)
                                    .h(px(40.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .on_click(cx.listener(|this, _, window, cx| this.send_message(window, cx)))
                                    .child(div().type_style(Type::BodyStrong).font_weight(FontWeight::SEMIBOLD).text_color(t.accent).child("Send")),
                            ),
                        )
                    }),
            ))
    }
}

/// "Active now" / "Active 12m ago" / "Active 2h ago".
fn active_label(minutes: i64) -> String {
    match minutes {
        0 => "Active now".into(),
        1..60 => format!("Active {minutes}m ago"),
        _ => format!("Active {}h ago", minutes / 60),
    }
}

/// Avatar with Instagram's green "active now" dot, ringed in the surface colour behind it.
/// With a story in the tray: the gradient ring, and clicking the face plays it (not the row's click).
/// A group's face, like Instagram: its custom photo, else two members' faces overlapping
/// (back one top-left, front one bottom-right with a `bg` cut-out ring).
fn group_face(thread: &Thread, side: f32, bg: gpui_kit::Hsla, window: &mut Window, cx: &mut gpui_kit::App) -> gpui_kit::Div {
    if let Some(seed) = thread.icon {
        return div().size(px(side)).child(crate::widgets::photo(ElementId::NamedInteger("group-icon".into(), thread.id), seed, side, side).radius(radius::FULL));
    }
    let first = thread.members.first().copied().unwrap_or(thread.user);
    let (a, b) = (user(cx, first).clone(), user(cx, thread.members.get(1).copied().unwrap_or(first)).clone());
    let small = (side * 0.72).round();
    div()
        .relative()
        .size(px(side))
        .flex_shrink_0()
        .child(div().absolute().top_0().left_0().child(user_avatar(&b, small, window, cx)))
        .child(div().absolute().bottom(px(-2.)).right(px(-2.)).p(px(2.)).rounded(radius::FULL).bg(bg).child(user_avatar(&a, small, window, cx)))
}

/// `side` is the whole footprint: with a ring the face shrinks so ringed and plain rows line up.
fn story_face(id: (&'static str, u64), user: u64, side: f32, bg: gpui_kit::Hsla, avatar: impl FnOnce(f32, &mut gpui_kit::App) -> AnyElement, cx: &mut gpui_kit::App) -> gpui_kit::Div {
    let Some((tray, ix)) = crate::feed::story_of(cx, user) else { return div().child(avatar(side, cx)) };
    // Ring + gap take ~5 px a side at these sizes (see `ui::story_ring`).
    let inner = side - 10.;
    let face = avatar(inner, cx);
    let seen = tray[ix].seen || crate::data::overrides(cx).seen_stories.contains(&user);
    div().child(
        div()
            .id(ElementId::NamedInteger(id.0.into(), id.1))
            .cursor_pointer()
            .on_click(move |e, _, cx| {
                cx.stop_propagation();
                let p = e.position();
                let origin = gpui_kit::Bounds::new(gpui_kit::point(p.x - px(side / 2.), p.y - px(side / 2.)), gpui_kit::size(px(side), px(side)));
                crate::shell::open_story(cx, crate::feed::OpenStory { segment: 0, stories: tray.clone(), index: ix, origin, origins: vec![] });
            })
            .child(ui::story_ring_on(face, inner, seen, bg, cx)),
    )
}

fn presence(avatar: gpui_kit::Div, side: f32, active: bool, ring: gpui_kit::Hsla, t: &ui::Theme) -> gpui_kit::Div {
    let dot = side * 0.21;
    div().relative().flex_shrink_0().size(px(side)).child(avatar).when(active, |d| {
        d.child(div().absolute().right(px(-1.)).bottom(px(-1.)).size(px(dot + 4.)).rounded(radius::FULL).bg(ring).p(px(2.)).child(div().size_full().rounded(radius::FULL).bg(t.success)))
    })
}

/// Notes tray item: 96 wide, avatar 74, a note bubble with a dot tail above it, name below.
fn note_item(id: impl Into<ElementId>, u: &mock::User, name: SharedString, note: Option<String>, window: &mut Window, cx: &mut gpui_kit::App) -> Pressable {
    let t = theme(cx).clone();
    let (text, color) = match note {
        Some(n) => (n, t.text),
        None => ("Note...".to_string(), t.text_tertiary),
    };
    // Text + song notes: the song rides above the text in small type.
    let (song, text) = match text.split_once('\n') {
        Some((body, song)) => (Some(song.to_string()), body.to_string()),
        None => (None, text),
    };
    Pressable::new(id)
        .radius(radius::LG)
        .w(px(96.))
        .flex_shrink_0()
        .pt(px(26.))
        .pb_1()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .child(user_avatar(u, 74., window, cx))
        .child(div().max_w(px(88.)).truncate().type_style(Type::Caption).text_color(t.text_secondary).child(name))
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .flex()
                .flex_col()
                .items_center()
                .child(
                    div()
                        .flex_shrink_0()
                        .max_w(px(140.))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(20.))
                        .bg(t.surface3)
                        .shadow(t.e1())
                        .flex()
                        .flex_col()
                        .items_center()
                        .when_some(song, |d, s| d.child(div().max_w_full().truncate().type_style(Type::Caption).text_color(t.text_secondary).child(s)))
                        .child(div().max_w_full().truncate().type_style(Type::Caption).text_color(color).child(emoji_text(&text))),
                )
                .child(div().ml(px(-20.)).mt(px(2.)).size(px(6.)).rounded(radius::FULL).bg(t.surface3)),
        )
}

/// A small on/off switch (Mute).
fn switch(on: bool, t: &ui::Theme) -> impl IntoElement {
    div()
        .w(px(40.))
        .h(px(24.))
        .p(px(2.))
        .rounded(radius::FULL)
        .bg(if on { t.accent_fill } else { t.surface2 })
        .flex()
        .when(on, |d| d.justify_end())
        .child(div().size(px(20.)).rounded(radius::FULL).bg(gpui_kit::white()))
}

fn theme_hover() -> gpui_kit::Hsla {
    gpui_kit::hsla(0., 0., 0.5, 0.12)
}

fn emoji_image(e: char, side: f32, cx: &mut gpui_kit::App) -> AnyElement {
    crate::emoji_picker::emoji_image(e, side, cx)
}

/// Open a post or reel shared in a chat (looked up by its media id).
fn open_shared(cx: &mut gpui_kit::App, media_id: String) {
    if media_id.is_empty() {
        return crate::shell::toast(cx, "This can't be opened in taqueria", "", 2);
    }
    let data = cx.global::<Data>().0.clone();
    cx.spawn(async move |cx| {
        let post = cx.background_executor().spawn(async move { data.media_post(&media_id) }).await;
        let _ = cx.update(|cx| match post {
            Some(p) => {
                crate::data::refresh_users(cx);
                crate::shell::open_post(cx, p);
            }
            None => crate::shell::toast(cx, "Couldn't open this post", "It may be private or removed.", 3),
        });
    })
    .detach();
}

fn big_emoji(chars: &[char], cx: &mut gpui_kit::App) -> AnyElement {
    div().flex().flex_row().gap_1().py_1().children(chars.iter().map(|c| emoji_image(*c, 44., cx))).into_any_element()
}

impl Render for MessagesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Advance every spring this view owns; frames continue only while something moves.
        let mut moving = self.send.tick() | self.emoji_p.tick() | self.note_anim.tick();
        // The note popup finished closing.
        if self.note_closing && (self.note_anim.is_settled() || self.note_anim.value() < 0.03) {
            self.note_open = None;
            self.note_reply = None;
            self.note_closing = false;
        }
        if let Some(p) = self.pane.as_mut() {
            moving |= p.appear.tick() | p.bar.tick();
            // Typing comes from Instagram (presence.rs); the row grows in and out with it.
            let typing = crate::presence::typing_in(cx, p.thread.id).is_some();
            if typing != p.typing {
                p.typing = typing;
                p.typing_h.animate_to(if typing { 1.0 } else { 0.0 });
                if typing {
                    p.rebuild_rows();
                }
            }
            // The dots wave is drawn from the clock, so keep frames coming while it shows.
            moving |= p.typing;
            p.pops.retain(|_, a| {
                let m = a.tick();
                moving |= m;
                m
            });
            if let Some((_, f)) = &mut p.flight {
                let m = f.tick();
                moving |= m;
                if !m {
                    p.flight = None;
                }
            }
            // Typing row: remeasure while its height animates; drop it once collapsed.
            if p.typing_h.tick() {
                moving = true;
                let last = p.rows.len().saturating_sub(1);
                p.list.remeasure_items(last..last + 1);
            } else if !p.typing && matches!(p.rows.last(), Some(Row::Typing)) {
                p.rebuild_rows();
            }
            if let Some((s, applied)) = &mut p.scroll {
                let last = p.rows.len().saturating_sub(1);
                if let Some(item) = p.list.bounds_for_item(last) {
                    let remaining = (item.bottom() - p.list.viewport_bounds().bottom()).as_f32();
                    let target = *applied + remaining;
                    if (target - s.target()).abs() > 0.5 {
                        s.animate_to(target);
                    }
                }
                let still = s.tick();
                p.list.scroll_by(px(s.value() - *applied));
                *applied = s.value();
                if still {
                    moving = true;
                } else {
                    p.scroll = None;
                    p.list.set_follow_mode(gpui_kit::FollowMode::Tail);
                }
            }
            moving |= p.pick.tick() | p.pill.tick() | p.down.tick();
            // Jump-down affordances: the pill while unread, else a circle once scrolled up over a screen.
            let last = p.rows.len().saturating_sub(1);
            let vp = p.list.viewport_bounds();
            // Distance left to the end: the last row's bounds when it's laid out, else the list's own
            // offset (an unknown position used to count as "far", so scrolling down at the very
            // bottom flashed the jump-down circle).
            let gap = p.list.bounds_for_item(last).map(|b| (b.bottom() - vp.bottom()).as_f32());
            let remaining = gap.unwrap_or_else(|| (p.list.max_offset_for_scrollbar().y + p.list.scroll_px_offset_for_scrollbar().y).as_f32());
            let at_bottom = p.list.is_following_tail() || remaining <= 2.;
            if at_bottom || p.loading {
                p.unread = 0;
            }
            // Not while a send scrolls down: the new row isn't measured yet, which reads as "far".
            let far = !at_bottom && !p.loading && p.scroll.is_none() && remaining > vp.size.height.as_f32();
            let (pill, down) = (if p.unread > 0 { 1.0 } else { 0.0 }, if far && p.unread == 0 { 1.0 } else { 0.0 });
            if p.pill.target() != pill {
                p.pill.animate_to(pill);
                moving = true;
            }
            if p.down.target() != down {
                // Gone the moment you're at the bottom; only showing up animates.
                if down == 0.0 {
                    p.down.snap(0.0);
                } else {
                    p.down.animate_to(down);
                }
                moving = true;
            }
            if p.hovered.is_some() && p.bar.is_settled() && p.bar.value() == 0.0 {
                p.hovered = None;
            }
            if p.picker.is_some() && p.pick.is_settled() && p.pick.value() == 0.0 {
                p.picker = None;
            }
        }
        if let Some((_, f)) = &mut self.leaving {
            moving |= f.tick();
            if f.is_settled() {
                self.leaving = None;
            }
        }
        motion::drive(window, moving);

        let t = theme(cx).clone();
        let inbox_list = self.inbox.clone();
        let inbox: AnyElement = match &self.threads {
            None => div()
                .flex()
                .flex_col()
                .children((0..8).map(|_| {
                    div()
                        .h(px(ROW_H))
                        .px_4()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(skeleton(cx).size(px(56.)).rounded(radius::FULL))
                        .child(div().flex().flex_col().gap_2().child(skeleton(cx).h(px(12.)).w(px(140.))).child(skeleton(cx).h(px(10.)).w(px(200.))))
                }))
                .into_any_element(),
            Some(_) if !self.inbox_filter.is_empty() => {
                let hits = self.inbox_hits(cx);
                // Searching covers every chat: keep loading pages while there are more.
                self.load_older(cx);
                let more = self.inbox_next.is_some();
                let rows: Vec<AnyElement> = hits.into_iter().map(|ix| div().h(px(ROW_H)).child(self.render_inbox_row(ix, window, cx)).into_any_element()).collect();
                let empty = rows.is_empty();
                div()
                    .id("inbox-hits")
                    .size_full()
                    .overflow_y_scroll()
                    .children(rows)
                    .when(empty, |d| {
                        d.child(
                            div()
                                .py(px(32.))
                                .flex()
                                .justify_center()
                                .type_style(Type::Callout)
                                .text_color(t.text_secondary)
                                .child(if more { "Looking through older chats…" } else { "No chats match." }),
                        )
                    })
                    .into_any_element()
            }
            Some(_) => div()
                .relative()
                .size_full()
                .child(list(inbox_list.clone(), cx.processor(|this, ix, window, cx| this.render_inbox_row(ix, window, cx))).size_full())
                .child(gpui_kit::base::Scrollbar::vertical(&inbox_list))
                .into_any_element(),
        };

        let pane: AnyElement = if self.pane.is_some() {
            let appear = self.pane.as_ref().map_or(1.0, |p| p.appear.value());
            let leaving = self.leaving.as_ref().map(|(_, f)| f.value());
            let incoming = self.render_pane(false, window, cx);
            let outgoing = leaving.map(|v| (v, self.render_pane(true, window, cx)));
            let thread = div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        // Outgoing drifts up and fades; incoming rises from +8 px (focus pull).
                        .children(outgoing.map(|(v, el)| div().id("leaving-pane").absolute().size_full().top(px(-(1.0 - v) * 12.)).opacity(v).child(el)))
                        .child(div().absolute().size_full().top(px((1.0 - appear) * 8.)).opacity(appear).child(incoming)),
                )
                .child(self.composer(window, cx))
                .into_any_element();
            let details = self.details_shown(window).then(|| self.details_view(window, cx));
            div().flex_1().min_w_0().h_full().flex().flex_row().child(thread).children(details).into_any_element()
        } else {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    div()
                        .size(px(96.))
                        .mb_3()
                        .rounded(radius::FULL)
                        .border_2()
                        .border_color(t.text)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(ui::icon("send", 44., t.text)),
                )
                .child(div().type_style(Type::Title2).font_weight(FontWeight::BOLD).text_color(t.text).child("Your messages"))
                .child(div().type_style(Type::Callout).text_color(t.text_secondary).child("Send a message to start a chat."))
                .child(
                    ui::Pressable::new("send-message")
                        .radius(radius::MD)
                        .fill(t.accent_fill)
                        .mt_3()
                        .px_4()
                        .h(px(32.))
                        .flex()
                        .items_center()
                        .on_click(cx.listener(|this, _, w, cx| this.open_new_message(w, cx)))
                        .child(div().type_style(Type::CalloutStrong).text_color(t.on_accent_fill).child("Send message")),
                )
                .into_any_element()
        };
        let inbox_col: Vec<AnyElement> = if self.requests {
            vec![self.requests_view(window, cx).into_any_element()]
        } else {
            vec![self.inbox_header(window, cx).into_any_element(), div().flex_1().min_h_0().child(inbox).into_any_element()]
        };
        let new_msg = self.new_msg.is_some().then(|| self.new_message_view(window, cx));
        let note_popup = self.note_popup(window, cx);
        let forward = self.forward_view(window, cx);

        let max_w = (ui::zoom::viewport(window).width - crate::shell::SIDEBAR_W - CHAT_MIN_W).max(INBOX_MIN_W);
        let inbox_w = self.inbox_w.clamp(INBOX_MIN_W, max_w);
        let zoom = ui::zoom::zoom();
        div()
            .size_full()
            .relative()
            .flex()
            .flex_row()
            .when(self.split_drag.is_some(), |d| d.cursor_col_resize())
            .when(crate::call::resizing(cx), |d| d.cursor_row_resize())
            .on_mouse_move(cx.listener(move |this, e: &gpui_kit::MouseMoveEvent, _, cx| {
                // The call panel's height handle drags here too, so the drag survives leaving the panel.
                if crate::call::resizing(cx) {
                    crate::call::resize_to(e.position.y.as_f32() / zoom, e.pressed_button == Some(MouseButton::Left), cx);
                }
                if let Some((x0, w0)) = this.split_drag {
                    if e.pressed_button != Some(MouseButton::Left) {
                        this.split_drag = None;
                        crate::settings::save_inbox_w(this.inbox_w);
                    } else {
                        this.inbox_w = (w0 + e.position.x.as_f32() / zoom - x0).clamp(INBOX_MIN_W, max_w);
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    crate::call::resize_to(0., false, cx);
                    if this.split_drag.take().is_some() {
                        crate::settings::save_inbox_w(this.inbox_w);
                        cx.notify();
                    }
                }),
            )
            .child(
                div()
                    .w(px(inbox_w))
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .border_r_1()
                    .border_color(t.border_subtle)
                    .bg(t.surface1)
                    .children(inbox_col),
            )
            .child(pane)
            // Splitter: a 6 px grab strip over the list's right border; double-click resets.
            .child(
                div()
                    .id("inbox-split")
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(inbox_w - 3.))
                    .w(px(6.))
                    .cursor_col_resize()
                    .hover(|s| s.bg(t.border))
                    .when(self.split_drag.is_some(), |d| d.bg(t.border_strong))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &gpui_kit::MouseDownEvent, _, cx| {
                            this.split_drag = Some((e.position.x.as_f32() / zoom, inbox_w));
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .on_click(cx.listener(|this, e: &ClickEvent, _, cx| {
                        if e.click_count() == 2 {
                            this.inbox_w = INBOX_W;
                            crate::settings::save_inbox_w(INBOX_W);
                            cx.notify();
                        }
                    })),
            )
            .children(new_msg)
            .children(note_popup)
            .children(forward)
            .capture_key_down(cx.listener(Self::on_key))
            // While files are dragged over an open chat: say where they'll go.
            .when(self.pane.is_some(), |d| {
                let name = self.pane.as_ref().map(|p| thread_name(cx, &p.thread)).unwrap_or_default();
                d.child(
                    div()
                        .id("drop-zone")
                        .absolute()
                        .inset_0()
                        .opacity(0.)
                        .drag_over::<gpui_kit::ExternalPaths>(|s, _, _, _| s.opacity(1.))
                        .on_drop(cx.listener(|this, paths: &gpui_kit::ExternalPaths, _, cx| {
                            if this.pane.is_some() {
                                this.attach_paths(paths.paths().to_vec(), cx);
                            }
                        }))
                        .p(px(16.))
                        .child(
                            div()
                                .size_full()
                                .rounded(radius::XL)
                                .border_2()
                                .border_dashed()
                                .border_color(t.accent)
                                .bg(t.bg_app.opacity(0.85))
                                .flex()
                                .flex_col()
                                .items_center()
                                .justify_center()
                                .gap_2()
                                .child(ui::icon("image", 36., t.accent))
                                .child(div().type_style(Type::Headline).text_color(t.text).child(format!("Drop to send to {name}"))),
                        ),
                )
            })
            // Drop photos / videos anywhere on Messages to attach them to the open chat.
            .on_drop(cx.listener(|this, paths: &gpui_kit::ExternalPaths, _, cx| {
                if this.pane.is_some() {
                    this.attach_paths(paths.paths().to_vec(), cx);
                }
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: u64, mine: bool, text: &str) -> Message {
        Message { id, thread: 1, from_me: mine, sender: if mine { 0 } else { 1 }, sent_at: 0, body: MessageBody::Text(text.into()), reactions: vec![], reactors: vec![], nickname: None, reply: None, reply_id: None, quote: None }
    }

    #[test]
    fn only_newly_arrived_incoming_messages_notify() {
        let t = |id: u64, last_at: i64, unread: bool, preview: &str| Thread { id, user: 0, members: vec![0], title: None, last_from_me: preview.starts_with("You: "), seen_at: None, preview: preview.into(), last_at, unread, message_count: 0, muted: false, active_ago: None, unread_count: 0, note: None, note_audio: None, pinned: false, icon: None, read_at: None, nicknames: Vec::new() };
        let old = vec![t(1, 10, true, "hey"), t(2, 10, false, "ok"), t(3, 10, false, "x")];
        let new = vec![t(1, 10, true, "hey"), t(2, 20, true, "new!"), t(3, 20, false, "You: mine"), t(4, 5, true, "first")];
        let ids: Vec<u64> = new_incoming(&old, &new).iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![2, 4]);
    }

    #[test]
    fn merge_keeps_unconfirmed_local_bubbles_only() {
        let local = vec![msg(1, false, "hi"), msg(u64::MAX, true, "sent"), msg(u64::MAX - 1, true, "pending")];
        let server = vec![msg(1, false, "hi"), msg(2, true, "sent ")];
        let ids: Vec<u64> = merge_pending(&local, server).iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![1, 2, u64::MAX - 1]);
    }
}

/// Re-encode any image the `image` crate can read (bitmap, TIFF…) as PNG.
fn to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?;
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}
