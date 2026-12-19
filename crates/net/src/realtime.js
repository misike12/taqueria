// Injected into the hidden realtime page (instagram.com/direct/inbox/). Instagram's own code opens
// its own chat socket (wss://edge-chat.instagram.com/chat); this notices traffic on it and tells
// Lumen "something happened", throttled. Typing and activity status come from Instagram's own
// clients on this page, and your typing goes out through Instagram's own function. Nothing here
// touches the socket itself.
(() => {
  if (window.__lumenRt) return;
  window.__lumenRt = true;
  const post = (m) => {
    try {
      window.chrome.webview.postMessage(m);
    } catch {}
  };
  const GAP = 800;
  let last = 0;
  let timer = null;
  const ping = () => {
    const now = Date.now();
    if (now - last >= GAP) {
      last = now;
      post({ type: "rt" });
    } else if (!timer) {
      timer = setTimeout(() => {
        timer = null;
        last = Date.now();
        post({ type: "rt" });
      }, GAP - (now - last));
    }
  };
  const Native = window.WebSocket;
  // Chat sockets that are open right now; Lumen hears "rt-open" when the first one connects and
  // "rt-closed" when the last one goes away (reconnects can overlap).
  let open = 0;
  function Hooked(url, protocols) {
    const ws = protocols === undefined ? new Native(url) : new Native(url, protocols);
    const u = String(url);
    // Any of Instagram's / Meta's sockets: chat isn't guaranteed to stay on edge-chat alone.
    if (!u.includes("edge-chat") && /(instagram\.com|facebook\.com|fbcdn\.net)/.test(u)) {
      ws.addEventListener("message", (e) => {
        const d = e.data;
        if ((d ? (d.byteLength ?? d.size ?? d.length ?? 0) : 0) > 8) ping();
      });
    }
    if (u.includes("edge-chat")) {
      let counted = false;
      ws.addEventListener("open", () => {
        counted = true;
        if (open++ === 0) post({ type: "rt-open" });
      });
      ws.addEventListener("message", (e) => {
        const d = e.data;
        const n = d ? (d.byteLength ?? d.size ?? d.length ?? 0) : 0;
        // Keepalives and acks are a few bytes; anything bigger may be a message, reaction or seen.
        if (n > 8) ping();
      });
      ws.addEventListener("close", () => {
        if (!counted) return;
        counted = false;
        if (--open === 0) post({ type: "rt-closed" });
      });
    }
    return ws;
  }
  Hooked.prototype = Native.prototype;
  Object.assign(Hooked, { CONNECTING: 0, OPEN: 1, CLOSING: 2, CLOSED: 3 });
  window.WebSocket = Hooked;

  // Instagram's own inbox page writes the unread count into the title ("(2) Inbox • Direct") as soon
  // as a message lands, whatever carried it: a second signal the socket hook can't miss. Attached once
  // the document exists (this script runs before it does), and after the socket hook so a failure here
  // can't take that down.
  const watchTitle = () => {
    try {
      let last = document.title;
      new MutationObserver(() => {
        if (document.title !== last) {
          last = document.title;
          ping();
        }
      }).observe(document.head || document.documentElement, { subtree: true, childList: true, characterData: true });
    } catch {}
  };
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", watchTitle);
  else watchTitle();

  // Incoming calls: Instagram's ring dialog (buttons "Join Call" / "Decline Call", phase-0 capture).
  // taqueria shows its own ring card and answers through these buttons.
  const normalized = (value) => String(value || "").toLowerCase().replace(/\s+/g, " ").trim();
  const anyButton = (wants, elements = document.querySelectorAll("[aria-label]")) => {
    for (const e of elements) if (wants.has(normalized(e.getAttribute("aria-label")))) return e;
    return null;
  };
  const button = (label) => anyButton(new Set([normalized(label)]));
  const joinLabels = new Set(["Join Call", "Join"].map(normalized));
  const ongoingLabels = new Set(["Return to call", "Switch to call", "Take over call", "Transfer call", ...joinLabels].map(normalized));
  let ringing = false;
  let ongoingKey = "";
  setInterval(() => {
    const callButtons = document.querySelectorAll("[aria-label]");
    const join = anyButton(joinLabels, callButtons);
    const dialog = join && join.closest('[role="dialog"],[role="alertdialog"]');
    const incoming = !!dialog || normalized(join && join.getAttribute("aria-label")) === "join call";
    if (incoming && !ringing) {
      ringing = true;
      const caller = ((dialog || join.parentElement)?.innerText || "").split("\n").map((l) => l.trim()).find((l) => l) || "";
      // The dialog says what kind of call it is ("…video call…" / "…audio call…").
      const video = /video/i.test((dialog || join.parentElement)?.innerText || "");
      post({ type: "call", ringing: caller.slice(0, 80), video });
    } else if (!incoming && ringing) {
      ringing = false;
      post({ type: "call", ringEnded: true });
    }
    let key = "";
    if (!incoming) {
      const ongoing = anyButton(ongoingLabels, callButtons);
      if (ongoing) {
        const anchor = document.querySelector('a[href*="/call/"],[href*="/call/"]');
        const href = anchor && (anchor.getAttribute("href") || anchor.href);
        if (href) {
          try {
            const u = new URL(href, location.href);
            const thread = u.searchParams.get("ig_thread_id");
            if (thread && /^\d+$/.test(thread)) {
              const video = u.searchParams.get("has_video") === "true" || /video/i.test(normalized(ongoing.getAttribute("aria-label")));
              key = `${thread}:${video}`;
              if (key !== ongoingKey) post({ type: "call", ongoing: true, thread, video });
            }
          } catch {}
        }
      }
    }
    ongoingKey = key;
  }, 500);
  window.__lumenAnswer = (yes) => {
    const b = button(yes ? "Join Call" : "Decline Call");
    // The label sits on an <svg>; a bubbling click reaches Instagram's handler on its button.
    if (b) (b.closest('[role="button"],button') || b).dispatchEvent(new MouseEvent("click", { bubbles: true }));
  };
  // Typing and activity status. Instagram's modules load after this script, so keep trying until
  // each one is there; each hook installs once.
  const req = (m) => window.require(m);
  let typingHooked = false;
  let presenceHooked = false;
  const hookTyping = () => {
    // Instagram parses every typing event here (`{activityStatus 1|0, senderIgId, threadIgId}`).
    const T = req("IGDTypingIndicatorTransformer");
    const parse = T.transformIGDTypingPayload;
    T.transformIGDTypingPayload = (e) => {
      const r = parse(e);
      try {
        if (r && r.threadIgId != null && r.senderIgId != null) post({ type: "typing", thread: String(r.threadIgId), sender: String(r.senderIgId), on: r.activityStatus === 1 });
      } catch {}
      return r;
    };
    typingHooked = true;
  };
  const hookPresence = () => {
    const P = req("IGDDesktopPresenceUnifiedClientSingleton").IGDDesktopPresenceUnifiedClientSingleton;
    let t = null;
    // Status 2 is Instagram's PresenceStatus.Active. Batched: the map can change many times a second.
    const send = () => {
      clearTimeout(t);
      t = setTimeout(() => {
        const people = [...P.getPresenceMap()].map(([id, v]) => [String(id), !!v && v.presenceStatus === 2, Math.floor(Number(v && v.lastActiveTimeSeconds) || 0)]);
        post({ type: "presence", people });
      }, 500);
    };
    P.registerListener(send);
    send();
    presenceHooked = true;
  };
  const hooks = setInterval(() => {
    if (typeof window.require !== "function") return;
    try {
      if (!typingHooked) hookTyping();
    } catch {}
    try {
      if (!presenceHooked) hookPresence();
    } catch {}
    if (typingHooked && presenceHooked) clearInterval(hooks);
  }, 2000);
  // Instagram's composer calls this with the thread fbid; it only ever does it in 1:1 chats.
  window.__lumenTyping = (thread, on) => {
    try {
      req("IGDMAPISendTypingIndicator")(thread, on);
    } catch {}
  };

  // Joining opens the call in a new tab: hand its URL to taqueria's hidden call webview instead.
  const nativeOpen = window.open;
  window.open = function (url, ...rest) {
    let callUrl = String(url);
    try { callUrl = new URL(callUrl, location.href).href; } catch {}
    if (/\/call(?:\/|\?)/.test(callUrl)) {
      let thread = "";
      try { thread = new URL(callUrl).searchParams.get("ig_thread_id") || ""; } catch {}
      post({ type: "call", open: callUrl, ...(thread ? { ongoing: true, thread, video: callUrl.includes("has_video=true") } : {}) });
      return window;
    }
    return nativeOpen.call(window, url, ...rest);
  };
})();
