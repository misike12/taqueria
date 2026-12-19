// Phase-0 calls probe (only injected when LUMEN_CALL_PROBE=1). Logs what Instagram's call page and
// inbox do around calls: media requests, peer connections, call-ish buttons/dialogs, <video> sizes,
// and call-ish words on the chat socket. Never logs message text or names: only labels and tokens.
(() => {
  if (window.__lumenProbe) return;
  window.__lumenProbe = 1;
  const post = (text) => {
    try {
      window.chrome.webview.postMessage({ type: "probe", text: String(text).slice(0, 400) });
    } catch (_) {}
  };
  const signalFields = /call|rtc|voip|ring|zenon|handoff|transfer|conference|participant|device/i;
  const signalTerms = new Set(["rtc", "call", "ring", "zenon", "voip", "handoff", "transfer", "conference", "participant", "device", "active", "ongoing", "connected", "answered", "joined", "ringing"]);
  const safeSignalWords = (text) => {
    const parts = String(text).match(/[A-Z]+(?=[A-Z][a-z]|\b)|[A-Z]?[a-z]+|\d+/g) || [];
    return [...new Set(parts.filter((part) => signalTerms.has(part.toLowerCase())))];
  };
  const reportedSignals = new Set();
  let signalReports = 0;
  const reportSignal = (key, text) => {
    if (signalReports >= 100 || reportedSignals.has(key)) return;
    reportedSignals.add(key);
    signalReports++;
    post(text);
  };
  const safeEndpoint = (url) => {
    try {
      const u = new URL(String(url), location.href);
      if (!/(^|\.)instagram\.com$/.test(u.hostname)) {
        return /(^|\.)facebook\.com$|(^|\.)fbcdn\.net$/.test(u.hostname) ? `${u.hostname}/<non-api>` : "";
      }
      const path = u.pathname
        .replace(/\/direct\/t\/[^/]+/g, "/direct/t/:thread")
        .replace(/\/\d{5,}(?=\/|$)/g, "/:id");
      return `${u.hostname}${path}`;
    } catch {
      return "";
    }
  };
  const operationName = (url, body) => {
    const sources = [];
    try {
      sources.push(new URL(String(url), location.href).searchParams);
    } catch {}
    if (typeof body === "string" || body instanceof URLSearchParams) {
      try {
        sources.push(new URLSearchParams(String(body)));
      } catch {}
    }
    for (const params of sources) {
      for (const key of ["fb_api_req_friendly_name", "operationName", "queryName", "query_name"]) {
        const value = params.get(key);
        if (value && /^[\w.-]{1,100}$/.test(value)) return value;
      }
    }
    if (typeof body === "string") {
      try {
        const value = JSON.parse(body);
        const name = value && (value.operationName || value.queryName);
        if (typeof name === "string" && /^[\w.-]{1,100}$/.test(name)) return name;
      } catch {}
    }
    return "";
  };
  const inspectSignalData = (source, raw) => {
    if (typeof raw !== "string" || raw.length > 1_000_000) return;
    let data;
    try {
      data = JSON.parse(raw);
    } catch {
      const words = safeSignalWords(raw).slice(0, 12);
      if (words.length) reportSignal(`${source}:${words.join("|")}`, `${source} tokens ${words.join(" ")}`);
      return;
    }

    const fields = new Set();
    const states = new Set();
    let visited = 0;
    const walk = (value, inSignalField = false, depth = 0) => {
      if (++visited > 3000 || depth > 16 || value == null) return;
      if (Array.isArray(value)) {
        for (const item of value) walk(item, inSignalField, depth + 1);
        return;
      }
      if (typeof value !== "object") return;
      for (const [key, child] of Object.entries(value)) {
        const relevant = inSignalField || signalFields.test(key);
        if (signalFields.test(key)) fields.add(key);
        if (relevant && typeof child === "string" && /^(active|ongoing|connected|answered|joined|ringing|transferring|idle|none|true|false)$/i.test(child)) {
          states.add(child.toLowerCase());
        } else if (relevant && typeof child === "boolean") {
          states.add(`${key}=${child}`);
        }
        walk(child, relevant, depth + 1);
      }
    };
    walk(data);
    if (fields.size || states.size) {
      const summary = [...fields].slice(0, 20).join(",") || "-";
      const status = [...states].slice(0, 12).join(",") || "-";
      reportSignal(`${source}:${summary}:${status}`, `${source} fields ${summary}; states ${status}`);
    }
  };
  post(`page ${safeEndpoint(location.href) || location.host}`);

  const md = navigator.mediaDevices;
  if (md && md.getUserMedia) {
    const gum = md.getUserMedia.bind(md);
    md.getUserMedia = async (c) => {
      post(`getUserMedia ${JSON.stringify(c)}`);
      try {
        const s = await gum(c);
        post(`getUserMedia ok: ${s.getTracks().map((t) => t.kind).join(",")}`);
        return s;
      } catch (e) {
        post(`getUserMedia failed: ${e.name}`);
        throw e;
      }
    };
  }

  const PC = window.RTCPeerConnection;
  if (PC) {
    const Hooked = function (...a) {
      const pc = new PC(...a);
      post("RTCPeerConnection created");
      pc.addEventListener("connectionstatechange", () => post(`pc ${pc.connectionState}`));
      pc.addEventListener("track", (e) => post(`pc remote track ${e.track.kind}`));
      return pc;
    };
    Hooked.prototype = PC.prototype;
    window.RTCPeerConnection = Hooked;
  }

  // Instagram opens calls in a new tab: log the URL and load it here instead, so this script keeps watching.
  const open = window.open;
  window.open = function (url, ...rest) {
    let target = String(url);
    try {
      const u = new URL(target, location.href);
      target = u.href;
      post(`window.open ${safeEndpoint(target)} query keys ${[...u.searchParams.keys()].join(",")}`);
    } catch {
      post("window.open unparsed URL");
    }
    if (/call/i.test(target)) {
      location.href = target;
      return window;
    }
    return open.call(window, url, ...rest);
  };

  const seen = new Set();
  const once = (k, text) => {
    if (!seen.has(k)) {
      seen.add(k);
      post(text);
    }
  };
  const CALLISH = /call|mute|unmute|camera|video|end|hang|answer|accept|decline|microphone|mic|screen|join|ring|speaker/i;
  const safeLabel = (label) => String(label || "").split(/\s+/).map((word) => CALLISH.test(word) ? word : "<redacted>").join(" ");
  const scan = () => {
    document.querySelectorAll("[aria-label]").forEach((el) => {
      const l = el.getAttribute("aria-label") || "";
      if (CALLISH.test(l)) once(`l:${el.tagName}:${l}`, `label <${el.tagName.toLowerCase()}> "${safeLabel(l)}"`);
    });
    document.querySelectorAll('[role="dialog"],[role="alertdialog"]').forEach((d) => {
      const head = [...d.querySelectorAll("[aria-label]")].map((b) => b.getAttribute("aria-label")).filter((l) => CALLISH.test(l)).map(safeLabel).join(" | ");
      if (head) once(`d:${head}`, `dialog with buttons: ${head}`);
    });
    const v = [...document.querySelectorAll("video")];
    once(`v:${v.length}:${v.map((x) => x.videoWidth).join()}`, `videos: ${v.length} ${v.map((x) => `${x.videoWidth}x${x.videoHeight}`).join(" ")}`);
  };
  let t = 0;
  new MutationObserver(() => {
    clearTimeout(t);
    t = setTimeout(scan, 250);
  }).observe(document, { subtree: true, childList: true, attributes: true, attributeFilter: ["aria-label"] });
  setInterval(scan, 3000);

  // Observe existing Instagram API traffic without logging query values, message text, or identifiers.
  const XO = XMLHttpRequest.prototype.open, XS = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.open = function (method, url) {
    this.__lumenProbeUrl = String(url);
    this.__lumenProbeMethod = method;
    return XO.apply(this, arguments);
  };
  XMLHttpRequest.prototype.send = function (body) {
    const endpoint = safeEndpoint(this.__lumenProbeUrl);
    if (endpoint) {
      const op = operationName(this.__lumenProbeUrl, body);
      reportSignal(`xhr:${this.__lumenProbeMethod}:${endpoint}:${op}`, `xhr ${this.__lumenProbeMethod} ${endpoint}${op ? ` op=${op}` : ""}`);
      this.addEventListener("load", () => {
        try {
          const response = this.responseType === "json" ? JSON.stringify(this.response) : this.responseText;
          inspectSignalData(`xhr response ${endpoint}`, response);
        } catch {}
      }, { once: true });
    }
    return XS.apply(this, arguments);
  };
  const F = window.fetch;
  window.fetch = function (input, init) {
    const full = String(input && input.url ? input.url : input);
    const endpoint = safeEndpoint(full);
    const body = init && init.body;
    if (endpoint) {
      const op = operationName(full, body);
      reportSignal(`fetch:${endpoint}:${op}`, `fetch ${endpoint}${op ? ` op=${op}` : ""}`);
    }
    const result = F.apply(this, arguments);
    if (endpoint) {
      Promise.resolve(result).then((response) => {
        try {
          if (!/json/i.test(response.headers.get("content-type") || "")) return;
          response.clone().text().then((text) => inspectSignalData(`fetch response ${endpoint}`, text)).catch(() => {});
        } catch {}
      }).catch(() => {});
    }
    return result;
  };

  // DM thread layout: the computed style of text bubbles (numbers and keywords, never the text).
  const bubbles = () => {
    if (!location.pathname.startsWith("/direct/t/")) return;
    const cs = (el, keys) => keys.map((k) => `${k}=${getComputedStyle(el)[k]}`).join(" ");
    const texts = [...document.querySelectorAll('div[dir="auto"], span[dir="auto"]')].filter((el) => el.textContent.length > 25 && el.closest('[role="row"], [data-scope="messages_table"], main'));
    texts.slice(-6).forEach((el, i) => {
      let b = el;
      while (b && b.parentElement && getComputedStyle(b).backgroundColor === "rgba(0, 0, 0, 0)") b = b.parentElement;
      const row = el.closest('[role="row"]') || b.parentElement;
      const lh = parseFloat(getComputedStyle(el).lineHeight) || 1;
      once(`b:${i}:${Math.round(b.getBoundingClientRect().width)}`, `bubble ${i}: text ${el.textContent.length} chars, ${Math.round(el.getBoundingClientRect().height / lh)} lines, bubble w ${Math.round(b.getBoundingClientRect().width)} of row w ${Math.round(row.getBoundingClientRect().width)}, window ${innerWidth}`);
      once(`bs:${i}`, `bubble ${i} style: ${cs(b, ["maxWidth", "paddingTop", "paddingLeft", "borderTopLeftRadius", "borderBottomRightRadius"])}`);
      once(`ts:${i}`, `text ${i} style: ${cs(el, ["fontSize", "lineHeight", "fontWeight", "whiteSpace", "wordBreak", "overflowWrap", "textWrap", "maxWidth", "letterSpacing"])}`);
      // Every ancestor that caps width, up to the row.
      let a = el, caps = [];
      while (a && a !== row) {
        const m = getComputedStyle(a).maxWidth;
        if (m !== "none") caps.push(`${a.tagName.toLowerCase()}:${m}`);
        a = a.parentElement;
      }
      once(`c:${i}`, `bubble ${i} max-width chain: ${caps.join(" > ") || "none"}`);
    });
  };
  setInterval(bubbles, 4000);

  // Can taqueria use Instagram's own typing and presence clients on the inbox page? Ids only.
  setTimeout(() => {
    if (!location.pathname.startsWith("/direct/inbox")) return;
    const req = window.require;
    post(`require: ${typeof req}`);
    for (const m of ["IGDTypingIndicatorTransformer", "IGDMAPISendTypingIndicator", "IGDDesktopPresenceUnifiedClientSingleton", "IGDTypingIndicatorTypes"]) {
      try {
        const x = req(m);
        post(`${m}: ${Object.keys(x || {}).join(",")}`);
      } catch (e) {
        post(`${m}: not loaded (${e.message.slice(0, 60)})`);
      }
    }
    const describeCallModule = (name) => {
      try {
        const mod = req(name);
        const descriptors = Object.getOwnPropertyDescriptors(mod || {});
        const summary = Object.entries(descriptors).filter(([key, d]) => "value" in d && !["length", "name", "prototype", "displayName"].includes(key)).slice(0, 20).map(([key, d]) => {
          if (typeof d.value === "function") {
            const methods = d.value.prototype ? Object.getOwnPropertyNames(d.value.prototype).filter((x) => x !== "constructor").slice(0, 10) : [];
            return `${key}${methods.length ? `(${methods.join("/")})` : ""}`;
          }
          return `${key}:${typeof d.value}`;
        }).join(",");
        const methods = [];
        let proto = typeof mod === "function" ? mod.prototype : null;
        for (let depth = 0; proto && depth < 4; depth++, proto = Object.getPrototypeOf(proto)) {
          for (const [key, d] of Object.entries(Object.getOwnPropertyDescriptors(proto))) {
            if (key !== "constructor" && typeof d.value === "function") methods.push(`${depth}:${key}`);
          }
        }
        post(`[call module] ${name} exports ${summary || "-"}; methods ${methods.slice(0, 30).join(",") || "-"}`);
      } catch {
        post(`[call module] ${name} not loaded`);
      }
    };
    for (const name of ["ZenonCallWindowController", "ZenonCallInviteModel", "ZenonParentCallsManager", "RTWebCallWindowOpener", "delegateZenonCallInviteModel", "PolarisIncomingCall.react", "ZenonDGWTransportChannelStatus", "ZenonMQTTTransportChannelStatus"]) {
      describeCallModule(name);
    }
    try {
      const T = req("IGDTypingIndicatorTransformer");
      const orig = T.transformIGDTypingPayload;
      T.transformIGDTypingPayload = (e) => {
        const r = orig(e);
        post(`typing event: status ${r && r.activityStatus} ttl ${r && r.ttl} thread ${r ? String(r.threadIgId).length : 0} digits`);
        return r;
      };
      post("typing hook installed");
    } catch (e) {
      post(`typing hook failed: ${e.message.slice(0, 80)}`);
    }
    try {
      const P = req("IGDDesktopPresenceUnifiedClientSingleton").IGDDesktopPresenceUnifiedClientSingleton;
      const show = () => {
        const m = P.getPresenceMap();
        const v = [...m.values()];
        post(`presence map ${m.size} entries, active ${v.filter((x) => x && x.presenceStatus === 2).length}, statuses ${[...new Set(v.map((x) => x && x.presenceStatus))].join("/")}, keys ${v[0] ? Object.keys(v[0]).join(",") : "-"}`);
      };
      show();
      P.registerListener(show);
    } catch (e) {
      post(`presence failed: ${e.message.slice(0, 80)}`);
    }
  }, 9000);

  // Instagram sockets: only call-related field/state tokens, never message payloads.
  const WS = window.WebSocket;
  const Hooked = function (url, protocols) {
    const ws = protocols === undefined ? new WS(url) : new WS(url, protocols);
    const endpoint = safeEndpoint(url);
    if (endpoint) {
      ws.addEventListener("message", async (e) => {
        let buf = e.data;
        if (buf instanceof Blob) buf = await buf.arrayBuffer();
        const s = typeof buf === "string" ? buf : buf instanceof ArrayBuffer ? new TextDecoder("latin1").decode(buf) : "";
        if (!s) return;
        const before = signalReports;
        inspectSignalData(`socket ${endpoint}`, s);
        if (signalReports === before) {
          const w = safeSignalWords(s).slice(0, 12);
          if (w.length) reportSignal(`socket:${endpoint}:${w.join("|")}`, `socket ${endpoint} tokens ${w.join(" ")}`);
        }
      });
    }
    return ws;
  };
  Hooked.prototype = WS.prototype;
  Object.assign(Hooked, { CONNECTING: 0, OPEN: 1, CLOSING: 2, CLOSED: 3 });
  window.WebSocket = Hooked;
})();
