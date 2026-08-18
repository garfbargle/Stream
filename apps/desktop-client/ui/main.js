// Stream desktop client UI. WebCodecs hardware decode → canvas; DOM input →
// core; frame acks close the interaction-latency loop.
import { hidFromCode, modsFromEvent } from "./keymap.js";

const { invoke, Channel } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const home = $("home"), sessionEl = $("session");
const listEl = $("list"), emptyEl = $("empty"), statusEl = $("statusline");

let computers = [];
let recent = JSON.parse(localStorage.getItem("recent") || "[]");
let currentTab = "computers";
let session = null; // active session controller

// ---------------------------------------------------------------- home

function fmtAgo(ts) {
  if (!ts) return "never";
  const s = Math.max(1, Math.floor(Date.now() / 1000 - ts));
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return `${Math.floor(s / 86400)} d ago`;
}

const osIcon = (p) => ({ macos: "", windows: "⊞", linux: "🐧", android: "🤖" }[p] || "🖥");

function renderComputers() {
  const shown = currentTab === "recent"
    ? recent.map((id) => computers.find((c) => c.device_id === id)).filter(Boolean)
    : computers.filter((c) => c.paired);
  listEl.innerHTML = "";
  emptyEl.classList.toggle("hidden", shown.length > 0);
  for (const c of shown) {
    const card = document.createElement("div");
    card.className = "card";
    card.innerHTML = `
      <div class="row">
        <span>${osIcon(c.platform)}</span>
        <h3></h3>
        <span class="badge ${c.online ? "online" : "offline"}">${c.online ? "online" : "offline"}</span>
      </div>
      <div class="meta"><span>${c.platform}</span><span>·</span><span>${c.online ? "ready" : "seen " + fmtAgo(c.last_seen)}</span></div>
      <div class="actions">
        <button class="primary" ${c.online ? "" : "disabled"}>Connect</button>
        <button class="ghost forget">Forget</button>
      </div>`;
    card.querySelector("h3").textContent = c.name;
    card.querySelector(".primary").onclick = () => connectTo(c);
    card.querySelector(".forget").onclick = async () => {
      await invoke("forget", { deviceId: c.device_id });
      recent = recent.filter((id) => id !== c.device_id);
      localStorage.setItem("recent", JSON.stringify(recent));
    };
    listEl.appendChild(card);
  }
}

document.querySelectorAll(".tab").forEach((t) => {
  t.onclick = () => {
    if (t.disabled) return;
    document.querySelectorAll(".tab").forEach((x) => x.classList.remove("active"));
    t.classList.add("active");
    currentTab = t.dataset.tab;
    renderComputers();
  };
});

// ---------------------------------------------------------------- pairing

const pairingDlg = $("pairing");
const codeInputs = [...document.querySelectorAll("#code input")];
$("add").onclick = () => {
  codeInputs.forEach((i) => (i.value = ""));
  $("pair-error").textContent = "";
  $("pair-go").disabled = true;
  pairingDlg.showModal();
  codeInputs[0].focus();
};
codeInputs.forEach((input, i) => {
  input.addEventListener("input", () => {
    input.value = input.value.replace(/\D/g, "").slice(0, 1);
    if (input.value && i < 5) codeInputs[i + 1].focus();
    $("pair-go").disabled = codeInputs.some((x) => !x.value);
  });
  input.addEventListener("keydown", (e) => {
    if (e.key === "Backspace" && !input.value && i > 0) codeInputs[i - 1].focus();
  });
  input.addEventListener("paste", (e) => {
    const digits = (e.clipboardData.getData("text").match(/\d/g) || []).slice(0, 6);
    if (digits.length === 6) {
      codeInputs.forEach((x, j) => (x.value = digits[j]));
      $("pair-go").disabled = false;
      e.preventDefault();
    }
  });
});
$("pair-form").addEventListener("submit", async (e) => {
  if (e.submitter?.value === "cancel") return;
  e.preventDefault();
  $("pair-go").disabled = true;
  await invoke("pair", { code: codeInputs.map((x) => x.value).join("") });
});

// ---------------------------------------------------------------- session

async function connectTo(c) {
  sessionEl.classList.remove("hidden");
  home.classList.add("hidden");
  $("connecting").classList.remove("hidden");
  $("connecting-text").textContent = `Connecting to ${c.name}…`;
  $("tb-name").textContent = c.name;
  const dpr = window.devicePixelRatio || 1;
  const vp = $("viewport");
  await invoke("connect", {
    deviceId: c.device_id,
    maxWidth: Math.round(vp.clientWidth * dpr),
    maxHeight: Math.round(vp.clientHeight * dpr),
  });
  recent = [c.device_id, ...recent.filter((id) => id !== c.device_id)].slice(0, 8);
  localStorage.setItem("recent", JSON.stringify(recent));
}

class Session {
  constructor() {
    this.canvas = $("screen-canvas");
    this.ctx = this.canvas.getContext("2d", { desynchronized: true });
    this.cursorCanvas = $("cursor-canvas");
    this.cursorCtx = this.cursorCanvas.getContext("2d");
    this.decoder = null;
    this.config = null;
    this.queue = 0;
    this.lastGood = 0;
    this.frameMeta = new Map(); // timestamp(us key) → {frameId, echo, t0}
    this.streamW = 0; this.streamH = 0;
    this.cursor = { x: 0.5, y: 0.5, visible: true, shapes: new Map(), shape: 0 };
    this.captured = false;
    this.statsTimer = null;
    this.pressedButtons = new Set();
  }

  async open() {
    const video = new Channel();
    video.onmessage = (buf) => this.onVideo(new Uint8Array(buf));
    const cursor = new Channel();
    cursor.onmessage = (m) => this.onCursor(m);
    await invoke("open_session_stream", { video, cursor });
    this.bindInput();
    this.bindResize();
    this.statsTimer = setInterval(() => this.refreshStats(), 500);
  }

  // ---- video

  onVideo(b) {
    const kind = b[0];
    const dv = new DataView(b.buffer, b.byteOffset);
    const frameId = dv.getUint32(1, true);
    const echo = dv.getUint32(5, true);
    const keyframe = b[9] === 1;
    const w = dv.getUint16(10, true);
    const h = dv.getUint16(12, true);
    const payload = b.subarray(14);
    if (kind === 0) {
      this.configure(w, h, payload);
    } else if (kind === 2) {
      this.resetDecoder();
    } else if (kind === 1 && this.decoder) {
      // Timestamp doubles as the key for metadata lookup at output time.
      const ts = frameId * 1000;
      this.frameMeta.set(ts, { frameId, echo, t0: performance.now() });
      if (this.frameMeta.size > 120) {
        const oldest = this.frameMeta.keys().next().value;
        this.frameMeta.delete(oldest);
      }
      this.queue++;
      try {
        this.decoder.decode(new EncodedVideoChunk({
          type: keyframe ? "key" : "delta",
          timestamp: ts,
          data: payload,
        }));
      } catch (e) {
        this.queue--;
        invoke("request_repair", { lastGood: this.lastGood }).catch(() => {});
      }
    }
  }

  configure(w, h, extradata) {
    this.streamW = w; this.streamH = h;
    this.canvas.width = w; this.canvas.height = h;
    const desc = extradata?.length ? extradata : undefined;
    // avcC profile bytes → codec string; fall back to constrained high.
    let codec = "avc1.640028";
    if (desc && desc.length >= 4) {
      codec = `avc1.${[desc[1], desc[2], desc[3]].map((x) => x.toString(16).padStart(2, "0")).join("")}`;
    }
    this.resetDecoder();
    this.decoder = new VideoDecoder({
      output: (frame) => this.onDecoded(frame),
      error: () => {
        invoke("request_repair", { lastGood: this.lastGood }).catch(() => {});
      },
    });
    this.decoder.configure({
      codec,
      codedWidth: w,
      codedHeight: h,
      description: desc,
      hardwareAcceleration: "prefer-hardware",
      optimizeForLatency: true,
    });
  }

  resetDecoder() {
    if (this.decoder) {
      try { this.decoder.close(); } catch {}
      this.decoder = null;
    }
    this.frameMeta.clear();
    this.queue = 0;
  }

  onDecoded(frame) {
    this.queue = Math.max(0, this.queue - 1);
    const meta = this.frameMeta.get(frame.timestamp);
    this.frameMeta.delete(frame.timestamp);
    const decodeUs = meta ? Math.round((performance.now() - meta.t0) * 1000) : 0;
    if (meta) {
      invoke("ack_decoded", { frameId: meta.frameId, queue: this.queue, decodeUs }).catch(() => {});
      this.lastGood = meta.frameId;
    }
    $("connecting").classList.add("hidden");
    // Draw at the next repaint; ack "presented" then.
    requestAnimationFrame(() => {
      this.ctx.drawImage(frame, 0, 0, this.canvas.width, this.canvas.height);
      frame.close();
      if (meta) invoke("ack_presented", { frameId: meta.frameId, echo: meta.echo }).catch(() => {});
    });
  }

  // ---- cursor (client-rendered)

  onCursor(m) {
    if (m.kind === "shape") {
      const img = new ImageData(new Uint8ClampedArray(Uint8Array.from(atob(m.rgba), (c) => c.charCodeAt(0)).buffer), m.w, m.h);
      createImageBitmap(img).then((bmp) => {
        this.cursor.shapes.set(m.id, { bmp, hx: m.hx, hy: m.hy });
        this.drawCursor();
      });
    } else {
      this.cursor.x = m.x; this.cursor.y = m.y;
      this.cursor.visible = m.visible; this.cursor.shape = m.shape;
      this.drawCursor();
    }
  }

  drawCursor() {
    const c = this.cursorCanvas;
    if (c.width !== c.clientWidth) { c.width = c.clientWidth; c.height = c.clientHeight; }
    this.cursorCtx.clearRect(0, 0, c.width, c.height);
    if (!this.cursor.visible || this.captured) return;
    const p = this.placement();
    const x = p.x + this.cursor.x * p.w;
    const y = p.y + this.cursor.y * p.h;
    const shape = this.cursor.shapes.get(this.cursor.shape);
    if (shape) {
      this.cursorCtx.drawImage(shape.bmp, x - shape.hx, y - shape.hy);
    } else {
      this.cursorCtx.fillStyle = "#fff";
      this.cursorCtx.strokeStyle = "#000";
      this.cursorCtx.beginPath();
      this.cursorCtx.moveTo(x, y); this.cursorCtx.lineTo(x, y + 14); this.cursorCtx.lineTo(x + 10, y + 10);
      this.cursorCtx.closePath(); this.cursorCtx.fill(); this.cursorCtx.stroke();
    }
  }

  // Aspect-fit placement of the stream in the viewport (CSS pixels).
  placement() {
    const vw = this.canvas.clientWidth, vh = this.canvas.clientHeight;
    if (!this.streamW) return { x: 0, y: 0, w: vw, h: vh };
    const s = Math.min(vw / this.streamW, vh / this.streamH);
    const w = this.streamW * s, h = this.streamH * s;
    return { x: (vw - w) / 2, y: (vh - h) / 2, w, h, s };
  }

  // ---- input

  norm(e) {
    const r = this.canvas.getBoundingClientRect();
    const p = this.placement();
    const u = (e.clientX - r.left - p.x) / p.w;
    const v = (e.clientY - r.top - p.y) / p.h;
    if (u < 0 || u > 1 || v < 0 || v > 1) return null;
    return { x: Math.round(u * 65535), y: Math.round(v * 65535) };
  }

  send(ev) { invoke("send_input", { ev }).catch(() => {}); }

  bindInput() {
    const vp = $("viewport");
    vp.addEventListener("mousemove", (e) => {
      if (this.captured) {
        this.send({ t: "rel", dx: clamp16(e.movementX), dy: clamp16(e.movementY) });
      } else {
        const n = this.norm(e);
        if (n) this.send({ t: "move", ...n });
      }
    });
    vp.addEventListener("mousedown", (e) => {
      e.preventDefault();
      this.pressedButtons.add(e.button);
      this.send({ t: "button", button: domButton(e.button), down: true });
    });
    vp.addEventListener("mouseup", (e) => {
      e.preventDefault();
      this.pressedButtons.delete(e.button);
      this.send({ t: "button", button: domButton(e.button), down: false });
    });
    vp.addEventListener("contextmenu", (e) => e.preventDefault());
    vp.addEventListener("wheel", (e) => {
      e.preventDefault();
      // 120-unit detents; pixel deltas pass through as precise.
      const precise = e.deltaMode === 0;
      const k = precise ? 1 : 40;
      this.send({ t: "wheel", dx: clamp16(-e.deltaX * k / (precise ? 1 : 1)), dy: clamp16(-e.deltaY * k / (precise ? 1 : 1)), precise });
    }, { passive: false });

    // Touch → direct touch events (host maps or synthesizes clicks).
    vp.addEventListener("touchstart", (e) => this.touch(e, 0), { passive: false });
    vp.addEventListener("touchmove", (e) => this.touch(e, 1), { passive: false });
    vp.addEventListener("touchend", (e) => this.touch(e, 2), { passive: false });
    vp.addEventListener("touchcancel", (e) => this.touch(e, 3), { passive: false });

    this.keydown = (e) => {
      if (this.shortcut(e)) return;
      const code = hidFromCode(e.code);
      if (code === undefined) return;
      e.preventDefault();
      this.send({ t: "key", code, down: true, repeat: e.repeat, mods: modsFromEvent(e) });
    };
    this.keyup = (e) => {
      const code = hidFromCode(e.code);
      if (code === undefined) return;
      e.preventDefault();
      this.send({ t: "key", code, down: false, repeat: false, mods: modsFromEvent(e) });
    };
    window.addEventListener("keydown", this.keydown, true);
    window.addEventListener("keyup", this.keyup, true);
    window.addEventListener("blur", () => this.send({ t: "release_all" }));
    document.addEventListener("pointerlockchange", () => {
      this.captured = document.pointerLockElement === vp;
      vp.classList.toggle("local-cursor", false);
      this.drawCursor();
    });
  }

  touch(e, phase) {
    e.preventDefault();
    for (const t of e.changedTouches) {
      const n = this.norm(t);
      if (n) this.send({ t: "touch", id: t.identifier % 256, phase, ...n });
    }
  }

  // Client-side shortcuts: Ctrl+Alt+<key>.
  shortcut(e) {
    if (!(e.ctrlKey && e.altKey) || e.repeat) return false;
    const k = e.code;
    if (k === "KeyQ") { endSession("disconnected"); }
    else if (k === "KeyF") { toggleFullscreen(); }
    else if (k === "KeyD") { toggleStats(); }
    else if (k === "KeyT") { toggleToolbar(); }
    else if (k === "KeyP") { document.exitPointerLock?.(); }
    else return false;
    e.preventDefault();
    return true;
  }

  capturePointer() { $("viewport").requestPointerLock(); }

  // ---- layout & stats

  bindResize() {
    this.resizeObs = new ResizeObserver(() => {
      const dpr = window.devicePixelRatio || 1;
      const vp = $("viewport");
      invoke("session_resize", {
        maxWidth: Math.round(vp.clientWidth * dpr),
        maxHeight: Math.round(vp.clientHeight * dpr),
      }).catch(() => {});
      this.drawCursor();
    });
    this.resizeObs.observe($("viewport"));
  }

  async refreshStats() {
    if ($("stats").classList.contains("hidden")) return;
    try {
      const s = await invoke("session_stats");
      $("stats").innerHTML =
        `<b>${s.link}</b> · ${s.codec}  ${s.width}×${s.height}\n` +
        `rtt         <b>${s.rtt_ms.toFixed(1)} ms</b>\n` +
        `interaction <b>${s.interaction_ms.toFixed(1)} ms</b>\n` +
        `render      <b>${s.render_fps.toFixed(0)} fps</b>  decode ${s.decode_fps.toFixed(0)}\n` +
        `bitrate     <b>${(s.recv_bitrate_kbps / 1000).toFixed(1)} Mbps</b>\n` +
        `loss        ${s.packet_loss_pct.toFixed(2)} %  stale ${s.frames_dropped_stale}\n` +
        `host enc    ${s.host.encode_ms.toFixed(1)} ms @ ${s.host.encode_fps.toFixed(0)} fps${s.host.hardware_encoder ? " (hw)" : ""}\n` +
        `host inject ${s.host.input_inject_ms.toFixed(2)} ms${s.host.idle ? "\nidle" : ""}`;
    } catch {}
  }

  close() {
    clearInterval(this.statsTimer);
    this.resizeObs?.disconnect();
    window.removeEventListener("keydown", this.keydown, true);
    window.removeEventListener("keyup", this.keyup, true);
    this.resetDecoder();
    document.exitPointerLock?.();
  }
}

function clamp16(v) { return Math.max(-32768, Math.min(32767, Math.round(v))); }
function domButton(b) { return b === 1 ? 2 : b === 2 ? 1 : b > 4 ? 4 : b; } // DOM middle=1,right=2 → protocol right=1,middle=2

function toggleFullscreen() {
  if (document.fullscreenElement) document.exitFullscreen();
  else sessionEl.requestFullscreen();
}
function toggleStats() { $("stats").classList.toggle("hidden"); }
function toggleToolbar() {
  const tb = $("toolbar");
  tb.dataset.open = tb.dataset.open === "true" ? "false" : "true";
}

function endSession(reason) {
  invoke("disconnect", { reason }).catch(() => {});
  session?.close();
  session = null;
  sessionEl.classList.add("hidden");
  home.classList.remove("hidden");
}

$("tb-toggle").onclick = toggleToolbar;
$("tb-stats").onclick = toggleStats;
$("tb-fullscreen").onclick = toggleFullscreen;
$("tb-capture").onclick = () => session?.capturePointer();
$("tb-disconnect").onclick = () => endSession("disconnected");
$("tb-cad").onclick = () => {
  // Ctrl+Alt+Delete: LCtrl 0xE0, LAlt 0xE2, Delete 0x4C.
  for (const [code, down] of [[0xE0, true], [0xE2, true], [0x4C, true], [0x4C, false], [0xE2, false], [0xE0, false]]) {
    session?.send({ t: "key", code, down, repeat: false, mods: 0 });
  }
};

// ---------------------------------------------------------------- events

await listen("client-event", async ({ payload }) => {
  const { kind, text, data } = payload;
  switch (kind) {
    case "computers":
      computers = data || [];
      renderComputers();
      break;
    case "registered":
      statusEl.textContent = `This device: ${text.slice(0, 8)}`;
      break;
    case "paired":
      pairingDlg.close();
      statusEl.textContent = `Paired with ${text}`;
      await invoke("refresh");
      break;
    case "pairing-failed":
      $("pair-error").textContent = text;
      $("pair-go").disabled = false;
      break;
    case "session-ready":
      session = new Session();
      await session.open();
      break;
    case "session-ended":
      if (session) {
        session.close();
        session = null;
        sessionEl.classList.add("hidden");
        home.classList.remove("hidden");
      }
      statusEl.textContent = data?.reason ? `Session ended: ${data.reason}` : "";
      break;
    case "error":
      statusEl.textContent = text;
      break;
  }
});

await invoke("start");
