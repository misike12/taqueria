// Drives Instagram's own call page from taqueria (the page is hidden; taqueria draws the call UI).
// Every control is found by its aria-label,
// case-insensitively, so "Mute Microphone" (pre-call) and "Mute microphone" (in call) both match.
(() => {
  if (window.__lumenCall) return;
  const post = (o) => {
    try {
      window.chrome.webview.postMessage(Object.assign({ type: "call" }, o));
    } catch (_) {}
  };
  const find = (label) => {
    const want = label.toLowerCase().replace(/\s+/g, " ").trim();
    for (const e of document.querySelectorAll("[aria-label]")) {
      const got = (e.getAttribute("aria-label") || "").toLowerCase().replace(/\s+/g, " ").trim();
      if (got === want) return e;
    }
    return null;
  };
  const findAny = (labels) => {
    for (const label of labels) {
      const exact = find(label);
      if (exact) return exact;
    }
    const wants = labels.map((label) => label.toLowerCase().replace(/\s+/g, " ").trim());
    for (const e of document.querySelectorAll("[aria-label]")) {
      const got = (e.getAttribute("aria-label") || "").toLowerCase().replace(/\s+/g, " ").trim();
      if (wants.some((want) => got.includes(want))) return e;
    }
    return null;
  };
  const click = (label) => {
    const e = Array.isArray(label) ? findAny(label) : find(label);
    // Labels can sit on an <svg> (no .click()); a bubbling click reaches the button's handler.
    if (e) (e.closest('[role="button"],button') || e).dispatchEvent(new MouseEvent("click", { bubbles: true }));
    return !!e;
  };

  // Ring only on the first load of a call taqueria started (the host sets this; a reload never rings).
  let start = window.__lumenStart === true;
  let state = "";
  const setState = (s) => {
    if (s !== state) {
      state = s;
      post({ state: s });
    }
  };

  // Voice activity: one analyser per side, 4 Hz, with a short hold so it doesn't flicker.
  let ctx = null;
  const level = (track) => {
    ctx = ctx || new AudioContext();
    const a = ctx.createAnalyser();
    a.fftSize = 512;
    ctx.createMediaStreamSource(new MediaStream([track])).connect(a);
    const buf = new Float32Array(a.fftSize);
    return () => {
      a.getFloatTimeDomainData(buf);
      let s = 0;
      for (const v of buf) s += v * v;
      return Math.sqrt(s / buf.length);
    };
  };
  let mine = null;
  // Everyone else, by their media stream id (one per person on Instagram's calls): voice level,
  // video on, and a name once the page shows one. A 1:1 call is a list of one.
  const peers = new Map();
  const peer = (id) => {
    if (!peers.has(id)) peers.set(id, { level: null, video: false, name: "", tracks: 0 });
    return peers.get(id);
  };
  let roster = "";
  const sendRoster = () => {
    const list = [...peers].map(([id, p]) => ({ id, name: p.name }));
    const key = JSON.stringify(list);
    if (key !== roster) {
      roster = key;
      post({ peers: list });
    }
  };
  // Our own camera/mic streams, to tell our self view apart from the other person's video.
  const local = [];

  // Your saved mic / camera / speaker (device ids), set by taqueria before the page loads.
  const pref = Object.assign({ mic: "", cam: "", speaker: "" }, window.__lumenDevices || {});
  const CAM = { width: { ideal: 640 }, height: { ideal: 360 }, frameRate: { ideal: 24, max: 24 } };
  // Tracks we put in place of Instagram's (a switched device, a shared screen): Instagram's mute
  // and camera buttons act on its own tracks, so these follow its state instead (in the tick).
  let micTrack = null;
  let camTrack = null;
  const md = navigator.mediaDevices;
  let gum = null;
  if (md && md.getUserMedia) {
    gum = md.getUserMedia.bind(md);
    md.getUserMedia = async (c) => {
      // Memory budget: Instagram asks for 1280×720@30; capture and encode 640×360@24
      // instead. The renderer's camera and encoder buffers shrink about 4×.
      if (c && c.video) c = { ...c, video: { ...(typeof c.video === "object" ? c.video : {}), ...CAM, ...(pref.cam ? { deviceId: { ideal: pref.cam } } : {}) } };
      if (c && c.audio && pref.mic) c = { ...c, audio: { ...(typeof c.audio === "object" ? c.audio : {}), deviceId: { ideal: pref.mic } } };
      const s = await gum(c);
      local.push(s);
      const cam = s.getVideoTracks()[0];
      if (cam) pump(cam, true);
      const t = s.getAudioTracks()[0];
      if (t) mine = level(t);
      return s;
    };
    const listDevices = () =>
      md.enumerateDevices().then((all) => post({ devices: all.filter((d) => d.deviceId && d.label && d.deviceId !== "communications").map((d) => ({ kind: d.kind, id: d.deviceId, label: d.label })) })).catch(() => {});
    md.addEventListener("devicechange", listDevices);
    window.__lumenListDevices = listDevices;
  }
  const senders = (kind) => pcs.flatMap((pc) => pc.getSenders()).filter((s) => s.track && s.track.kind === kind);
  // Switch mic or camera mid-call: a new track from that device in place of the current one.
  const setDevice = async (kind, id) => {
    if (kind === "audiooutput") return void (pref.speaker = id);
    const audio = kind === "audioinput";
    if (audio) pref.mic = id;
    else pref.cam = id;
    const out = senders(audio ? "audio" : "video");
    // Camera off (or a screen being shared): it's used the next time the camera turns on.
    if (!out.length || !gum || (!audio && share)) return;
    const s = await gum(audio ? { audio: { deviceId: { exact: id } } } : { video: { ...CAM, deviceId: { exact: id } } }).catch(() => null);
    const t = s && (audio ? s.getAudioTracks()[0] : s.getVideoTracks()[0]);
    if (!t) return;
    for (const sd of out) {
      const old = sd.track;
      await sd.replaceTrack(t);
      if (old && old !== t) old.stop();
    }
    if (audio) {
      micTrack = t;
      mine = level(t);
    } else {
      camTrack = t;
      pump(t, true);
    }
  };

  // Screen share (video calls): the screen goes out in place of your camera. WebView2 picks the
  // screen itself (taqueria's browser arguments), so no picker opens on this hidden page.
  let share = null;
  let camWasOff = false;
  const startShare = async () => {
    if (share || !md || !md.getDisplayMedia) return;
    camWasOff = !find("Turn off video");
    if (camWasOff) click("Turn on video");
    // Instagram needs a moment to put the camera on the call before there's a sender to swap.
    for (let i = 0; i < 30 && !senders("video").length; i++) await new Promise((r) => setTimeout(r, 100));
    const out = senders("video");
    if (!out.length) return post({ sharing: false, shareError: "Turn on video first" });
    const s = await md.getDisplayMedia({ video: { width: { max: 1280 }, height: { max: 720 }, frameRate: { max: 15 } }, audio: false }).catch((e) => (post({ sharing: false, shareError: String(e && e.name) }), null));
    const t = s && s.getVideoTracks()[0];
    if (!t) return;
    const before = out.map((sd) => [sd, sd.track]);
    for (const [sd] of before) await sd.replaceTrack(t);
    share = { track: t, before };
    t.addEventListener("ended", stopShare);
    pump(t, true);
    post({ sharing: true });
  };
  const stopShare = async () => {
    if (!share) return;
    const { track, before } = share;
    share = null;
    for (const [sd, old] of before) await sd.replaceTrack(old && old.readyState === "live" ? old : null).catch(() => {});
    track.stop();
    const back = before.map(([, old]) => old).find((o) => o && o.readyState === "live");
    if (back) pump(back, true);
    if (camWasOff) click("Turn off video");
    post({ sharing: false });
  };
  const pcs = [];
  const PC = window.RTCPeerConnection;
  if (PC) {
    const Hooked = function (...a) {
      const pc = new PC(...a);
      pc.addEventListener("connectionstatechange", () => {
        const s = pc.connectionState;
        if (s === "connected") setState("connected");
        else if (s === "disconnected") setState("reconnecting");
        else if (s === "failed") setState("failed");
      });
      pc.addEventListener("track", (e) => {
        const id = (e.streams && e.streams[0] && e.streams[0].id) || e.track.id;
        const p = peer(id);
        p.tracks++;
        e.track.addEventListener("ended", () => {
          if (--p.tracks <= 0) peers.delete(id);
          sendRoster();
        });
        if (e.track.kind === "audio") p.level = level(e.track);
        else if (e.track.kind === "video") pump(e.track, false, id);
        sendRoster();
      });
      pcs.push(pc);
      return pc;
    };
    Hooked.prototype = PC.prototype;
    window.RTCPeerConnection = Hooked;
  }

  // Video to taqueria as small JPEGs, read straight off the media tracks (MediaStreamTrackProcessor):
  // frames arrive at the camera's own rate even though this page is hidden and never paints, so
  // nothing depends on <video> elements. Theirs ≤480 px, your self view ≤320 px, both ≤25 fps.
  // One encode in flight per side; frames that arrive meanwhile are dropped.
  // Frame-rate diagnostics, logged by taqueria every 3 s while video flows: frames the track gave us,
  // frames sent, and average JPEG encode time per side.
  const stat = { me: { got: 0, sent: 0, ms: 0 }, them: { got: 0, sent: 0, ms: 0 } };
  setInterval(() => {
    const r = (s) => ({ got: Math.round(s.got / 3), sent: Math.round(s.sent / 3), ms: s.sent ? Math.round(s.ms / s.sent) : 0, size: s.size || "" });
    if (stat.me.got || stat.them.got) post({ fps: { me: r(stat.me), them: r(stat.them) } });
    stat.me = { got: 0, sent: 0, ms: 0, size: stat.me.size };
    stat.them = { got: 0, sent: 0, ms: 0, size: stat.them.size };
  }, 3000);
  // Your self view shows one track at a time: the newest (camera, a switched camera, or the
  // shared screen). Older ones stop sending, else their frames alternate and the preview flickers.
  let selfTrack = null;
  const pump = async (track, me, id) => {
    if (!window.MediaStreamTrackProcessor) return;
    if (me) selfTrack = track;
    const side = me ? "me" : "them";
    const p = me ? null : peer(id);
    const set = (on) => {
      if (p && on !== p.video) {
        p.video = on;
        post({ video: on, peer: id });
      }
    };
    if (!me) {
      track.addEventListener("mute", () => set(false));
      track.addEventListener("unmute", () => set(true));
      track.addEventListener("ended", () => set(false));
    }
    const reader = new MediaStreamTrackProcessor({ track }).readable.getReader();
    let last = 0;
    let canvas = null;
    let busy = false;
    // A 16×9 look at each sent frame: Instagram keeps a stand-in track that sends pure black
    // while the camera is off, and that must not count as someone's video.
    const probe = document.createElement('canvas');
    [probe.width, probe.height] = [16, 9];
    const pg = probe.getContext('2d', { willReadFrequently: true });
    const isBlack = (f) => {
      pg.drawImage(f, 0, 0, 16, 9);
      const d = pg.getImageData(0, 0, 16, 9).data;
      for (let i = 0; i < d.length; i += 4) if (d[i] > 14 || d[i + 1] > 14 || d[i + 2] > 14) return false;
      return true;
    };
    let blackRun = 0;
    for (;;) {
      const { value: f, done } = await reader.read().catch(() => ({ done: true }));
      if (done) break;
      if (me && selfTrack !== track) {
        f.close();
        reader.cancel().catch(() => {});
        break;
      }
      const now = performance.now();
      stat[side].got++;
      // ≤25 fps (40 ms) and ≤480 px for one person; with more on video each gets ≤320 px at ≤15 fps,
      // so the total stays inside taqueria's memory budget. Measured 2–6 ms per encode.
      const many = [...peers.values()].filter((q) => q.video).length > 1;
      const [max, gap] = me ? [320, 38] : many ? [320, 66] : [480, 38];
      if (busy || now - last < gap) {
        f.close();
        continue;
      }
      last = now;
      if (!me && isBlack(f)) {
        f.close();
        // about a second of nothing but black: their video is off
        if (++blackRun > 25) set(false);
        continue;
      }
      blackRun = 0;
      busy = true;
      set(true);
      // Phones send landscape frames tagged "rotate 90°" (a <video> applies it; a raw frame doesn't).
      const rot = ((f.rotation || 0) % 360 + 360) % 360;
      const turned = rot === 90 || rot === 270;
      const [sw, sh] = turned ? [f.displayHeight, f.displayWidth] : [f.displayWidth, f.displayHeight];
      const k = Math.min(1, max / Math.max(sw, sh));
      const w = Math.max(2, Math.round(sw * k));
      const h = Math.max(2, Math.round(sh * k));
      stat[side].size = `${f.displayWidth}x${f.displayHeight} rot ${rot}`;
      // A document canvas and the synchronous toDataURL: the async convertToBlob's reply is held to
      // ~1/s in a hidden page (measured: 1–2 ms encodes reported as ~1000 ms), which was the 1–2 fps.
      if (!canvas) canvas = document.createElement("canvas");
      if (canvas.width !== w || canvas.height !== h) [canvas.width, canvas.height] = [w, h];
      const t0 = performance.now();
      const g = canvas.getContext("2d");
      g.setTransform(1, 0, 0, 1, 0, 0);
      if (rot) {
        g.translate(w / 2, h / 2);
        g.rotate((rot * Math.PI) / 180);
        const [dw, dh] = turned ? [h, w] : [w, h];
        g.drawImage(f, -dw / 2, -dh / 2, dw, dh);
      } else g.drawImage(f, 0, 0, w, h);
      f.close();
      const url = canvas.toDataURL("image/jpeg", 0.75);
      busy = false;
      post({ frame: url.slice(url.indexOf(",") + 1), me, peer: id || "" });
      stat[side].sent++;
      stat[side].ms += performance.now() - t0;
    }
  };

  let muted = null;
  let listed = false;
  let camera = { available: null, on: null };
  // Joining a video call turns the camera on: keep turning it off until Instagram shows it off
  // (a single click can land before its button works). Only you turn it back on.
  let cameraHeld = !window.__lumenWantCamera;
  let speaking = "";
  const hold = new Map();
  setInterval(() => {
    // A call already in progress has Join/Continue/Switch/Transfer variants instead of Start.
    // Try them in priority order so opening on phone/another platform can take over the call.
    if (start && click(["Start call", "Join call", "Join Call", "Join", "Continue", "Switch to call", "Return to call", "Take over call", "Transfer call", "Accept call"])) {
      start = false;
      setState("connecting");
    } else if (!state && find("Start call")) {
      setState("precall");
    }
    if (find("How was the quality of your call?")) setState("ended");
    if (state === "connected" && !listed && window.__lumenListDevices) {
      listed = true;
      window.__lumenListDevices();
    }
    // Our own tracks follow Instagram's mute and camera buttons; the speaker follows your choice.
    if (micTrack && muted !== null) micTrack.enabled = !muted;
    if (camTrack && camera.on !== null) camTrack.enabled = !!camera.on;
    if (pref.speaker) for (const m of document.querySelectorAll("audio,video")) if (m.setSinkId && m.sinkId !== pref.speaker) m.setSinkId(pref.speaker).catch(() => {});
    const off = find("Turn off video");
    const on = find("Turn on video");
    if (cameraHeld) click("Turn off video") || click("Turn off camera");
    if (cameraHeld && on && !off) cameraHeld = false;
    const cam = { available: !!off || (!!on && on.getAttribute("aria-disabled") !== "true" && !find("To enable video, end this call and start a video call.")), on: !!off };
    if (cam.available !== camera.available || cam.on !== camera.on) {
      camera = cam;
      post({ camera: cam });
    }
    const m = !!find("Unmute microphone");
    if (find("Mute microphone") || m) {
      if (m !== muted) {
        muted = m;
        post({ muted: m });
      }
    }
    // Voice activity per person (and you, "me"), with a 3-tick hold so rings don't flicker.
    const loud = [["me", !!mine && !muted && mine() > 0.02], ...[...peers].map(([id, p]) => [id, !!p.level && p.level() > 0.02])];
    for (const [k, on] of loud) hold.set(k, on ? 3 : Math.max(0, (hold.get(k) || 0) - 1));
    const talking = loud.map(([k]) => k).filter((k) => hold.get(k) > 0);
    const key = talking.join(",");
    if (key !== speaking) {
      speaking = key;
      post({ speaking: { me: talking.includes("me"), peers: talking.filter((k) => k !== "me") } });
    }
    // Names: Instagram labels each person's tile; find the text next to their <video> / <audio>.
    let named = false;
    for (const m of document.querySelectorAll("video,audio")) {
      const sid = m.srcObject && m.srcObject.id;
      const p = sid && peers.get(sid);
      if (!p || p.name) continue;
      for (let e = m.parentElement, up = 0; e && up < 6 && !p.name; e = e.parentElement, up++) {
        // A person's name: not a timer, and not a title like "Alex, + 1 other".
        const line = (e.innerText || "").split("\n").map((l) => l.trim()).find((l) => l && l.length <= 40 && !/^\d+:\d+$/.test(l) && !/[,+]|\bothers?\b|\bpeople\b|^\d+$/i.test(l));
        if (line) p.name = line;
      }
      named = named || !!p.name;
    }
    if (named) sendRoster();
  }, 250);

  const deafen = (on) => document.querySelectorAll("audio,video").forEach((m) => (m.muted = on));
  window.__lumenCall = {
    cmd(c) {
      if (c === "mute") click("Mute microphone");
      else if (c === "unmute") click("Unmute microphone");
      else if (c === "deafen") {
        deafen(true);
        click("Mute microphone");
      } else if (c === "undeafen") deafen(false);
      else if (c === "camera-on") {
        cameraHeld = false;
        click("Turn on video");
      }
      else if (c === "camera-off") click("Turn off video");
      else if (c === "share-on") startShare();
      else if (c === "share-off") stopShare();
      else if (c.startsWith("device:")) {
        const [, kind, ...id] = c.split(":");
        setDevice(kind, id.join(":"));
      }
      else if (c === "end") {
        click("End call");
        setState("ended");
      }
    },
  };
})();
