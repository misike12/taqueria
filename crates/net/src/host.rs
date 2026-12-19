//! The WebView2 thread: an STA with its own message loop, one hidden window, one webview.
//! Every COM call happens here; the app only sends `Command`s and gets replies over channels.

use std::{cell::RefCell, collections::HashMap, path::PathBuf, result::Result, sync::mpsc::{Receiver, Sender}};

use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    Win32::{
        Foundation::{E_POINTER, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::{Com::*, LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::WindowsAndMessaging::*,
    },
    core::{Interface, PCWSTR, PWSTR, w},
};

use crate::{CallEvent, Command, Event, Response, fetch_script};

pub const BRIDGE_JS: &str = include_str!("bridge.js");
const REALTIME_JS: &str = include_str!("realtime.js");
/// Calls research probe, added to both webviews only when `LUMEN_CALL_PROBE=1`.
const PROBE_JS: &str = include_str!("call_probe.js");
/// Drives Instagram's call page in the hidden call webview.
const CALL_JS: &str = include_str!("call.js");

fn probe_on() -> bool {
    std::env::var("LUMEN_CALL_PROBE").is_ok_and(|v| v == "1")
}

/// Adds the probe script to `wv` (no-op unless probing).
unsafe fn add_probe(wv: &ICoreWebView2) {
    if probe_on() {
        let js = CoTaskMemPWSTR::from(PROBE_JS);
        let _ = unsafe { wv.AddScriptToExecuteOnDocumentCreated(*js.as_ref().as_pcwstr(), &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())))) };
    }
}
/// Instagram's own web app runs here, hidden, only so its chat socket pushes "new activity" to Lumen.
const REALTIME_URL: &str = "https://www.instagram.com/direct/inbox/";
const IDLE_URL: &str = "https://www.instagram.com/robots.txt";
const LOGIN_URL: &str = "https://www.instagram.com/accounts/login/";
const LOGIN_SIZE: (i32, i32) = (460, 720);
/// Slim profile, measured with the probe example: 6 processes / 91 MB private by default → 4 / ~71 MB.
/// GPU work and the network service run inside the browser process, one renderer, no Translate.
/// SmartScreen stays on: the login window is a real page and keeps Edge's phishing protection.
/// The realtime page is never on screen: keep its timers (socket keepalives) from being throttled.
/// `creen` auto-picks the whole screen for a call's screen share (no picker can show on a hidden
/// page): it matches "Entire screen" and "Screen 1" by substring.
/// shortcut: English screen names only, capture natively (Windows.Graphics.Capture) if other languages need it.
const BROWSER_ARGS: &str = "--js-flags=--lite-mode --disable-gpu --disable-gpu-compositing --in-process-gpu --renderer-process-limit=1 --enable-features=NetworkServiceInProcess2 --disable-features=msEdgeTranslate,IntensiveWakeUpThrottling,BackgroundVideoTrackOptimization,BackgroundVideoPauseOptimization --disable-background-timer-throttling --disable-renderer-backgrounding --autoplay-policy=no-user-gesture-required --auto-select-desktop-capture-source=creen";

type Reply = Sender<Result<Response, String>>;
type OnEvent = Box<dyn Fn(Event) + Send>;

struct Host {
    hwnd: HWND,
    env: ICoreWebView2Environment,
    /// The hidden realtime page (its own never-shown window, so it can't cover the login window).
    realtime: Option<ICoreWebView2Controller>,
    realtime_started: bool,
    /// Instagram's call page while a call is up (hidden, lean; closed on hang-up) and its window.
    call: Option<(ICoreWebView2Controller, HWND)>,
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
    on_event: OnEvent,
    /// The bridge on the idle page has reported in; requests can run.
    ready: bool,
    navigating: bool,
    logging_in: bool,
    next_id: u64,
    pending: HashMap<u64, Reply>,
    /// Requests that arrived before the idle page was ready.
    queued: Vec<(u64, String)>,
}

thread_local!(static HOST: RefCell<Option<Host>> = const { RefCell::new(None) });

pub(crate) fn wake(thread_id: u32) {
    // An unhandled thread message just breaks GetMessage so the command queue gets drained.
    unsafe {
        let _ = PostThreadMessageW(thread_id, WM_APP, WPARAM(0), LPARAM(0));
    }
}

pub(crate) fn run(profile_dir: PathBuf, rx: Receiver<Command>, id_tx: Sender<u32>, on_event: OnEvent) {
    let _ = id_tx.send(unsafe { GetCurrentThreadId() });
    let host = match unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok().map_err(|e| e.to_string()).and_then(|_| create(&profile_dir)) {
        Ok(h) => h,
        Err(e) => {
            // Dropping `rx` makes every later reply channel fail fast instead of hanging.
            on_event(Event::Failed(e));
            return;
        }
    };
    HOST.with(|h| *h.borrow_mut() = Some(Host { on_event, ..host }));
    navigate_idle();

    let mut msg = MSG::default();
    loop {
        while let Ok(cmd) = rx.try_recv() {
            if !handle(cmd) {
                return;
            }
        }
        unsafe {
            if GetMessageW(&mut msg, None, 0, 0).0 <= 0 {
                return;
            }
            if msg.message != WM_APP {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

/// Window, environment, controller, bridge script and event handlers. `on_event` is filled in by the caller.
fn create(profile_dir: &std::path::Path) -> Result<Host, String> {
    let hwnd = unsafe { create_window() }.map_err(|e| format!("window: {e}"))?;
    let _ = std::fs::create_dir_all(profile_dir);

    let options = CoreWebView2EnvironmentOptions::default();
    // LUMEN_WEBVIEW2_ARGS overrides the flags, for memory experiments without a rebuild.
    let args = std::env::var("LUMEN_WEBVIEW2_ARGS").unwrap_or_else(|_| BROWSER_ARGS.into());
    unsafe { options.set_additional_browser_arguments(args) };
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let folder = CoTaskMemPWSTR::from(profile_dir.to_string_lossy().as_ref());
    let (tx, rx) = std::sync::mpsc::channel();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), *folder.as_ref().as_pcwstr(), &options, &handler)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |code, env| {
            code?;
            tx.send(env.ok_or_else(|| windows::core::Error::from(E_POINTER))).expect("env channel");
            Ok(())
        }),
    )
    .map_err(|e| format!("environment (is the WebView2 runtime installed?): {e:?}"))?;
    let env = rx.recv().map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;

    let env_keep = env.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe { env.CreateCoreWebView2Controller(hwnd, &handler).map_err(webview2_com::Error::WindowsError) }),
        Box::new(move |code, controller| {
            code?;
            tx.send(controller.ok_or_else(|| windows::core::Error::from(E_POINTER))).expect("controller channel");
            Ok(())
        }),
    )
    .map_err(|e| format!("controller: {e:?}"))?;
    let controller = rx.recv().map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;

    unsafe {
        controller.SetIsVisible(false).map_err(|e| e.to_string())?;
        let webview = controller.CoreWebView2().map_err(|e| e.to_string())?;
        let settings = webview.Settings().map_err(|e| e.to_string())?;
        let _ = settings.SetAreDefaultContextMenusEnabled(false);
        let _ = settings.SetIsStatusBarEnabled(false);
        let _ = settings.SetIsZoomControlEnabled(false);
        let _ = settings.SetAreDevToolsEnabled(cfg!(debug_assertions));

        let script = BRIDGE_JS.to_string();
        let wv = webview.clone();
        AddScriptToExecuteOnDocumentCreatedCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| {
                let js = CoTaskMemPWSTR::from(script.as_str());
                wv.AddScriptToExecuteOnDocumentCreated(*js.as_ref().as_pcwstr(), &handler).map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(|code, _id| code),
        )
        .map_err(|e| format!("bridge script: {e:?}"))?;
        add_probe(&webview);

        let mut token = 0;
        webview
            .add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(|_, args| {
                    if let Some(args) = args {
                        // Responses are plain strings (read as-is, no JSON); control messages are objects.
                        let mut raw = PWSTR::null();
                        if args.TryGetWebMessageAsString(&mut raw).is_ok() {
                            if let Some((id, status, body)) = parse_response(CoTaskMemPWSTR::from(raw).to_string()) {
                                on_response(id, status, body);
                            }
                        } else {
                            let mut raw = PWSTR::null();
                            if args.WebMessageAsJson(&mut raw).is_ok() {
                                on_message(&CoTaskMemPWSTR::from(raw).to_string());
                            }
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(|e| e.to_string())?;
        webview
            .add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(|_, args| {
                    let ok = args.map(|a| {
                        let mut ok = windows::core::BOOL::default();
                        let _ = a.IsSuccess(&mut ok);
                        ok.as_bool()
                    });
                    with_host(|h| {
                        h.navigating = false;
                        if ok == Some(false) && !h.logging_in {
                            fail_all(h, "instagram.com could not be reached");
                        }
                    });
                    Ok(())
                })),
                &mut token,
            )
            .map_err(|e| e.to_string())?;

        Ok(Host {
            hwnd,
            env: env_keep,
            realtime: None,
            realtime_started: false,
            call: None,
            controller,
            webview,
            on_event: Box::new(|_| {}),
            ready: false,
            navigating: false,
            logging_in: false,
            next_id: 1,
            pending: HashMap::new(),
            queued: Vec::new(),
        })
    }
}

unsafe fn create_window() -> windows::core::Result<HWND> {
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("LumenWebView2Host"),
            ..Default::default()
        };
        RegisterClassW(&class);
        // Created hidden; it only ever appears for login.
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("LumenWebView2Host"),
            w!("Sign in to Instagram · taqueria"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            LOGIN_SIZE.0,
            LOGIN_SIZE.1,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            // Closing the login window cancels login; the window is only ever hidden, never destroyed.
            with_host(|h| {
                if h.logging_in {
                    h.logging_in = false;
                    hide(h);
                    (h.on_event)(Event::LoginClosed);
                    navigate_idle_on(h);
                }
            });
            LRESULT(0)
        }
        WM_SIZE => {
            with_host(fit);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Borrow the host unless it's already borrowed further up the stack (re-entrant window messages).
fn with_host(f: impl FnOnce(&mut Host)) {
    HOST.with(|h| {
        if let Ok(mut h) = h.try_borrow_mut() {
            if let Some(h) = h.as_mut() {
                f(h);
            }
        }
    });
}

/// Returns false on shutdown.
fn handle(cmd: Command) -> bool {
    let mut keep = true;
    with_host(|h| match cmd {
        Command::Request { method, path, body, headers, reply } => {
            let id = h.next_id;
            h.next_id += 1;
            h.pending.insert(id, reply);
            let script = fetch_script(id, method, &path, body.as_deref(), &headers);
            if h.ready {
                exec(h, id, &script);
            } else {
                h.queued.push((id, script));
                if !h.navigating && !h.logging_in {
                    navigate_idle_on(h);
                }
            }
        }
        Command::ShowLogin => show_login(h),
        Command::CallOpen { url, start } => open_call(h, url, start),
        Command::CallCmd(cmd) => {
            if let Some((c, _)) = &h.call {
                run_js(c, &format!("window.__lumenCall&&window.__lumenCall.cmd({})", serde_json::Value::from(cmd)));
            }
        }
        Command::CallClose => close_call(h),
        Command::Typing { thread, on } => {
            // Digits only (checked in `Net::typing`), so it can sit in the script as a string.
            if let Some(c) = &h.realtime {
                run_js(c, &format!("window.__lumenTyping&&window.__lumenTyping(\"{thread}\",{on})"));
            }
        }
        Command::CallAnswer(join) => {
            if let Some(c) = &h.realtime {
                run_js(c, &format!("window.__lumenAnswer&&window.__lumenAnswer({join})"));
            }
        }
        Command::DebugOpen(url) => {
            h.ready = false;
            // LUMEN_PROBE_LEAN=1: hidden, low memory target, no images/fonts/CSS (what a call webview would use).
            let lean = std::env::var("LUMEN_PROBE_LEAN").is_ok_and(|v| v == "1");
            slim(h, lean);
            unsafe {
                if lean {
                    for ctx in [COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET] {
                        let _ = h.webview.AddWebResourceRequestedFilter(w!("*"), ctx);
                    }
                    let env = h.env.clone();
                    let mut blk = 0;
                    let _ = h.webview.add_WebResourceRequested(
                        &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                            if let (Some(a), Ok(r)) = (args, env.CreateWebResourceResponse(None::<&IStream>, 403, w!("Blocked"), w!(""))) {
                                let _ = a.SetResponse(&r);
                            }
                            Ok(())
                        })),
                        &mut blk,
                    );
                } else {
                    let _ = SetWindowPos(h.hwnd, None, 80, 80, 1100, 800, SWP_NOZORDER);
                    let _ = ShowWindow(h.hwnd, SW_SHOWNORMAL);
                    let _ = h.controller.SetIsVisible(true);
                }
            }
            fit(h);
            navigate(h, &url);
        }
        Command::Shutdown => {
            fail_all(h, "shutting down");
            close_call(h);
            unsafe {
                if let Some(rt) = h.realtime.take() {
                    let _ = rt.Close();
                }
                let _ = h.controller.Close();
                PostQuitMessage(0);
            }
            keep = false;
        }
    });
    keep
}

/// A bridge response, `"R <id> <status>\n" + body`, split without copying the body.
fn parse_response(mut msg: String) -> Option<(u64, u16, String)> {
    let nl = msg.find('\n')?;
    let mut head = msg[..nl].strip_prefix("R ")?.split(' ');
    let id = head.next()?.parse().ok()?;
    let status = head.next()?.parse().ok()?;
    if head.next().is_some() {
        return None;
    }
    msg.drain(..=nl);
    Some((id, status, msg))
}

fn on_response(id: u64, status: u16, body: String) {
    with_host(|h| {
        if let Some(reply) = h.pending.remove(&id) {
            let _ = reply.send(Ok(Response { status, body }));
        }
    });
}

fn on_message(json: &str) {
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(json) else { return };
    let user = msg["user"].as_str().map(str::to_owned);
    with_host(|h| match msg["type"].as_str() {
        Some("probe") => (h.on_event)(Event::Probe(msg["text"].as_str().unwrap_or_default().to_owned())),
        Some("ready") if !h.logging_in => {
            h.ready = true;
            slim(h, true);
            for (id, script) in std::mem::take(&mut h.queued) {
                exec(h, id, &script);
            }
            if user.is_some() {
                start_realtime(h);
            }
            (h.on_event)(Event::Ready { user_id: user });
        }
        Some("session") if h.logging_in => {
            h.logging_in = false;
            hide(h);
            navigate_idle_on(h);
            (h.on_event)(Event::LoggedIn { user_id: user.unwrap_or_default() });
        }
        _ => {}
    });
}

/// Open the hidden realtime page once a session exists. Non-blocking: the controller arrives later
/// on this thread's message loop (a blocking wait here would drop bridge replies meanwhile).
/// A `{type:"call", …}` message from call.js or realtime.js.
fn call_event(v: &serde_json::Value) -> Option<CallEvent> {
    if let Some(caller) = v["ringing"].as_str() {
        return Some(CallEvent::Ringing { caller: caller.to_owned(), video: v["video"].as_bool() == Some(true) });
    }
    if v["ongoing"].as_bool() == Some(true) {
        if let Some(thread_fbid) = v["thread"].as_str().filter(|s| s.bytes().all(|b| b.is_ascii_digit()) && !s.is_empty()) {
            return Some(CallEvent::Ongoing { thread_fbid: thread_fbid.to_owned(), video: v["video"].as_bool() == Some(true) });
        }
    }
    // Frame-rate diagnostics from call.js (per second: frames from the track, frames sent, ms per JPEG).
    if v["fps"].is_object() {
        let f = &v["fps"];
        eprintln!("[call] page fps  me got {} sent {} ({} ms, {})  them got {} sent {} ({} ms, {})", f["me"]["got"], f["me"]["sent"], f["me"]["ms"], f["me"]["size"], f["them"]["got"], f["them"]["sent"], f["them"]["ms"], f["them"]["size"]);
        return None;
    }
    if v["ringEnded"].as_bool() == Some(true) {
        return Some(CallEvent::RingEnded);
    }
    if let Some(s) = v["state"].as_str() {
        return Some(CallEvent::State(s.to_owned()));
    }
    if let Some(m) = v["muted"].as_bool() {
        return Some(CallEvent::Muted(m));
    }
    let peer = || v["peer"].as_str().unwrap_or_default().to_owned();
    if let Some(f) = v["frame"].as_str() {
        return crate::base64_decode(f).map(|jpeg| CallEvent::Frame { me: v["me"].as_bool() == Some(true), peer: peer(), jpeg });
    }
    if let Some(on) = v["video"].as_bool() {
        return Some(CallEvent::Video { peer: peer(), on });
    }
    if let Some(list) = v["devices"].as_array() {
        let s = |d: &serde_json::Value, k: &str| d[k].as_str().unwrap_or_default().to_owned();
        return Some(CallEvent::Devices(list.iter().map(|d| (s(d, "kind"), s(d, "id"), s(d, "label"))).collect()));
    }
    if let Some(on) = v["sharing"].as_bool() {
        return Some(CallEvent::Sharing { on, error: v["shareError"].as_str().map(str::to_owned) });
    }
    if let Some(list) = v["peers"].as_array() {
        return Some(CallEvent::Peers(list.iter().filter_map(|p| Some((p["id"].as_str()?.to_owned(), p["name"].as_str().unwrap_or_default().to_owned()))).collect()));
    }
    let c = &v["camera"];
    if c.is_object() {
        return Some(CallEvent::Camera { available: c["available"].as_bool() == Some(true), on: c["on"].as_bool() == Some(true) });
    }
    let s = &v["speaking"];
    s.is_object().then(|| CallEvent::Speaking { me: s["me"].as_bool() == Some(true), peers: s["peers"].as_array().into_iter().flatten().filter_map(|p| p.as_str().map(str::to_owned)).collect() })
}

fn run_js(c: &ICoreWebView2Controller, js: &str) {
    let js = CoTaskMemPWSTR::from(js);
    unsafe {
        if let Ok(wv) = c.CoreWebView2() {
            let _ = wv.ExecuteScript(*js.as_ref().as_pcwstr(), &ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(()))));
        }
    }
}

/// Instagram's call page in its own never-shown window: hidden, lean (no images/fonts/CSS, low
/// memory target), mic and camera allowed for instagram.com only. One call at a time.
fn open_call(h: &mut Host, url: String, start: bool) {
    close_call(h);
    let hwnd = match unsafe { create_window() } {
        Ok(w) => w,
        Err(e) => return eprintln!("[net] call window: {e}"),
    };
    let env = h.env.clone();
    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |code, controller| {
        let Some(c) = controller.filter(|_| code.is_ok()) else {
            eprintln!("[net] call: no controller ({code:?})");
            return Ok(());
        };
        if let Err(e) = unsafe { setup_call(&c, &env, &url, start) } {
            eprintln!("[net] call: {e}");
        }
        with_host(|h| h.call = Some((c, hwnd)));
        Ok(())
    }));
    if let Err(e) = unsafe { h.env.CreateCoreWebView2Controller(hwnd, &handler) } {
        eprintln!("[net] call: {e}");
    }
}

fn close_call(h: &mut Host) {
    if let Some((c, hwnd)) = h.call.take() {
        unsafe {
            let _ = c.Close();
            let _ = DestroyWindow(hwnd);
        }
    }
}

unsafe fn setup_call(c: &ICoreWebView2Controller, env: &ICoreWebView2Environment, url: &str, start: bool) -> windows::core::Result<()> {
    unsafe {
        c.SetIsVisible(false)?;
        let wv = c.CoreWebView2()?;
        if let Ok(w19) = wv.cast::<ICoreWebView2_19>() {
            let _ = w19.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
        }
        // Never painted: refuse what only matters on screen (phase 0: 247 MB → 119 MB). Media is WebRTC, not affected.
        for ctx in [COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET] {
            wv.AddWebResourceRequestedFilter(w!("*"), ctx)?;
        }
        let env = env.clone();
        let mut token = 0;
        wv.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                if let (Some(a), Ok(r)) = (args, env.CreateWebResourceResponse(None::<&IStream>, 403, w!("Blocked"), w!(""))) {
                    let _ = a.SetResponse(&r);
                }
                Ok(())
            })),
            &mut token,
        )?;
        wv.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                let Some(a) = args else { return Ok(()) };
                let mut uri = PWSTR::null();
                let _ = a.Uri(&mut uri);
                let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                let _ = a.PermissionKind(&mut kind);
                let ours = CoTaskMemPWSTR::from(uri).to_string().starts_with("https://www.instagram.com/");
                let media = kind == COREWEBVIEW2_PERMISSION_KIND_MICROPHONE || kind == COREWEBVIEW2_PERMISSION_KIND_CAMERA;
                let _ = a.SetState(if ours && media { COREWEBVIEW2_PERMISSION_STATE_ALLOW } else { COREWEBVIEW2_PERMISSION_STATE_DENY });
                Ok(())
            })),
            &mut token,
        )?;
        wv.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(|_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut raw = PWSTR::null();
                if args.WebMessageAsJson(&mut raw).is_ok() {
                    let v: serde_json::Value = serde_json::from_str(&CoTaskMemPWSTR::from(raw).to_string()).unwrap_or_default();
                    if v["type"] == "call"
                        && let Some(e) = call_event(&v)
                    {
                        with_host(|h| (h.on_event)(Event::Call(e)));
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        // First load only rings; a reload of the same call page must not ring again.
        let flag = if start { "if(!sessionStorage.getItem('lumen-started')){sessionStorage.setItem('lumen-started','1');window.__lumenStart=true}" } else { "" };
        // Saved devices go in before Instagram asks for the mic and camera.
        let devices = crate::CALL_DEVICES.lock().unwrap().clone();
        let devices = if devices.is_empty() { String::new() } else { format!("window.__lumenDevices={devices};") };
        let script = format!("{flag}\n{devices}\n{CALL_JS}");
        let nav = wv.clone();
        let url = url.to_owned();
        let js = CoTaskMemPWSTR::from(script.as_str());
        wv.AddScriptToExecuteOnDocumentCreated(
            *js.as_ref().as_pcwstr(),
            &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |_, _| {
                let url = CoTaskMemPWSTR::from(url.as_str());
                let _ = nav.Navigate(*url.as_ref().as_pcwstr());
                Ok(())
            })),
        )?;
        Ok(())
    }
}

fn start_realtime(h: &mut Host) {
    if std::mem::replace(&mut h.realtime_started, true) {
        return;
    }
    let hwnd = match unsafe { create_window() } {
        Ok(w) => w,
        Err(e) => return eprintln!("[net] realtime window: {e}"),
    };
    let env = h.env.clone();
    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |code, controller| {
        let Some(c) = controller.filter(|_| code.is_ok()) else {
            eprintln!("[net] realtime: no controller ({code:?})");
            return Ok(());
        };
        if let Err(e) = unsafe { setup_realtime(&c, &env) } {
            eprintln!("[net] realtime: {e}");
        }
        with_host(|h| h.realtime = Some(c));
        Ok(())
    }));
    if let Err(e) = unsafe { h.env.CreateCoreWebView2Controller(hwnd, &handler) } {
        eprintln!("[net] realtime: {e}");
    }
}

unsafe fn setup_realtime(c: &ICoreWebView2Controller, env: &ICoreWebView2Environment) -> windows::core::Result<()> {
    unsafe {
        // Hidden: Chromium paints nothing and drops its tiles. The socket keeps running (timer
        // throttling is off in BROWSER_ARGS).
        c.SetIsVisible(false)?;
        let wv = c.CoreWebView2()?;
        if let Ok(w19) = wv.cast::<ICoreWebView2_19>() {
            let _ = w19.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
        }
        // Nobody sees this page: images, video, fonts and CSS are refused before they download.
        for ctx in [COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET] {
            wv.AddWebResourceRequestedFilter(w!("*"), ctx)?;
        }
        let env = env.clone();
        let mut blk = 0;
        wv.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                if let (Some(a), Ok(r)) = (args, env.CreateWebResourceResponse(None::<&IStream>, 403, w!("Blocked"), w!(""))) {
                    let _ = a.SetResponse(&r);
                }
                Ok(())
            })),
            &mut blk,
        )?;
        let settings = wv.Settings()?;
        let _ = settings.SetAreDefaultContextMenusEnabled(false);
        let _ = settings.SetAreDevToolsEnabled(cfg!(debug_assertions));
        // No sounds and no web notifications from Instagram's page: Lumen shows its own.
        if let Ok(w8) = wv.cast::<ICoreWebView2_8>() {
            let _ = w8.SetIsMuted(true);
        }
        let mut token = 0;
        wv.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(a) = args {
                    let _ = a.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY);
                }
                Ok(())
            })),
            &mut token,
        )?;
        wv.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(|_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut raw = PWSTR::null();
                if args.WebMessageAsJson(&mut raw).is_ok() {
                    let json = CoTaskMemPWSTR::from(raw).to_string();
                    let kind = serde_json::from_str::<serde_json::Value>(&json).ok().and_then(|v| v["type"].as_str().map(str::to_owned));
                    match kind.as_deref() {
                        Some("rt") => with_host(|h| (h.on_event)(Event::Realtime)),
                        Some("call") => {
                            let v: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
                            eprintln!("[net] call from inbox page: {}", if v["ringing"].is_string() { "ringing" } else if v["ringEnded"].is_boolean() { "ring ended" } else { "open" });
                            // Joining from the ring dialog: open its call page in our hidden call webview.
                            if let Some(url) = v["open"].as_str().filter(|u| u.contains("/call/") || u.contains("/call?")) {
                                let url = url.to_owned();
                                if let Some(thread) = v["thread"].as_str().filter(|s| s.bytes().all(|b| b.is_ascii_digit()) && !s.is_empty()) {
                                    with_host(|h| (h.on_event)(Event::Call(CallEvent::Ongoing {
                                        thread_fbid: thread.to_owned(),
                                        video: v["video"].as_bool() == Some(true),
                                    })));
                                }
                                with_host(|h| open_call(h, url, true));
                            } else if let Some(e) = call_event(&v) {
                                with_host(|h| (h.on_event)(Event::Call(e)));
                            }
                        }
                        Some("probe") => {
                            let text = serde_json::from_str::<serde_json::Value>(&json).ok().and_then(|v| v["text"].as_str().map(str::to_owned)).unwrap_or_default();
                            with_host(|h| (h.on_event)(Event::Probe(format!("[inbox] {text}"))));
                        }
                        Some("typing") => {
                            let v: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
                            let (thread, sender) = (v["thread"].as_str().unwrap_or_default(), v["sender"].as_str().unwrap_or_default());
                            if !thread.is_empty() && !sender.is_empty() {
                                let on = v["on"].as_bool().unwrap_or(false);
                                with_host(|h| (h.on_event)(Event::Typing { thread: thread.to_owned(), sender: sender.to_owned(), on }));
                            }
                        }
                        Some("presence") => {
                            let v: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
                            let people = v["people"].as_array().into_iter().flatten().filter_map(|p| Some((p[0].as_str()?.to_owned(), p[1].as_bool().unwrap_or(false), p[2].as_i64().unwrap_or(0)))).collect();
                            with_host(|h| (h.on_event)(Event::Presence(people)));
                        }
                        Some("rt-open") => {
                            eprintln!("[net] realtime socket open");
                            crate::watch::set_socket(true);
                        }
                        Some("rt-closed") => {
                            eprintln!("[net] realtime socket closed");
                            crate::watch::set_socket(false);
                        }
                        _ => {}
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        add_probe(&wv);
        // Navigate once the hook is registered, so it's in place before Instagram's code runs.
        let nav = wv.clone();
        let js = CoTaskMemPWSTR::from(REALTIME_JS);
        wv.AddScriptToExecuteOnDocumentCreated(
            *js.as_ref().as_pcwstr(),
            &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |_, _| {
                let url = CoTaskMemPWSTR::from(REALTIME_URL);
                let _ = nav.Navigate(*url.as_ref().as_pcwstr());
                Ok(())
            })),
        )?;
        Ok(())
    }
}

fn exec(h: &mut Host, id: u64, script: &str) {
    let js = CoTaskMemPWSTR::from(script);
    let handler = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
    if let Err(e) = unsafe { h.webview.ExecuteScript(*js.as_ref().as_pcwstr(), &handler) } {
        if let Some(reply) = h.pending.remove(&id) {
            let _ = reply.send(Err(format!("ExecuteScript: {e}")));
        }
    }
}

fn fail_all(h: &mut Host, why: &str) {
    h.ready = false;
    h.queued.clear();
    for (_, reply) in h.pending.drain() {
        let _ = reply.send(Err(why.to_owned()));
    }
}

fn navigate_idle() {
    with_host(navigate_idle_on);
}

fn navigate_idle_on(h: &mut Host) {
    h.ready = false;
    navigate(h, IDLE_URL);
}

fn navigate(h: &mut Host, url: &str) {
    h.navigating = true;
    let url = CoTaskMemPWSTR::from(url);
    unsafe {
        let _ = h.webview.Navigate(*url.as_ref().as_pcwstr());
    }
}

fn show_login(h: &mut Host) {
    h.logging_in = true;
    h.ready = false;
    slim(h, false);
    unsafe {
        let (w, hgt) = LOGIN_SIZE;
        let x = (GetSystemMetrics(SM_CXSCREEN) - w) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - hgt) / 2;
        let _ = SetWindowPos(h.hwnd, None, x, y, w, hgt, SWP_NOZORDER);
        let _ = ShowWindow(h.hwnd, SW_SHOWNORMAL);
        let _ = h.controller.SetIsVisible(true);
    }
    fit(h);
    navigate(h, LOGIN_URL);
    (h.on_event)(Event::LoginShown);
}

fn hide(h: &mut Host) {
    unsafe {
        let _ = h.controller.SetIsVisible(false);
        let _ = ShowWindow(h.hwnd, SW_HIDE);
    }
}

fn fit(h: &mut Host) {
    let mut r = RECT::default();
    unsafe {
        if GetClientRect(h.hwnd, &mut r).is_ok() {
            let _ = h.controller.SetBounds(r);
        }
    }
}

/// Ask WebView2 to keep its working set low while nothing is on screen (WebView2 1.0.2210+).
fn slim(h: &mut Host, low: bool) {
    if let Ok(wv) = h.webview.cast::<ICoreWebView2_19>() {
        let level = if low { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW } else { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL };
        unsafe {
            let _ = wv.SetMemoryUsageTargetLevel(level);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_response;

    #[test]
    fn bridge_responses_split_once() {
        let body = "{\"a\":\"line\\nbreak\"}\nsecond line";
        assert_eq!(parse_response(format!("R 7 200\n{body}")), Some((7, 200, body.to_owned())));
        assert_eq!(parse_response("R 3 0\nTypeError: Failed to fetch".into()), Some((3, 0, "TypeError: Failed to fetch".into())));
        assert_eq!(parse_response("R 9 204\n".into()), Some((9, 204, String::new())));
        for bad in ["R 7 200", "X 7 200\n{}", "R x 200\n{}", "R 7\n{}", "R 7 200 1\n{}", "{\"type\":\"ready\"}"] {
            assert_eq!(parse_response(bad.into()), None, "{bad:?}");
        }
    }
}
