//! Voice calls. Instagram's own call page runs hidden
//! in the net crate and does the media; this keeps the call's state and draws taqueria's call UI:
//! the incoming ring card, the panel above an open chat, and the compact strip elsewhere.

use std::{
    sync::{Arc, Mutex},
    task::Waker,
    time::{Duration, Instant},
};

use gpui_kit::{AnyElement, App, Global, InteractiveElement as _, IntoElement, ParentElement, RenderImage, StatefulInteractiveElement as _, Styled, StyledImage as _, Task, Window, div, img, prelude::FluentBuilder};
use mock::Thread;
use net::CallEvent;
use ui::{IconButton, Pressable, Type, TypeExt as _, icon, px, radius, theme};

use crate::{
    data::{Data, user},
    widgets::user_avatar,
};

/// Unanswered outgoing calls give up after this, like Instagram.
const RING_TIMEOUT: Duration = Duration::from_secs(45);
/// Sicnorp's colour (the third ring button and the "Sicnorped" strip).
fn sicnorp_color() -> gpui_kit::Hsla {
    gpui_kit::rgb(0x4c1fe0).into()
}

/// "Call ended" stays on screen this long before the UI goes away.
const ENDED_FOR: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Phase {
    #[default]
    Idle,
    /// Someone is calling you.
    Incoming,
    /// Instagram reports a call already active in this chat on another device.
    Ongoing,
    /// "Sicnorped": you stopped the ring without answering. Instagram still rings them; you can
    /// still Join or Decline until they give up.
    Ignored,
    /// You're calling; the other side is ringing.
    Outgoing,
    Connecting,
    Connected,
    Ended,
}

#[derive(Default)]
pub struct Call {
    pub phase: Phase,
    /// Your chat for this call when known (calls you start; incoming ones only carry a name).
    pub thread: Option<u64>,
    /// The other person, for their avatar.
    pub user: Option<u64>,
    pub name: String,
    pub muted: bool,
    pub deafened: bool,
    pub me_speaking: bool,
    /// Your camera can be turned on in this call (video calls) / is on.
    pub camera_available: bool,
    pub camera_on: bool,
    /// Everyone else in the call (one in a 1:1), and your self view's newest frame.
    peers: Vec<Peer>,
    /// A group call. A 1:1 call's other side can arrive as several streams (audio and video
    /// apart), which are all the same person, so they're shown as one.
    group: bool,
    frame_me: Option<Arc<RenderImage>>,
    /// Your self-view frame is being decoded (newer ones are dropped meanwhile).
    me_decoding: bool,
    /// The incoming call is a video call (Instagram's ring dialog says so).
    pub incoming_video: bool,
    /// An active call found on another device, for the matching taqueria chat.
    pub ongoing_thread: Option<u64>,
    pub ongoing_video: bool,
    /// Panel layout: the focused tile (0 you, 1 them), hide tiles without video, and the panel's
    /// height (dragged by its bottom edge; drag = (pointer y, height) at mouse-down).
    focus: Option<usize>,
    hide_nonvideo: bool,
    panel_h: f32,
    drag: Option<(f32, f32)>,
    /// Frames shown per side since `shown_since` (frame-rate diagnostics, logged every 3 s).
    shown: [u32; 2],
    /// Every frame decoded this call, as a clock for `Peer::frame_at`.
    frames: u64,
    shown_since: Option<Instant>,
    since: Option<Instant>,
    toasts: Option<net::toast::Toasts>,
    /// The "calling…" tone while the other side rings; dropping it stops it.
    ringback: Option<net::media::Player>,
    /// Mics, cameras and speakers the call page can use: (kind, id, label).
    devices: Vec<(String, String, String)>,
    /// Your screen is going out in place of your camera.
    pub sharing: bool,
    /// The call is in the pop-out (set before its window exists, which draws before
    /// `open_window` returns), and that window, to close it.
    popped: bool,
    popout: Option<gpui_kit::AnyWindowHandle>,
    _tick: Option<Task<()>>,
}
impl Global for Call {}

/// Someone else in the call, by their media stream id.
#[derive(Default)]
struct Peer {
    id: String,
    /// As Instagram's call page labels them (empty until it does).
    name: String,
    /// Their taqueria user, when the name matches someone in the chat.
    user: Option<u64>,
    video: bool,
    speaking: bool,
    frame: Option<Arc<RenderImage>>,
    /// When `frame` last changed (a counter): in a 1:1 the live stream wins over a stale one.
    frame_at: u64,
    decoding: bool,
}

impl Call {
    fn peer(&mut self, id: &str) -> &mut Peer {
        let i = self.peers.iter().position(|p| p.id == id).unwrap_or_else(|| {
            self.peers.push(Peer { id: id.to_owned(), ..Default::default() });
            self.peers.len() - 1
        });
        &mut self.peers[i]
    }

    fn any_speaking(&self) -> bool {
        self.peers.iter().any(|p| p.speaking)
    }

    fn any_video(&self) -> bool {
        self.peers.iter().any(|p| p.video)
    }

    /// Who a peer is and what to call them: in a 1:1 it's the person you called.
    fn who(&self, p: &Peer) -> (Option<u64>, String) {
        let one = !self.group || self.peers.len() <= 1;
        // 1:1: always the person you called (the page text near a tile can be the call's title).
        if one {
            return (self.user, self.name.clone());
        }
        let name = if p.name.is_empty() { "Participant".into() } else { p.name.clone() };
        (p.user, name)
    }
}

enum Msg {
    Net(CallEvent),
    /// Join / Decline from the Windows notification.
    Toast(bool),
    /// Sicnorp from the Windows notification.
    Ignore,
    /// Ctrl+Shift+M / D or push-to-talk, from anywhere (a game included).
    Hotkey(net::hotkey::Hotkey),
}

/// Events arrive on the WebView2 and toast threads; the app drains them on its own.
static QUEUE: Mutex<(Vec<Msg>, Option<Waker>)> = Mutex::new((Vec::new(), None));

fn enqueue(m: Msg) {
    let mut q = QUEUE.lock().unwrap();
    q.0.push(m);
    if let Some(w) = q.1.take() {
        w.wake();
    }
}

/// From the net callback (any thread).
pub fn push(e: CallEvent) {
    enqueue(Msg::Net(e));
}

pub fn init(cx: &mut App) {
    let toasts = Some(net::toast::Toasts::start(|a| {
        match a {
            net::toast::Action::Call { join } => enqueue(Msg::Toast(join)),
            net::toast::Action::CallIgnore => enqueue(Msg::Ignore),
            _ => {}
        }
    }));
    cx.set_global(Call { toasts, ..Default::default() });
    net::hotkey::PTT_KEY.store(crate::settings::ptt_key(), std::sync::atomic::Ordering::Relaxed);
    *net::CALL_DEVICES.lock().unwrap() = crate::settings::call_devices().to_string();
    net::hotkey::start(|h| enqueue(Msg::Hotkey(h)));
    cx.spawn(async move |cx| {
        loop {
            let batch = std::future::poll_fn(|c| {
                let mut q = QUEUE.lock().unwrap();
                if q.0.is_empty() {
                    q.1 = Some(c.waker().clone());
                    std::task::Poll::Pending
                } else {
                    std::task::Poll::Ready(std::mem::take(&mut q.0))
                }
            })
            .await;
            cx.update(|cx| {
                for m in batch {
                    match m {
                        Msg::Net(e) => apply(e, cx),
                        Msg::Toast(join) => answer(cx, join),
                        Msg::Ignore => ignore(cx),
                        Msg::Hotkey(h) => hotkey(h, cx),
                    }
                }
                cx.refresh_windows();
            });
        }
    })
    .detach();
}

fn apply(e: CallEvent, cx: &mut App) {
    let ongoing_thread = match &e {
        CallEvent::Ongoing { thread_fbid, .. } if cx.global::<Call>().phase == Phase::Idle => cx.global::<Data>().0.thread_for_fbid(thread_fbid),
        _ => None,
    };
    let c = cx.global_mut::<Call>();
    match e {
        CallEvent::Ongoing { video, .. } => {
            if let Some(thread) = ongoing_thread {
                c.phase = Phase::Ongoing;
                c.ongoing_thread = Some(thread);
                c.ongoing_video = video;
                c.thread = Some(thread);
                c.group = false;
                c.name = if video { "Ongoing video call" } else { "Ongoing call" }.into();
            }
        }
        CallEvent::Ringing { caller, video } if c.phase == Phase::Idle => {
            c.phase = Phase::Incoming;
            c.name = caller;
            c.incoming_video = video;
            if let Some(t) = &c.toasts {
                t.show_call(&c.name, video);
            }
            // Instagram's dialog only names the caller: find them (display name or username) and your chat.
            let name = cx.global::<Call>().name.to_lowercase();
            let who = cx.global::<crate::data::Users>().0.iter().find(|u| u.id != 0 && (u.name.to_lowercase() == name || u.username.to_lowercase() == name)).map(|u| u.id);
            let thread = who.and_then(|u| cx.global::<Data>().0.thread_for_user(u));
            let c = cx.global_mut::<Call>();
            (c.user, c.thread) = (who, thread);
            // A ring from someone we matched is your 1:1 with them; otherwise assume a group.
            c.group = thread.is_none();
            // Like Discord: an incoming call brings taqueria up, even from minimized or the tray.
            net::tray::show_main_window();
            crate::shell::bring_to_front(cx);
        }
        CallEvent::Ringing { .. } => {}
        CallEvent::RingEnded => {
            if let Some(t) = &c.toasts {
                t.hide_call();
            }
            // Rang out or the caller hung up (Instagram adds the "Missed call" card itself).
            if matches!(c.phase, Phase::Incoming | Phase::Ignored) {
                *c = Call { toasts: c.toasts.take(), ..Default::default() };
            }
        }
        CallEvent::State(s) => match s.as_str() {
            "connecting" if matches!(c.phase, Phase::Outgoing | Phase::Incoming) => c.phase = if c.thread.is_some() { Phase::Outgoing } else { Phase::Connecting },
            "connected" if c.phase != Phase::Connected => {
                c.phase = Phase::Connected;
                c.ringback = None;
                c.since = Some(Instant::now());
                start_tick(cx);
            }
            "failed" | "ended" => end(cx),
            _ => {}
        },
        CallEvent::Muted(m) => c.muted = m,
        CallEvent::Speaking { me, peers } => {
            c.me_speaking = me;
            for id in &peers {
                c.peer(id);
            }
            for p in &mut c.peers {
                p.speaking = peers.contains(&p.id);
            }
        }
        CallEvent::Peers(list) => {
            let gone: Vec<Arc<RenderImage>> = c.peers.iter_mut().filter(|p| !list.iter().any(|(id, _)| *id == p.id)).filter_map(|p| p.frame.take()).collect();
            c.peers.retain(|p| list.iter().any(|(id, _)| *id == p.id));
            // Names to people in the chat: display name or username, as Instagram shows either.
            let members: Vec<(u64, String, String)> = cx.global::<crate::data::Users>().0.iter().filter(|u| u.id != 0).map(|u| (u.id, u.name.to_lowercase(), u.username.to_lowercase())).collect();
            let c = cx.global_mut::<Call>();
            for (id, name) in list {
                let n = name.to_lowercase();
                let p = c.peer(&id);
                if !name.is_empty() && p.name != name {
                    p.user = members.iter().find(|(_, a, b)| *a == n || *b == n).map(|m| m.0);
                    p.name = name;
                }
            }
            for f in gone {
                cx.drop_image(f, None);
            }
        }
        CallEvent::Camera { available, on } => (c.camera_available, c.camera_on) = (available, on),
        CallEvent::Video { peer, on } => {
            let p = c.peer(&peer);
            p.video = on;
            if !on && let Some(old) = p.frame.take() {
                cx.drop_image(old, None);
            }
        }
        CallEvent::Frame { me, peer, jpeg } => decode_frame(me, peer, jpeg, cx),
        CallEvent::Devices(list) => c.devices = list,
        CallEvent::Sharing { on, error } => {
            c.sharing = on;
            // Edge's own "is sharing your screen" bar shows up a moment after: hide it once it does.
            if on {
                cx.spawn(async |cx| {
                    for _ in 0..30 {
                        cx.background_executor().timer(Duration::from_millis(100)).await;
                        if net::tray::hide_share_bar() {
                            break;
                        }
                    }
                })
                .detach();
            }
            if let Some(e) = error {
                crate::shell::toast(cx, "Couldn't share your screen", e, 3);
            }
        }
    }
}

/// Decode a call video frame off the UI thread and swap it in. Runs outside render, so dropping the
/// previous frame reaches every window's atlas (no leak).
fn decode_frame(me: bool, peer: String, jpeg: Vec<u8>, cx: &mut App) {
    let i = me as usize;
    let c = cx.global_mut::<Call>();
    if c.phase == Phase::Idle {
        return;
    }
    let busy = if me { &mut c.me_decoding } else { &mut c.peer(&peer).decoding };
    if *busy {
        return;
    }
    *busy = true;
    cx.spawn(async move |cx| {
        let img = cx
            .background_executor()
            .spawn(async move { image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).ok().map(|i| ui::assets::rgba_to_render_image(i.into_rgba8())) })
            .await;
        cx.update(|cx| {
            let c = cx.global_mut::<Call>();
            if me {
                c.me_decoding = false;
            } else if let Some(p) = c.peers.iter_mut().find(|p| p.id == peer) {
                p.decoding = false;
            }
            let live = c.phase != Phase::Idle && (me || c.peers.iter().any(|p| p.id == peer && p.video));
            let Some(img) = img.filter(|_| live) else { return };
            c.shown[i] += 1;
            let since = *c.shown_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(3) {
                let s = since.elapsed().as_secs_f32();
                eprintln!("[call] shown fps  me {:.1}  them {:.1}", c.shown[1] as f32 / s, c.shown[0] as f32 / s);
                (c.shown, c.shown_since) = ([0, 0], Some(Instant::now()));
            }
            c.frames += 1;
            let tick = c.frames;
            let slot = if me {
                &mut c.frame_me
            } else {
                let p = c.peer(&peer);
                p.frame_at = tick;
                &mut p.frame
            };
            if let Some(old) = slot.replace(img) {
                cx.drop_image(old, None);
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Free a finished call's frames (outside render).
fn drop_frames(cx: &mut App) {
    let c = cx.global_mut::<Call>();
    let frames: Vec<_> = c.peers.iter_mut().filter_map(|p| p.frame.take()).chain(c.frame_me.take()).collect();
    for f in frames {
        cx.drop_image(f, None);
    }
}

pub fn toggle_camera(cx: &mut App) {
    let on = !cx.global::<Call>().camera_on;
    cx.global::<Data>().0.clone().call_cmd(if on { "camera-on" } else { "camera-off" });
}

const PANEL_H: f32 = 300.;

pub fn resizing(cx: &App) -> bool {
    cx.try_global::<Call>().is_some_and(|c| c.drag.is_some())
}

/// Drag the panel's bottom edge (`y` logical px). `held: false` ends the drag.
pub fn resize_to(y: f32, held: bool, cx: &mut App) {
    if cx.try_global::<Call>().is_none() {
        return;
    }
    let c = cx.global_mut::<Call>();
    match c.drag {
        Some((y0, h0)) if held => c.panel_h = (h0 + y - y0).clamp(200., 640.),
        Some(_) => c.drag = None,
        None => return,
    }
    cx.refresh_windows();
}

fn toggle_focus(cx: &mut App, i: usize) {
    let c = cx.global_mut::<Call>();
    c.focus = if c.focus == Some(i) { None } else { Some(i) };
    cx.refresh_windows();
}

/// Back to the call's chat, with its full panel (the strip's maximize button).
pub fn open(cx: &mut App) {
    if let Some(id) = cx.global::<Call>().thread {
        crate::shell::open_thread(cx, id);
    }
}

/// Pick the call's mic, camera or speaker; ✓ marks the one in use (saved for the next call too).
fn devices_menu(at: gpui_kit::Point<gpui_kit::Pixels>, cx: &mut App) {
    let saved = crate::settings::call_devices();
    let mut items = Vec::new();
    for (kind, which, title) in [("audioinput", "mic", "Microphone"), ("videoinput", "cam", "Camera"), ("audiooutput", "speaker", "Speaker")] {
        let list: Vec<_> = cx.global::<Call>().devices.iter().filter(|d| d.0 == kind).cloned().collect();
        if list.is_empty() {
            continue;
        }
        let current = saved[which].as_str().unwrap_or("default").to_owned();
        items.push(crate::ctxmenu::header(title));
        for (i, (_, id, label)) in list.into_iter().enumerate() {
            // Windows' default is listed as "Default - <device>"; say "Default (<device>)".
            let label = label.strip_prefix("Default - ").map_or(label.clone(), |d| format!("Default ({d})"));
            let on = id == current || (current == "default" && i == 0);
            items.push(
                crate::ctxmenu::item(label, move |cx| {
                    crate::settings::set_call_device(which, &id);
                    cx.global::<Data>().0.clone().call_cmd(&format!("device:{kind}:{id}"));
                })
                .checked(on),
            );
        }
    }
    crate::shell::context_menu(cx, at, items);
}

/// The call in its own small always-on-top window (bottom right), to keep beside a game.
pub fn pop_out(cx: &mut App) {
    if cx.global::<Call>().popped {
        return;
    }
    cx.global_mut::<Call>().popped = true;
    let size = gpui_kit::size(px(480.), px(340.));
    let origin = cx.primary_display().map(|d| {
        let b = d.bounds();
        gpui_kit::point(b.origin.x + b.size.width - size.width - px(24.), b.origin.y + b.size.height - size.height - px(72.))
    });
    let options = gpui_kit::WindowOptions {
        window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds::new(origin.unwrap_or_default(), size))),
        kind: gpui_kit::WindowKind::PopUp,
        // No title bar at all: a reserved one sat over our own drag bar.
        titlebar: None,
        ..Default::default()
    };
    let opened = cx.open_window(options, |window, cx| {
        // Closed by Alt+F4: the call goes back into the app.
        window.on_window_should_close(cx, |_, cx| {
            let c = cx.global_mut::<Call>();
            (c.popped, c.popout) = (false, None);
            cx.refresh_windows();
            true
        });
        gpui_kit::AppContext::new(cx, |_| Popout)
    });
    match opened {
        Ok(w) => cx.global_mut::<Call>().popout = Some(w.into()),
        Err(e) => {
            eprintln!("[call] pop out: {e}");
            cx.global_mut::<Call>().popped = false;
        }
    }
    cx.refresh_windows();
}

/// Close the pop-out; the call shows in the app again.
pub fn pop_in(cx: &mut App) {
    cx.global_mut::<Call>().popped = false;
    if let Some(w) = cx.global_mut::<Call>().popout.take() {
        let _ = w.update(cx, |_, window, _| window.remove_window());
    }
    cx.refresh_windows();
}

/// The call is popped out and this isn't the pop-out drawing: show it there only.
fn elsewhere(c: &Call, in_popout: bool) -> bool {
    c.popped && !in_popout
}

struct Popout;

impl gpui_kit::Render for Popout {
    fn render(&mut self, window: &mut Window, cx: &mut gpui_kit::Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let w = f32::from(ui::zoom::viewport(window).width);
        let c = cx.global::<Call>();
        let (name, thread) = (c.name.clone(), c.thread);
        let body = match thread {
            Some(id) => panel(id, w, true, window, cx),
            None => strip(true, window, cx),
        };
        div()
            .size_full()
            .bg(t.bg_app)
            .border_1()
            .border_color(t.border_subtle)
            .flex()
            .flex_col()
            .child(
                // Drag bar: the window has no frame of its own.
                div()
                    .id("popout-bar")
                    .h(px(32.))
                    .px_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(div().flex_1().h_full().flex().items_center().window_control_area(gpui_kit::WindowControlArea::Drag).type_style(Type::Caption).text_color(t.text_secondary).child(name))
                    .child(IconButton::new("popout-back", "maximize-2").side(14.).tooltip("Back to taqueria").on_click(|_, window, cx| {
                        // Close this window itself, whether or not its handle was recorded.
                        pop_in(cx);
                        window.remove_window();
                        net::tray::show_main_window();
                        open(cx);
                    })),
            )
            .child(div().flex_1().min_h_0().flex().items_center().justify_center().children(body))
    }
}

fn hotkey(h: net::hotkey::Hotkey, cx: &mut App) {
    let c = cx.global::<Call>();
    if c.phase != Phase::Connected {
        return;
    }
    match h {
        net::hotkey::Hotkey::Mute => toggle_mute(cx),
        net::hotkey::Hotkey::Deafen => toggle_deafen(cx),
        // Deafened stays muted whatever the key does.
        net::hotkey::Hotkey::Talk(down) if !c.deafened && c.muted == down => toggle_mute(cx),
        net::hotkey::Hotkey::Talk(_) => {}
    }
}

/// Redraw once a second for the call timer. Also arms the in-game hotkeys; with push-to-talk on,
/// you start muted until you hold the key.
fn start_tick(cx: &mut App) {
    net::hotkey::set_active(true);
    let c = cx.global::<Call>();
    if net::hotkey::PTT_KEY.load(std::sync::atomic::Ordering::Relaxed) != 0 && !c.muted {
        toggle_mute(cx);
    }
    let task = cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let on = cx.update(|cx| {
                cx.refresh_windows();
                cx.global::<Call>().phase == Phase::Connected
            });
            if !on {
                net::hotkey::set_active(false);
                break;
            }
        }
    });
    cx.global_mut::<Call>()._tick = Some(task);
}

/// The call is over: show "Call ended", close the call page (frees its memory), then go idle.
fn end(cx: &mut App) {
    if matches!(cx.global::<Call>().phase, Phase::Idle | Phase::Ended) {
        return;
    }
    let c = cx.global_mut::<Call>();
    c.phase = Phase::Ended;
    c.ringback = None;
    net::hotkey::set_active(false);
    pop_in(cx);
    let data = cx.global::<Data>().0.clone();
    cx.spawn(async move |cx| {
        cx.background_executor().timer(ENDED_FOR).await;
        data.call_close();
        cx.update(|cx| {
            drop_frames(cx);
            let c = cx.global_mut::<Call>();
            if c.phase == Phase::Ended {
                *c = Call { toasts: c.toasts.take(), ..Default::default() };
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

pub fn is_active(cx: &App) -> bool {
    cx.try_global::<Call>().is_some_and(|c| c.phase != Phase::Idle)
}

/// Call this chat (voice). Rings the other side.
pub fn start(cx: &mut App, thread: &Thread) {
    if is_active(cx) {
        return crate::shell::toast(cx, "You're already in a call", "Hang up first.", 2);
    }
    // A call's start-up (Instagram's call page, camera) is the biggest memory jump: make room first.
    crate::budget::trim(cx, "call starting");
    let data = cx.global::<Data>().0.clone();
    if let Err(e) = data.call_start(thread, false) {
        return crate::shell::toast(cx, "Couldn't start the call", e, 3);
    }
    let name = thread.title.clone().unwrap_or_else(|| user(cx, thread.user).username.to_string());
    let c = cx.global_mut::<Call>();
    const RINGBACK: &[u8] = include_bytes!("../../../assets/sounds/ringback.aac");
    let ringback = net::media::Player::bundled("ringback.aac", RINGBACK, true).map_err(|e| eprintln!("[call] ringback: {e}")).ok();
    *c = Call { phase: Phase::Outgoing, thread: Some(thread.id), user: Some(thread.user), name, group: thread.members.len() > 1, toasts: c.toasts.take(), ringback, ..Default::default() };
    let id = thread.id;
    cx.spawn(async move |cx| {
        cx.background_executor().timer(RING_TIMEOUT).await;
        cx.update(|cx| {
            let c = cx.global::<Call>();
            if c.thread == Some(id) && c.phase == Phase::Outgoing {
                hang_up(cx);
                crate::shell::toast(cx, "No answer", "", 2);
            }
        });
    })
    .detach();
    cx.refresh_windows();
}

/// Join a call Instagram reports as already active on another device.
pub fn join(cx: &mut App, thread: &Thread) {
    if cx.global::<Call>().ongoing_thread != Some(thread.id) {
        return;
    }
    crate::budget::trim(cx, "call starting");
    let data = cx.global::<Data>().0.clone();
    if let Err(e) = data.call_start(thread, cx.global::<Call>().ongoing_video) {
        return crate::shell::toast(cx, "Couldn't join the call", e, 3);
    }
    let c = cx.global_mut::<Call>();
    c.phase = Phase::Connecting;
    c.ongoing_thread = None;
    cx.refresh_windows();
}

/// Sicnorp: stop ringing here, answer nothing. Instagram's ring dialog stays open on its side, so
/// the caller keeps ringing and Join / Decline still work from the strip.
pub fn ignore(cx: &mut App) {
    let c = cx.global_mut::<Call>();
    if c.phase != Phase::Incoming {
        return;
    }
    c.phase = Phase::Ignored;
    if let Some(t) = &c.toasts {
        t.hide_call();
    }
    cx.refresh_windows();
}

/// Join or decline the incoming call (ring card, Windows notification, or the Sicnorped strip).
pub fn answer(cx: &mut App, join: bool) {
    if !matches!(cx.global::<Call>().phase, Phase::Incoming | Phase::Ignored) {
        return;
    }
    if let Some(t) = &cx.global::<Call>().toasts {
        t.hide_call();
    }
    if join {
        crate::budget::trim(cx, "call starting");
    }
    cx.global::<Data>().0.clone().call_answer(join);
    let c = cx.global_mut::<Call>();
    if join {
        c.phase = Phase::Connecting;
    } else {
        *c = Call { toasts: c.toasts.take(), ..Default::default() };
    }
    cx.refresh_windows();
}

pub fn hang_up(cx: &mut App) {
    cx.global::<Data>().0.clone().call_cmd("end");
    end(cx);
    cx.refresh_windows();
}

pub fn toggle_mute(cx: &mut App) {
    let c = cx.global_mut::<Call>();
    c.muted = !c.muted;
    let cmd = if c.muted { "mute" } else { "unmute" };
    cx.global::<Data>().0.clone().call_cmd(cmd);
    cx.refresh_windows();
}

/// Deafen silences the call and mutes your mic, like Discord.
pub fn toggle_deafen(cx: &mut App) {
    let c = cx.global_mut::<Call>();
    c.deafened = !c.deafened;
    let on = c.deafened;
    if on {
        c.muted = true;
    }
    cx.global::<Data>().0.clone().call_cmd(if on { "deafen" } else { "undeafen" });
    cx.refresh_windows();
}

fn status(c: &Call) -> String {
    match c.phase {
        Phase::Incoming if c.incoming_video => "Incoming video call…".into(),
        Phase::Incoming => "Incoming audio call…".into(),
        Phase::Ongoing => "Call in progress on another device".into(),
        Phase::Ignored => "Still ringing".into(),
        Phase::Outgoing => "Calling…".into(),
        Phase::Connecting => "Connecting…".into(),
        Phase::Connected => {
            let s = c.since.map_or(0, |t| t.elapsed().as_secs());
            format!("{}:{:02}", s / 60, s % 60)
        }
        Phase::Ended => "Call ended".into(),
        Phase::Idle => String::new(),
    }
}

/// An avatar with Discord's green speaking ring.
fn face(id: Option<u64>, side: f32, speaking: bool, window: &mut Window, cx: &mut App) -> gpui_kit::Div {
    let t = theme(cx).clone();
    let inner = match id {
        Some(u) => {
            let u = user(cx, u).clone();
            user_avatar(&u, side, window, cx).into_any_element()
        }
        None => div().size(px(side)).rounded(radius::FULL).bg(t.surface3).flex().items_center().justify_center().child(icon("phone", side * 0.4, t.text_secondary)).into_any_element(),
    };
    div().p(px(3.)).rounded(radius::FULL).border_2().border_color(if speaking { t.success } else { gpui_kit::transparent_black() }).child(inner)
}

fn controls(cx: &App) -> gpui_kit::Div {
    let t = theme(cx).clone();
    let c = cx.global::<Call>();
    let live = !matches!(c.phase, Phase::Ended | Phase::Incoming);
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .when(live, |d| {
            d.child(
                IconButton::new("call-mute", "mic")
                    .color(if c.muted { t.danger } else { t.text })
                    .fill(t.surface3)
                    .tooltip(if c.muted { "Unmute" } else { "Mute" })
                    .on_click(|_, _, cx| toggle_mute(cx)),
            )
            .child(
                IconButton::new("call-deafen", if c.deafened { "volume-x" } else { "volume-2" })
                    .color(if c.deafened { t.danger } else { t.text })
                    .fill(t.surface3)
                    .tooltip(if c.deafened { "Undeafen" } else { "Deafen" })
                    .on_click(|_, _, cx| toggle_deafen(cx)),
            )
            // Instagram allows the camera only in video calls (a voice call can't add it on web).
            .when(c.camera_available, |d| {
                d.child(
                    IconButton::new("call-camera", if c.camera_on { "video" } else { "video-off" })
                        .color(if c.camera_on { t.text } else { t.text_secondary })
                        .fill(if c.camera_on { t.surface4 } else { t.surface3 })
                        .tooltip(if c.camera_on { "Turn off camera" } else { "Turn on camera" })
                        .on_click(|_, _, cx| toggle_camera(cx)),
                )
            })
        })
        // Screen share swaps out your camera, so like the camera it's for video calls.
        .when(live && c.camera_available, |d| {
            let on = c.sharing;
            d.child(
                IconButton::new("call-share", if on { "monitor-x" } else { "monitor-up" })
                    .color(if on { t.success } else { t.text })
                    .fill(if on { t.surface4 } else { t.surface3 })
                    .tooltip(if on { "Stop sharing your screen" } else { "Share your screen" })
                    .on_click(move |_, _, cx| cx.global::<Data>().0.clone().call_cmd(if on { "share-off" } else { "share-on" })),
            )
        })
        .when(live && !c.devices.is_empty(), |d| {
            d.child(IconButton::new("call-devices", "settings").color(t.text).fill(t.surface3).tooltip("Mic, camera and speaker").on_click(|e, _, cx| devices_menu(e.position(), cx)))
        })
        .when(live && !c.popped, |d| {
            d.child(IconButton::new("call-popout", "picture-in-picture-2").color(t.text).fill(t.surface3).tooltip("Pop out (stays on top)").on_click(|_, _, cx| pop_out(cx)))
        })
        .when(c.phase != Phase::Ended, |d| {
            d.child(IconButton::new("call-hangup", "phone").color(gpui_kit::white()).fill(t.danger).tooltip("Hang up").on_click(|_, _, cx| hang_up(cx)))
        })
}

/// Width / height of a call frame (16:9 for a tile without video).
fn aspect(frame: &Option<Arc<RenderImage>>) -> f32 {
    frame.as_ref().map_or(16. / 9., |f| {
        let s = f.size(0);
        (s.width.0 as f32 / (s.height.0 as f32).max(1.)).clamp(0.4, 2.4)
    })
}

/// One participant, Discord-style. The tile takes its video's own shape (a portrait phone camera is a
/// portrait tile, shown whole) so the picture fills it exactly and the rounded corners sit on the
/// video's real edges. No video: avatar on a tinted 16:9 tile. Green ring while speaking; name and a
/// muted badge bottom-left.
fn tile(id: gpui_kit::ElementId, who: Option<u64>, label: String, frame: Option<Arc<RenderImage>>, speaking: bool, muted: bool, h: f32, window: &mut Window, cx: &mut App) -> gpui_kit::Stateful<gpui_kit::Div> {
    let t = theme(cx).clone();
    let w = (h * aspect(&frame)).round();
    let body = match frame {
        Some(f) => img(gpui_kit::ImageSource::Render(f)).size_full().rounded(radius::LG).object_fit(gpui_kit::ObjectFit::Cover).into_any_element(),
        None => div().size_full().rounded(radius::LG).bg(t.surface3).flex().items_center().justify_center().child(face(who, (h * 0.42).round().min(80.), false, window, cx)).into_any_element(),
    };
    div()
        .id(id)
        .relative()
        .w(px(w))
        .h(px(h))
        .flex_shrink_0()
        .child(body)
        // The ring sits on top so video never covers it.
        .child(div().absolute().inset_0().rounded(radius::LG).border_2().border_color(if speaking { t.success } else { gpui_kit::transparent_black() }))
        .child(
            div()
                .absolute()
                .left(px(8.))
                .bottom(px(8.))
                .px(px(8.))
                .py(px(3.))
                .rounded(radius::MD)
                .bg(gpui_kit::hsla(0., 0., 0., 0.55))
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .when(muted, |d| d.child(icon("mic", 12., t.danger)))
                .child(div().type_style(Type::Caption).text_color(gpui_kit::white()).child(label)),
        )
}

/// The call panel above an open chat (Discord's DM call view). Nobody on camera: the two faces.
/// Any video: equal 16:9 tiles side by side; click one to focus it (big, the other a small strip
/// tile); right-click for "Show non-video participants". Drag the bottom edge to resize.
pub fn panel(thread: u64, pane_w: f32, in_popout: bool, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
    let c = cx.try_global::<Call>()?;
    if c.phase == Phase::Idle || c.thread != Some(thread) || elsewhere(c, in_popout) {
        return None;
    }
    if c.phase == Phase::Ongoing {
        let t = theme(cx).clone();
        let name = c.name.clone();
        return Some(
            div()
                .id("ongoing-call-panel")
                .w_full()
                .h(px(72.))
                .flex_shrink_0()
                .px(px(16.))
                .bg(t.surface1)
                .border_b_1()
                .border_color(t.border_subtle)
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(face(c.user, 40., false, window, cx))
                .child(div().flex_1().flex().flex_col().child(div().type_style(Type::BodyStrong).text_color(t.text).child(name)).child(div().type_style(Type::Caption).text_color(t.text_secondary).child("On another device")))
                .into_any_element(),
        );
    }
    let t = theme(cx).clone();
    let me = user(cx, 0).username.to_string();
    let line = status(c);
    let mine = c.frame_me.clone().filter(|_| c.camera_on);
    let (me_on, muted) = (c.me_speaking, c.muted);
    // Everyone else: (who, label, frame, speaking). Before anyone joins, the person you're calling.
    let others: Vec<(Option<u64>, String, Option<Arc<RenderImage>>, bool)> = if c.peers.is_empty() {
        vec![(c.user, c.name.clone(), None, false)]
    } else if !c.group {
        // 1:1: every stream is the one other person: their video if any stream has it, talking if any is.
        let frame = c.peers.iter().filter(|p| p.video && p.frame.is_some()).max_by_key(|p| p.frame_at).and_then(|p| p.frame.clone());
        vec![(c.user, c.name.clone(), frame, c.any_speaking())]
    } else {
        c.peers.iter().map(|p| {
            let (who, label) = c.who(p);
            (who, label, p.frame.clone().filter(|_| p.video), p.speaking)
        }).collect()
    };
    let ringing = c.phase == Phase::Outgoing;
    // The pop-out: the whole window under its drag bar. Else the height you dragged it to.
    let panel_h = if in_popout { f32::from(ui::zoom::viewport(window).height) - 32. } else if c.panel_h > 0. { c.panel_h } else { PANEL_H };
    let (focus, hide) = (c.focus, c.hide_nonvideo);
    // Room for tiles: the panel minus status line, controls and padding.
    let tile_h = (panel_h - 104.).max(90.);
    let avail = pane_w - 48.;
    let any_video = mine.is_some() || others.iter().any(|o| o.2.is_some());
    // Faces shrink as a group grows, so up to 8 fit the pane.
    let side = (((avail - 24. * others.len() as f32) / (others.len() + 1) as f32).min(72.)).max(40.);
    let body = if !any_video {
        let row = div().flex().flex_row().items_center().gap(px(24.)).child(face(Some(0), side, me_on, window, cx));
        others.into_iter().fold(row, |row, (who, _, _, speaking)| row.child(face(who, side, speaking, window, cx).when(ringing, |d| d.opacity(0.7)))).into_any_element()
    } else {
        // (index, who, label, frame, speaking, muted): 0 is you, then everyone else.
        let people = std::iter::once((0usize, Some(0u64), me, mine, me_on, muted)).chain(others.into_iter().enumerate().map(|(i, (who, label, frame, speaking))| (i + 1, who, label, frame, speaking, false)));
        // Focused: just that person, as large as the panel allows. Else everyone shown (minus
        // non-video tiles when hidden), one shared height so the row fits the pane.
        let shown: Vec<_> = people.into_iter().filter(|p| match focus {
            Some(f) => p.0 == f,
            None => !hide || p.3.is_some(),
        }).collect();
        let total: f32 = shown.iter().map(|p| aspect(&p.3)).sum();
        let gaps = 12. * (shown.len().max(1) - 1) as f32;
        let h = tile_h.min((avail - gaps) / total.max(0.1)).max(60.);
        let row = div().flex().flex_row().items_center().gap(px(12.));
        let row = shown.into_iter().fold(row, |row, (i, who, label, frame, speaking, muted)| {
            row.child(
                tile(gpui_kit::ElementId::NamedInteger("call-tile".into(), i as u64), who, label, frame, speaking, muted, h, window, cx)
                    .cursor_pointer()
                    .on_click(move |_, _, cx| toggle_focus(cx, i))
                    .when(i > 0 && ringing, |d| d.opacity(0.6)),
            )
        });
        row.into_any_element()
    };
    Some(
        div()
            .id("call-panel")
            .relative()
            .w_full()
            .h(px(panel_h))
            .flex_shrink_0()
            .pt(px(16.))
            .pb(px(16.))
            .bg(t.surface1)
            .border_b_1()
            .border_color(t.border_subtle)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .on_mouse_down(gpui_kit::MouseButton::Right, move |e, _, cx| {
                let label = if hide { "Show non-video participants" } else { "Hide non-video participants" };
                crate::shell::context_menu(cx, e.position, vec![crate::ctxmenu::item(label, |cx| {
                    let c = cx.global_mut::<Call>();
                    c.hide_nonvideo = !c.hide_nonvideo;
                    cx.refresh_windows();
                })]);
            })
            .child(body)
            .child(div().type_style(Type::Caption).text_color(t.text_secondary).child(line))
            .child(controls(cx))
            // Height handle along the bottom edge; double-click resets. Not in the pop-out.
            .when(!in_popout, |d| d.child(
                div()
                    .id("call-panel-resize")
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom(px(-3.))
                    .h(px(6.))
                    .cursor_row_resize()
                    .hover(|s| s.bg(t.border))
                    .on_mouse_down(gpui_kit::MouseButton::Left, move |e, _, cx| {
                        cx.stop_propagation();
                        let c = cx.global_mut::<Call>();
                        c.drag = Some((e.position.y.as_f32() / ui::zoom::zoom(), panel_h));
                        cx.refresh_windows();
                    })
                    .on_click(|e, _, cx| {
                        if e.click_count() == 2 {
                            cx.global_mut::<Call>().panel_h = 0.;
                            cx.refresh_windows();
                        }
                    }),
            ))
            .into_any_element(),
    )
}

/// Compact call strip while you're elsewhere in the app (Discord's "Voice Connected").
pub fn strip(in_popout: bool, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
    let c = cx.try_global::<Call>()?;
    if matches!(c.phase, Phase::Idle | Phase::Incoming) || elsewhere(c, in_popout) {
        return None;
    }
    let t = theme(cx).clone();
    let (them, them_on, name, line, thread) = (c.user, c.any_speaking(), c.name.clone(), status(c), c.thread);
    let ignored = c.phase == Phase::Ignored;
    let label = if ignored { "Sicnorped" } else if c.any_video() || c.camera_on { "Video connected" } else { "Voice connected" };
    // Sicnorped: still ringing on their side, so Join / Decline instead of call controls.
    let small = |id: &'static str, label: &'static str, fill: gpui_kit::Hsla, join: bool| {
        Pressable::new(id).radius(radius::MD).fill(fill).h(px(32.)).px(px(12.)).flex().items_center().justify_center().on_click(move |_, _, cx| answer(cx, join)).child(div().type_style(Type::CalloutStrong).text_color(gpui_kit::white()).child(label))
    };
    let actions = if ignored {
        div().flex().flex_row().gap_2().child(small("strip-decline", "Decline", t.danger, false)).child(small("strip-join", "Join", t.success, true)).into_any_element()
    } else {
        controls(cx).into_any_element()
    };
    Some(
        div()
            .id("call-strip")
            .occlude()
            .w(px(360.))
            .p(px(10.))
            .rounded(radius::XL)
            .bg(t.surface2)
            .shadow(t.e2())
            // Who and status on top, the controls in their own row (8 buttons don't fit beside it).
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div().flex().flex_row().items_center().gap_2().child(
                div()
                    .id("call-strip-open")
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .when_some(thread, |d, id| d.cursor_pointer().on_click(move |_, _, cx| crate::shell::open_thread(cx, id)))
                    .child(face(them, 32., them_on, window, cx))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().type_style(Type::CalloutStrong).text_color(if ignored { sicnorp_color() } else { t.success }).truncate().child(label))
                            .child(div().type_style(Type::Caption).text_color(t.text_secondary).truncate().child(format!("{name} · {line}"))),
                    ),
                )
                // Back to the call's chat with the full panel (and video).
                .when(thread.is_some() && !ignored, |d| d.child(IconButton::new("call-open", "square").color(t.text).fill(t.surface3).tooltip("Open call").on_click(|_, _, cx| open(cx)))),
            )
            .child(actions)
            .into_any_element(),
    )
}

/// Incoming call card, centred above everything while it rings.
pub fn ring_card(window: &mut Window, cx: &mut App) -> Option<AnyElement> {
    let c = cx.try_global::<Call>()?;
    if c.phase != Phase::Incoming {
        return None;
    }
    let t = theme(cx).clone();
    let (name, line) = (c.name.clone(), status(c));
    let button = |id: &'static str, label: &'static str, fill: gpui_kit::Hsla, join: bool| {
        Pressable::new(id).radius(radius::LG).fill(fill).h(px(40.)).flex_1().flex().items_center().justify_center().on_click(move |_, _, cx| answer(cx, join)).child(div().type_style(Type::BodyStrong).text_color(gpui_kit::white()).child(label))
    };
    Some(
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(t.scrim)
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(380.))
                    .p(px(24.))
                    .rounded(radius::XL)
                    .bg(t.surface2)
                    .shadow(t.e2())
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .child(face(None, 88., true, window, cx))
                    .child(div().type_style(Type::Headline).text_color(t.text).text_center().child(name))
                    .child(div().type_style(Type::Callout).text_color(t.text_secondary).child(line))
                    .child(
                        div()
                            .w_full()
                            .mt_2()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(button("call-decline", "Decline", t.danger, false))
                            // Sicnorp: stop the ring here without answering (they keep ringing).
                            .child(Pressable::new("call-sicnorp").radius(radius::LG).fill(sicnorp_color()).h(px(40.)).flex_1().flex().items_center().justify_center().on_click(|_, _, cx| ignore(cx)).child(div().type_style(Type::BodyStrong).text_color(gpui_kit::white()).child("Sicnorp")))
                            .child(button("call-join", "Join", t.success, true)),
                    ),
            )
            .into_any_element(),
    )
}
