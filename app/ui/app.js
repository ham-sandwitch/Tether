// Tether UI. Talks to the Rust side through Tauri commands and the "agent" event.
"use strict";

const T = window.__TAURI__;
const invoke = T.core.invoke;
const $ = (s, el = document) => el.querySelector(s);

const OS_NAMES = { Windows: "Windows", MacOs: "macOS", Linux: "Linux", Other: "" };
const state = { peers: [], settings: null, transfers: new Map(), hosting: new Map(), pending: new Map(), testing: new Set(), reconnecting: new Set() };

function h(tag, attrs = {}, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k === "class") el.className = v;
    else if (v === true) el.setAttribute(k, "");
    else if (v !== false && v != null) el.setAttribute(k, v);
  }
  for (const c of children.flat()) if (c != null) el.append(c instanceof Node ? c : document.createTextNode(c));
  return el;
}

let toastTimer;
function toast(msg, ms = 3500) {
  const t = $("#toast");
  t.textContent = msg;
  t.classList.remove("hidden");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => t.classList.add("hidden"), ms);
}

async function call(cmd, args, okMsg) {
  try {
    const r = await invoke(cmd, args);
    if (okMsg) toast(okMsg);
    return r;
  } catch (e) {
    toast(String(e), 6000);
    throw e;
  }
}

function fmtBytes(n) {
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return `${n.toFixed(i ? 1 : 0)} ${u[i]}`;
}

// ---------------------------------------------------------------- tabs
document.querySelectorAll(".tab").forEach((b) =>
  b.addEventListener("click", () => {
    document.querySelectorAll(".tab").forEach((x) => x.classList.toggle("active", x === b));
    document.querySelectorAll(".panel").forEach((p) => p.classList.toggle("hidden", p.id !== `tab-${b.dataset.tab}`));
    if (b.dataset.tab === "settings") renderPermissions();
  }),
);

// ---------------------------------------------------------------- state
async function refresh() {
  const s = await invoke("get_state");
  state.peers = s.peers;
  state.settings = s.settings;
  state.os = s.os;
  state.displays = s.displays || [];
  state.notifyProblem = s.notify_problem;
  $("#me").textContent = `${s.settings.device_name} · ${OS_NAMES[s.os] || ""}`;
  state.addresses = s.addresses;
  const addrs = s.addresses.length ? s.addresses.join(", ") : "not connected to a network";
  $("#addr").textContent = `This computer's address: ${addrs} · ID ${s.device_id}`;
  $("#my-addrs").textContent = s.addresses.length ? s.addresses.map((a) => a.replace(/:47800$/, "")).join(" or ") : "(no network)";
  renderPeers();
  fillSettings();
}

function permToggle(peer, key, label) {
  const input = h("input", { type: "checkbox" });
  input.checked = !!peer.permissions[key];
  input.addEventListener("change", () => updatePerms(peer, { [key]: input.checked }));
  return h("label", {}, label, input);
}

async function updatePerms(peer, patch) {
  const perms = { ...peer.permissions, ...patch };
  await call("set_permissions", { peerId: peer.id, permissions: perms });
}

function shortcutsSelect(peer) {
  const sel = h("select", {},
    h("option", { value: "Natural" }, "Natural (Ctrl+C ↔ ⌘C)"),
    h("option", { value: "AsIs" }, "Exactly as typed"));
  sel.value = peer.permissions.shortcuts || "Natural";
  sel.addEventListener("change", () => updatePerms(peer, { shortcuts: sel.value }));
  return h("label", { title: "Natural turns Windows shortcuts into their Mac equivalents and back: Ctrl+C becomes ⌘C, Home becomes ⌘←, Alt+Tab becomes ⌘Tab." },
    "Shortcuts", sel);
}

function pointerSpeedSelect(peer) {
  const sel = h("select", {}, ...[50, 75, 100, 125, 150, 200].map((v) =>
    h("option", { value: String(v) }, v === 100 ? "Normal" : `${v}%`)));
  sel.value = String(peer.permissions.pointer_speed || 100);
  sel.addEventListener("change", () => updatePerms(peer, { pointer_speed: Number(sel.value) }));
  return h("label", {}, "Pointer speed", sel);
}

function remoteSelect(peer) {
  const sel = h("select", {},
    h("option", { value: "Ask" }, "Ask me"),
    h("option", { value: "AlwaysAllow" }, "Always allow"),
    h("option", { value: "Deny" }, "Never"));
  sel.value = peer.permissions.remote_control;
  sel.addEventListener("change", () => updatePerms(peer, { remote_control: sel.value }));
  return h("label", {}, "May view & control", sel);
}

const QUALITIES = [
  [0, "Auto (from speed test)"],
  [4000, "Data saver · 4 Mbit/s"],
  [10000, "Balanced · 10 Mbit/s"],
  [25000, "High · 25 Mbit/s"],
  [50000, "Very high · 50 Mbit/s"],
  [100000, "Maximum · 100 Mbit/s"],
];

function viewSizeSelect(peer) {
  const sel = h("select", {},
    h("option", { value: "Fit" }, "Fit to window"),
    h("option", { value: "Actual" }, "Actual size (pixel for pixel)"));
  sel.value = peer.permissions.view_size || "Fit";
  sel.addEventListener("change", () => updatePerms(peer, { view_size: sel.value }));
  return h("label", { title: "Actual size shows every pixel of the other screen as one pixel here. Push the pointer against the window's edge to scroll." },
    "Size", sel);
}

function qualitySelect(peer) {
  const sel = h("select", {}, ...QUALITIES.map(([v, label]) => h("option", { value: String(v) }, label)));
  sel.value = String(peer.permissions.view_quality_kbps || 0);
  if (sel.value !== String(peer.permissions.view_quality_kbps || 0)) sel.value = "0";
  sel.addEventListener("change", () => updatePerms(peer, { view_quality_kbps: Number(sel.value) }));
  return h("label", { title: "Maximum suits a fast home network. Auto picks from the last speed test." }, "Quality", sel);
}

function fmtMbps(v) {
  return v >= 100 ? Math.round(v).toString() : v.toFixed(1);
}

function linkText(p) {
  if (state.testing.has(p.id)) return "Testing connection speed…";
  const l = p.link;
  if (!l) return "Connection speed not measured yet";
  return `↓ ${fmtMbps(l.down_mbps)} Mbit/s · ↑ ${fmtMbps(l.up_mbps)} Mbit/s · ${l.rtt_ms} ms`;
}

async function runSpeedTest(p) {
  state.testing.add(p.id);
  renderPeers();
  try {
    await invoke("speed_test", { peerId: p.id });
  } catch (e) {
    toast(`Speed test failed: ${e}`, 6000);
  }
  state.testing.delete(p.id);
  refresh();
}

// ------------------------------------------------------ arranging screens
// Screens are rectangles in each computer's pointer coordinates. A layout is
// the offset {dx, dy} that places the other computer's screens among ours.

const frames = (displays) => (displays || []).map((d) => d.frame).filter((f) => f && f.w > 0 && f.h > 0);

function bounds(rects) {
  const x0 = Math.min(...rects.map((r) => r.x)), y0 = Math.min(...rects.map((r) => r.y));
  const x1 = Math.max(...rects.map((r) => r.x + r.w)), y1 = Math.max(...rects.map((r) => r.y + r.h));
  return { x: x0, y: y0, w: x1 - x0, h: y1 - y0 };
}

// Next to one edge of ours, centred (how older versions placed it).
function besideEdge(edge, mine, theirs) {
  const l = bounds(mine), p = bounds(theirs);
  const cx = Math.round(l.x + (l.w - p.w) / 2 - p.x), cy = Math.round(l.y + (l.h - p.h) / 2 - p.y);
  switch (edge) {
    case "Left": return { dx: l.x - p.w - p.x, dy: cy };
    case "Top": return { dx: cx, dy: l.y - p.h - p.y };
    case "Bottom": return { dx: cx, dy: l.y + l.h - p.y };
    default: return { dx: l.x + l.w - p.x, dy: cy };
  }
}

const overlaps = (a, b) => a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
const clampNum = (v, lo, hi) => Math.min(Math.max(v, lo), hi);

// Move their screens to the nearest place where one of them touches one of
// ours along a side (sharing at least a quarter of the shorter side) and
// none of them overlap ours.
function snapLayout(mine, theirs, at) {
  let best = null;
  const consider = (dx, dy) => {
    dx = Math.round(dx); dy = Math.round(dy);
    const placed = theirs.map((t) => ({ ...t, x: t.x + dx, y: t.y + dy }));
    if (placed.some((t) => mine.some((m) => overlaps(t, m)))) return;
    const d = Math.hypot(dx - at.dx, dy - at.dy);
    if (!best || d < best.d) best = { dx, dy, d };
  };
  for (const m of mine) {
    for (const t of theirs) {
      const mh = Math.min(m.h, t.h) / 4, mw = Math.min(m.w, t.w) / 4;
      const dyFree = clampNum(at.dy, m.y - t.h + mh - t.y, m.y + m.h - mh - t.y);
      const dxFree = clampNum(at.dx, m.x - t.w + mw - t.x, m.x + m.w - mw - t.x);
      consider(m.x + m.w - t.x, dyFree); // right of m
      consider(m.x - t.w - t.x, dyFree); // left of m
      consider(dxFree, m.y + m.h - t.y); // below m
      consider(dxFree, m.y - t.h - t.y); // above m
    }
  }
  return best ? { dx: best.dx, dy: best.dy } : at;
}

let arranging = null;

function openArrange(p) {
  const mine = frames(state.displays), theirs = frames(p.displays);
  if (!mine.length || !theirs.length) return toast("Connect to it first, so Tether knows its screens");
  const perms = p.permissions;
  const start = perms.layout ? { ...perms.layout } : besideEdge(perms.kvm_edge || "Right", mine, theirs);
  arranging = { peer: p, mine, theirs, at: snapLayout(mine, theirs, start) };
  $("#arrange-help").textContent = `Drag ${p.name}'s screens to where they sit on your desk.`;
  $("#arrange-off").classList.toggle("hidden", !perms.kvm);
  // Room around our screens to drag theirs anywhere alongside.
  const m = bounds(mine), t = bounds(theirs);
  const area = $("#arrange-area");
  const world = { x: m.x - t.w - 40, y: m.y - t.h - 40, w: m.w + 2 * t.w + 80, h: m.h + 2 * t.h + 80 };
  $("#dlg-arrange").showModal();
  const box = area.getBoundingClientRect();
  const scale = Math.min(box.width / world.w, box.height / world.h);
  arranging.view = {
    scale,
    ox: (box.width - world.w * scale) / 2 - world.x * scale,
    oy: (box.height - world.h * scale) / 2 - world.y * scale,
  };
  drawArrange();
}

function drawArrange() {
  const { mine, theirs, at, view, peer } = arranging;
  const area = $("#arrange-area");
  area.replaceChildren();
  const place = (r, dx, dy, cls, label) => {
    const el = h("div", { class: `screen ${cls}`, title: label }, label);
    Object.assign(el.style, {
      left: `${view.ox + (r.x + dx) * view.scale}px`, top: `${view.oy + (r.y + dy) * view.scale}px`,
      width: `${r.w * view.scale}px`, height: `${r.h * view.scale}px`,
    });
    area.append(el);
    return el;
  };
  const names = (displays, i) => (displays.filter((d) => d.frame?.w > 0)[i] || {}).name || "";
  mine.forEach((r, i) => place(r, 0, 0, "mine", names(state.displays, i) || "This computer"));
  theirs.forEach((r, i) => {
    const el = place(r, at.dx, at.dy, "theirs", i === 0 ? peer.name : names(peer.displays, i));
    el.addEventListener("pointerdown", startDrag);
  });
}

function startDrag(e) {
  e.preventDefault();
  const area = $("#arrange-area");
  const from = { x: e.clientX, y: e.clientY, at: { ...arranging.at } };
  area.classList.add("dragging");
  const move = (ev) => {
    const k = arranging.view.scale;
    arranging.at = { dx: Math.round(from.at.dx + (ev.clientX - from.x) / k), dy: Math.round(from.at.dy + (ev.clientY - from.y) / k) };
    drawArrange();
  };
  const up = () => {
    window.removeEventListener("pointermove", move);
    window.removeEventListener("pointerup", up);
    area.classList.remove("dragging");
    arranging.at = snapLayout(arranging.mine, arranging.theirs, arranging.at);
    drawArrange();
  };
  window.addEventListener("pointermove", move);
  window.addEventListener("pointerup", up);
}

$("#arrange-cancel").addEventListener("click", () => $("#dlg-arrange").close());
$("#arrange-save").addEventListener("click", async () => {
  const { peer, at } = arranging;
  $("#dlg-arrange").close();
  await updatePerms(peer, { kvm: true, layout: { dx: at.dx, dy: at.dy }, kvm_edge: null });
  toast(`Keyboard & mouse shared with ${peer.name}`);
});
$("#arrange-off").addEventListener("click", async () => {
  $("#dlg-arrange").close();
  await updatePerms(arranging.peer, { kvm: false });
});

function kvmRow(p) {
  const on = p.permissions.kvm && (p.permissions.layout || p.permissions.kvm_edge);
  const ready = p.online && frames(p.displays).length > 0;
  return h("div", { class: "row" },
    h("span", { class: "grow" }, "Keyboard & mouse", h("span", { class: "small muted" }, on ? " · On" : " · Off")),
    h("button", { class: "small", disabled: !ready, title: ready ? "" : "Connect to it first", onclick: () => openArrange(p) },
      on ? "Arrange screens…" : "Set up…"));
}

// A link opens in the other computer's browser; other text lands on its clipboard.
function shareRow(p, online) {
  const input = h("input", { placeholder: "Link or text to send", disabled: !online });
  const send = async () => {
    const v = input.value.trim();
    if (!v) return;
    const link = /^https?:\/\/\S+$/i.test(v);
    await call("share", { peerId: p.id, item: link ? { Link: v } : { Text: v } },
      link ? `Opening the link on ${p.name}` : `Text copied on ${p.name}`);
    input.value = "";
  };
  input.addEventListener("keydown", (e) => { if (e.key === "Enter") send(); });
  return h("div", { class: "row" }, input, h("button", { class: "small", disabled: !online, onclick: send }, "Send"));
}

function peerCard(p) {
  const online = p.online;
  const status = state.pending.get(p.id) || "";
  const actions = h("div", { class: "actions" });
  if (p.viewing) {
    const waiting = p.view_pending || state.pending.has(p.id);
    actions.append(h("button", { onclick: () => call("stop_remote", { peerId: p.id }) }, waiting ? "Cancel" : "Stop viewing"));
  } else {
    actions.append(h("button", {
      class: "primary", disabled: !online,
      onclick: async () => {
        state.pending.set(p.id, "Waiting for the other computer to accept…");
        renderPeers();
        try { await invoke("start_remote", { peerId: p.id, display: null }); }
        catch (e) { state.pending.delete(p.id); renderPeers(); toast(String(e), 6000); }
      },
    }, "View screen"));
  }
  actions.append(
    h("button", { disabled: !online, onclick: () => pickAndSend(p) }, "Send files"),
    h("button", { disabled: !online, onclick: () => call("system_action", { peerId: p.id, action: "Lock" }) }, "Lock"),
    h("button", { disabled: !online, onclick: () => call("system_action", { peerId: p.id, action: "Sleep" }) }, "Sleep"),
  );
  if (!online && p.can_wake) {
    actions.append(h("button", { onclick: () => call("wake", { peerId: p.id }, `Wake signal sent to ${p.name}`) }, "Wake"));
  }

  // Offline: say why (when known) and offer ways back.
  const offline = online ? null : h("div", { class: "offline" },
    h("div", { class: "small muted" }, p.last_error ? `Last attempt: ${p.last_error}` : "Not connected. Tether keeps trying every few seconds."),
    h("div", { class: "row" },
      h("button", { class: "small", disabled: state.reconnecting.has(p.id), onclick: () => reconnect(p) },
        state.reconnecting.has(p.id) ? "Connecting…" : "Reconnect"),
      h("button", { class: "small ghost", onclick: () => openManual(p.last_addr) }, "Connect by address…")));

  const group = (title, cls, ...rows) => h("section", { class: `group ${cls}` },
    h("h4", {}, title), h("div", { class: "toggles" }, ...rows));

  const screen = group("When I view it", "g-view",
    qualitySelect(p),
    viewSizeSelect(p),
    permToggle(p, "view_privacy", "Cover its screen while I view it (Windows PCs)"),
    permToggle(p, "view_record", "Record what I view (saved to Recordings in the downloads folder)"),
    h("div", { class: "row speed" },
      h("span", { class: "small muted grow" }, linkText(p)),
      h("button", { class: "small", disabled: !online || state.testing.has(p.id), onclick: () => runSpeedTest(p) }, "Test speed")));

  const more = h("details", {},
    h("summary", {}, "What else this device may do"),
    h("div", { class: "groups" },
      group("Sharing", "g-share",
        permToggle(p, "clipboard", "Clipboard"),
        permToggle(p, "notifications", "Notifications"),
        permToggle(p, "files", "Accept files"),
        kvmRow(p),
        shortcutsSelect(p)),
      group("When it uses this computer", "g-host",
        remoteSelect(p),
        permToggle(p, "invert_scroll", "Reverse scrolling"),
        pointerSpeedSelect(p)),
      group("Media and links", "g-media",
        h("div", { class: "row buttons" },
          ...[["MediaTrackPrevious", "⏮", "Previous track"], ["MediaPlayPause", "⏯", "Play or pause"], ["MediaTrackNext", "⏭", "Next track"],
              ["AudioVolumeDown", "🔉", "Volume down"], ["AudioVolumeUp", "🔊", "Volume up"], ["AudioVolumeMute", "🔇", "Mute"]]
            .map(([key, label, title]) => h("button", { class: "small", title, disabled: !online,
              onclick: () => call("share", { peerId: p.id, item: { MediaKey: key } }) }, label))),
        shareRow(p, online),
        permToggle(p, "media", "May control media and volume here")),
      group("Power", "g-power",
        permToggle(p, "system_actions", "May lock / sleep / restart"),
        h("div", { class: "row buttons" },
          h("button", { class: "small", disabled: !online, onclick: () => confirmAction(p, "Restart") }, "Restart it"),
          h("button", { class: "small", disabled: !online, onclick: () => confirmAction(p, "Shutdown") }, "Shut it down"),
          h("button", { class: "small danger", onclick: () => unpair(p) }, "Unpair")))));

  const card = h("div", { class: "card", "data-peer": p.id },
    h("div", { class: "card-head" },
      h("span", { class: `dot ${online ? "on" : ""}` }),
      h("div", { class: "grow" },
        h("div", { class: "card-title" }, p.name),
        h("div", { class: "small muted" },
          [OS_NAMES[p.os], p.kvm_active ? "Keyboard & mouse linked" : online ? "Connected" : "Offline"].filter(Boolean).join(" · ")))),
    status ? h("div", { class: "status" }, status) : null,
    actions,
    offline,
    screen,
    more);
  return card;
}

function renderPeers() {
  const paired = state.peers.filter((p) => p.paired);
  const nearby = state.peers.filter((p) => !p.paired);
  // Keep open <details> open across re-renders.
  const open = new Set([...document.querySelectorAll(".card[open-details], .card details[open]")]
    .map((d) => d.closest(".card")?.dataset.peer));
  const box = $("#paired");
  box.replaceChildren(...paired.map(peerCard));
  box.querySelectorAll(".card").forEach((c) => { if (open.has(c.dataset.peer)) c.querySelector("details").open = true; });
  $("#no-paired").classList.toggle("hidden", paired.length > 0);

  $("#nearby").replaceChildren(...nearby.map((p) =>
    h("div", { class: "item" },
      h("div", { class: "grow" }, h("div", { class: "name" }, p.name), h("div", { class: "small muted" }, OS_NAMES[p.os] || "")),
      h("button", { onclick: () => askCode(p) }, "Pair"))));
  $("#no-nearby").classList.toggle("hidden", nearby.length > 0);
  $("#nearby-help").classList.toggle("hidden", nearby.length > 0 || !state.searchedLong);
}

async function confirmAction(p, action) {
  const verb = action === "Restart" ? "restart" : "shut down";
  if (confirm(`Really ${verb} ${p.name}? Unsaved work there may be lost.`)) {
    await call("system_action", { peerId: p.id, action });
  }
}

async function reconnect(p) {
  state.reconnecting.add(p.id);
  renderPeers();
  try {
    await invoke("reconnect", { peerId: p.id });
  } catch (e) {
    toast(`Couldn't reach ${p.name}: ${e}`, 6000);
  } finally {
    state.reconnecting.delete(p.id);
    refresh();
  }
}

async function unpair(p) {
  if (confirm(`Unpair ${p.name}? It will show up under Nearby, where you can pair it again with a new code.`)) {
    await call("unpair", { peerId: p.id });
    refresh();
  }
}

// ---------------------------------------------------------------- pairing
let pairTimer;
$("#btn-pair").addEventListener("click", openPairing);
async function openPairing() {
  const code = await call("open_pairing");
  showCode(code, 120);
}
function showCode(code, secs) {
  $("#pair-code").textContent = `${code.slice(0, 3)} ${code.slice(3)}`;
  const dlg = $("#dlg-pair");
  if (!dlg.open) dlg.showModal();
  const until = Date.now() + secs * 1000;
  clearInterval(pairTimer);
  const tick = () => {
    const left = Math.max(0, Math.round((until - Date.now()) / 1000));
    $("#pair-timer").textContent = left ? `Code expires in ${left}s` : "Code expired";
    if (!left) clearInterval(pairTimer);
  };
  tick();
  pairTimer = setInterval(tick, 1000);
}
$("#pair-close").addEventListener("click", () => { invoke("close_pairing"); $("#dlg-pair").close(); });

let codeTarget = null;
function askCode(p) {
  codeTarget = p;
  $("#code-title").textContent = `Pair with ${p.name}`;
  $("#code-input").value = "";
  $("#code-error").textContent = "";
  $("#dlg-code").showModal();
  $("#code-input").focus();
}
$("#code-cancel").addEventListener("click", () => $("#dlg-code").close());
$("#code-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const code = $("#code-input").value.replace(/\D/g, "");
  if (code.length !== 6) { $("#code-error").textContent = "The code has 6 digits."; return; }
  $("#code-ok").disabled = true;
  try {
    const name = await invoke("pair", { target: codeTarget.id, code });
    $("#dlg-code").close();
    toast(`Paired with ${name}`);
    refresh();
  } catch (err) {
    $("#code-error").textContent = String(err);
  } finally {
    $("#code-ok").disabled = false;
  }
});

function openManual(addr) {
  $("#manual-error").textContent = "";
  if (addr) $("#manual-addr").value = addr;
  $("#dlg-manual").showModal();
}
$("#btn-manual").addEventListener("click", () => {
  openManual();
});
$("#manual-cancel").addEventListener("click", () => $("#dlg-manual").close());
$("#manual-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const addr = $("#manual-addr").value.trim();
  const code = $("#manual-code").value.replace(/\D/g, "");
  try {
    if (code) await invoke("pair", { target: addr, code });
    else await invoke("connect", { addr });
    $("#dlg-manual").close();
    toast("Connected");
    refresh();
  } catch (err) {
    $("#manual-error").textContent = String(err);
  }
});

// ---------------------------------------------------------------- files
async function pickAndSend(p) {
  const dialog = T.dialog;
  const opts = { multiple: true, title: `Send files to ${p.name}` };
  const picked = dialog ? await dialog.open(opts) : await invoke("plugin:dialog|open", { options: opts });
  const paths = Array.isArray(picked) ? picked : picked ? [picked] : [];
  if (paths.length) sendPaths(p, paths);
}

async function sendPaths(p, paths) {
  await call("send_files", { peerId: p.id, paths }, `Sending ${paths.length} file${paths.length > 1 ? "s" : ""} to ${p.name}`);
}

// Drag files onto a device card to send them.
(async () => {
  const wv = T.webview?.getCurrentWebview?.();
  if (!wv) return;
  const cardAt = (pos) => {
    const r = window.devicePixelRatio || 1;
    return document.elementFromPoint(pos.x / r, pos.y / r)?.closest(".card");
  };
  const clear = () => document.querySelectorAll(".card.drop").forEach((c) => c.classList.remove("drop"));
  await wv.onDragDropEvent((e) => {
    const { type, position, paths } = e.payload;
    clear();
    if (type === "over" || type === "enter") cardAt(position)?.classList.add("drop");
    if (type === "drop") {
      const card = cardAt(position);
      const peer = card && state.peers.find((p) => p.id === card.dataset.peer);
      if (peer && peer.online) sendPaths(peer, paths);
      else if (peer) toast(`${peer.name} is offline`);
    }
  });
})();

function renderTransfers() {
  const items = [...state.transfers.values()].reverse();
  $("#transfers").replaceChildren(...items.map((t) => {
    const pct = t.total ? Math.round((t.done / t.total) * 100) : 0;
    const peer = state.peers.find((p) => p.id === t.peer_id)?.name || "device";
    const status = t.error ? h("span", { class: "bad small" }, t.error)
      : t.finished ? h("span", { class: "ok small" }, "Done")
      : h("span", { class: "small muted" }, `${fmtBytes(t.done)} of ${fmtBytes(t.total)}`);
    const row = h("div", { class: "item" },
      h("div", { class: "grow" },
        h("div", { class: "name" }, `${t.incoming ? "From" : "To"} ${peer}: ${t.name}`),
        t.finished ? null : h("div", { class: "bar" }, h("div", { style: `width:${pct}%` }))),
      status);
    if (t.finished && t.incoming && t.path && T.opener) {
      row.append(h("button", { class: "small", onclick: () => T.opener.revealItemInDir(t.path) }, "Show"));
    }
    return row;
  }));
  $("#no-transfers").classList.toggle("hidden", items.length > 0);
}
$("#btn-open-downloads").addEventListener("click", () => T.opener?.openPath(state.settings.download_dir));

// ---------------------------------------------------------------- banners
function renderBanners() {
  const box = $("#banners");
  box.replaceChildren();
  for (const [peerId, name] of state.hosting) {
    box.append(h("div", { class: "banner" },
      h("span", {}, `🖥 ${name} is viewing and controlling this computer.`),
      h("button", { onclick: () => call("stop_hosting", { peerId }) }, "Stop sharing")));
  }
  if (state.update) {
    const u = state.update;
    box.append(h("div", { class: "banner info update" },
      h("div", { class: "row wrap" },
        h("span", { class: "grow" }, u.status || `Tether ${u.version} is available (you have ${u.current}).`),
        u.installing ? "" : h("div", { class: "row" },
          h("button", { class: "small primary", onclick: installUpdate }, u.failed ? "Try again" : "Install and restart"),
          u.failed
            ? h("button", { class: "small ghost", onclick: () => openRelease(u.url) }, "Download page")
            : h("button", { class: "small ghost", onclick: () => { localStorage.setItem("skipVersion", u.version); state.update = null; renderBanners(); } }, "Skip this version"))),
      whatsNew(u)));
  }
  if (state.os === "MacOs" && state.macAccess === false && state.peers.some((p) => p.paired)) {
    box.append(h("div", { class: "banner info" },
      h("span", { class: "grow" }, state.macAccessFixing
        ? "Switch Tether on in the Accessibility list macOS opened (if it's already on, remove it with − and add it again). Other devices can then control this Mac."
        : "Your other devices can see this Mac but can't control it: macOS needs Accessibility for Tether."),
      h("button", { class: "small primary", onclick: async () => {
        await call("fix_mac_permission", { kind: "accessibility" });
        state.macAccessFixing = true;
        renderBanners();
      } }, state.macAccessFixing ? "Open again" : "Fix")));
  }
  if (state.audioSilent) {
    box.append(h("div", { class: "banner info" },
      h("span", { class: "grow" }, "Your other device is getting only silence from this Mac. If sound is playing, switch Tether on under System Audio Recording in Privacy & Security."),
      h("div", { class: "row" },
        h("button", { class: "small primary", onclick: () => call("open_privacy_settings", { pane: "screen" }) }, "Open settings"),
        h("button", { class: "small ghost", onclick: () => { state.audioSilent = false; renderBanners(); } }, "Dismiss"))));
  }
  if (state.firewallOk === false && !state.firewallDismissed) {
    box.append(h("div", { class: "banner info" },
      h("span", {}, "Windows Firewall may block your other devices from finding this PC."),
      h("div", { class: "row" },
        h("button", { class: "small primary", onclick: allowFirewall }, "Allow Tether"),
        h("button", { class: "small ghost", onclick: () => { state.firewallDismissed = true; renderBanners(); } }, "Not now"))));
  }
  if (state.notifyWarning) {
    const { status, detail } = state.notifyWarning;
    box.append(h("div", { class: "banner info" },
      h("span", { class: "small" }, `Notification sync: ${detail || status}`),
      h("button", { class: "small ghost", onclick: () => { state.notifyWarning = null; renderBanners(); } }, "Dismiss")));
  }
}

// ---------------------------------------------------------------- remote requests
let remoteQueue = [];
function nextRemote() {
  const dlg = $("#dlg-remote");
  if (dlg.open || !remoteQueue.length) return;
  const r = remoteQueue[0];
  $("#remote-name").textContent = r.name;
  $("#remote-always-name").textContent = r.name;
  $("#remote-always").checked = false;
  dlg.showModal();
}
function answerRemote(accept) {
  const r = remoteQueue.shift();
  const always = $("#remote-always").checked;
  $("#dlg-remote").close();
  if (r) {
    if (accept && always) {
      const peer = state.peers.find((p) => p.id === r.peer_id);
      if (peer?.permissions) updatePerms(peer, { remote_control: "AlwaysAllow" });
    }
    invoke("answer_remote", { requestId: r.request_id, accept });
  }
  nextRemote();
}
$("#remote-allow").addEventListener("click", () => answerRemote(true));
$("#remote-deny").addEventListener("click", () => answerRemote(false));

// ---------------------------------------------------------------- settings
function fillSettings() {
  const f = $("#settings");
  if (document.activeElement && f.contains(document.activeElement)) return;
  const s = state.settings;
  f.device_name.value = s.device_name;
  f.download_dir.value = s.download_dir;
  f.remote_fps.value = String(s.remote_fps);
  f.muted_apps.value = s.muted_apps.join("\n");
  f.clipboard_files_max_mb.value = String(s.clipboard_files_max_mb ?? 500);
  f.drag_files.checked = s.drag_files ?? true;
  f.kvm_cross_modifier.value = s.kvm_cross_modifier ?? "none";
  f.kvm_block_corners.checked = s.kvm_block_corners ?? false;
  f.kvm_fullscreen_guard.checked = s.kvm_fullscreen_guard ?? true;
  f.keep_awake.checked = s.keep_awake ?? true;
  f.lid_closed_mode.checked = s.lid_closed_mode ?? false;
  f.lid_closed_mode.closest("label").classList.toggle("hidden", state.os !== "MacOs");
  f.share_audio.checked = s.share_audio ?? true;
  f.play_remote_audio.checked = s.play_remote_audio ?? true;
  f.on_kvm_enter.value = s.on_kvm_enter ?? "";
  f.on_kvm_leave.value = s.on_kvm_leave ?? "";
}
$("#settings").addEventListener("submit", async (e) => {
  e.preventDefault();
  const f = e.target;
  const settings = {
    ...state.settings,
    clipboard_files_max_mb: Number(f.clipboard_files_max_mb.value),
    drag_files: f.drag_files.checked,
    kvm_cross_modifier: f.kvm_cross_modifier.value,
    kvm_block_corners: f.kvm_block_corners.checked,
    kvm_fullscreen_guard: f.kvm_fullscreen_guard.checked,
    keep_awake: f.keep_awake.checked,
    share_audio: f.share_audio.checked,
    play_remote_audio: f.play_remote_audio.checked,
    on_kvm_enter: f.on_kvm_enter.value.trim(),
    on_kvm_leave: f.on_kvm_leave.value.trim(),
    device_name: f.device_name.value.trim(),
    download_dir: f.download_dir.value.trim(),
    remote_fps: Number(f.remote_fps.value),
    muted_apps: f.muted_apps.value.split("\n").map((s) => s.trim()).filter(Boolean),
  };
  // Lid closed: the first time, macOS asks for the password to install
  // the one rule that lets Tether switch lid-close sleep off.
  settings.lid_closed_mode = f.lid_closed_mode.checked;
  if (settings.lid_closed_mode && !state.settings.lid_closed_mode && !(await invoke("lid_switch_installed"))) {
    try {
      await invoke("install_lid_switch");
    } catch (err) {
      settings.lid_closed_mode = false;
      f.lid_closed_mode.checked = false;
      if (String(err) !== "cancelled") toast("Couldn't set up lid-closed use: " + err, 8000);
    }
  }
  await call("save_settings", { settings });
  $("#saved").textContent = "Saved. Other devices see the new name after reconnecting.";
  refresh();
});
(async () => {
  const a = T.autostart;
  if (!a) return $("#autostart").closest("label").classList.add("hidden");
  $("#autostart").checked = await a.isEnabled();
  $("#autostart").addEventListener("change", (e) => (e.target.checked ? a.enable() : a.disable()));
})();

async function renderPermissions() {
  const s = await invoke("permission_status");
  const row = (label, ok, pane, hint) =>
    h("div", { class: "item" },
      h("div", { class: "grow" }, h("div", {}, label), h("div", { class: "small muted" }, hint)),
      ok ? h("span", { class: "ok small" }, "Allowed")
        : h("button", { class: "small", onclick: () => call("open_privacy_settings", { pane }) }, "Open settings"));
  const mac = state.os === "MacOs";
  const rows = [];
  if (mac) {
    rows.push(
      macRow("screen", "Screen & System Audio Recording", s.screen_recording, "Lets other devices see this screen."),
      macRow("accessibility", "Accessibility", s.accessibility, "Lets other devices control this computer, and the shared keyboard & mouse."));
  }
  if (mac) {
    rows.push(h("div", { class: "item" },
      h("div", { class: "grow" }, h("div", {}, "Local Network"),
        h("div", { class: "small muted" }, "Lets Tether find and connect to your other devices. Make sure Tether is switched on in this list.")),
      h("button", { class: "small", onclick: () => call("open_privacy_settings", { pane: "localnetwork" }) }, "Open settings")));
  }
  if (state.firewallOk === false) rows.push(firewallRow());
  if (state.notifyProblem) {
    rows.push(row(mac ? "Full Disk Access (notifications)" : "Notification access", false, mac ? "files" : "notifications",
      state.notifyProblem));
  }
  if (!rows.length) rows.push(h("p", { class: "muted small" }, "Nothing else is needed on this computer."));
  $("#perms").replaceChildren(...rows);
}

// ---------------------------------------------------------------- macOS permissions
// macOS remembers these per app build, and these builds aren't signed with a
// fixed certificate, so after an update the switch can be on for the old
// build only. "Fix" clears Tether's entry and asks again.
const macFixed = new Set();

function macRow(kind, label, ok, hint) {
  let action;
  if (ok) {
    action = h("span", { class: "ok small" }, "Allowed");
  } else if (macFixed.has(kind)) {
    action = h("button", { class: "small primary", onclick: () => invoke("restart_app") }, "Restart Tether");
    hint = "Switch Tether on in the list macOS opened, then restart Tether so it takes effect.";
  } else {
    action = h("button", { class: "small primary", onclick: async () => {
      await call("fix_mac_permission", { kind });
      macFixed.add(kind);
      renderPermissions();
    } }, "Fix");
    hint += " Already switched on? macOS keeps this per app version: Fix asks again for this version.";
  }
  return h("div", { class: "item" },
    h("div", { class: "grow" }, h("div", {}, label), h("div", { class: "small muted" }, hint)),
    action);
}

// ---------------------------------------------------------------- firewall (Windows)
function firewallRow() {
  return h("div", { class: "item" },
    h("div", { class: "grow" }, h("div", {}, "Windows Firewall"),
      h("div", { class: "small muted" }, "Windows Firewall may stop your other devices from finding and connecting to this PC.")),
    h("button", { class: "small primary", onclick: allowFirewall }, "Allow Tether"));
}

async function allowFirewall() {
  try {
    const ok = await invoke("allow_firewall");
    state.firewallOk = ok;
    toast(ok ? "Tether is allowed through Windows Firewall" : "The firewall rule could not be added", 5000);
  } catch (e) {
    toast(String(e), 6000);
  }
  renderBanners();
  renderPermissions();
}

// Accessibility on a Mac can be switched off at any time: keep checking.
async function checkMacAccess() {
  if (state.os !== "MacOs") return;
  const s = await invoke("permission_status").catch(() => null);
  if (!s) return;
  const was = state.macAccess;
  state.macAccess = !!s.accessibility;
  if (state.macAccess) state.macAccessFixing = false;
  if (was !== state.macAccess) renderBanners();
}
setInterval(checkMacAccess, 5000);

async function checkFirewall() {
  state.firewallOk = await invoke("firewall_status").catch(() => null);
  renderBanners();
}

// ---------------------------------------------------------------- nearby help
// Discovery usually answers within a few seconds; after a while, explain.
setTimeout(() => { state.searchedLong = true; renderPeers(); }, 10000);
$("#help-manual").addEventListener("click", () => $("#btn-manual").click());
$("#btn-log").addEventListener("click", async () => {
  const p = await invoke("log_path");
  if (p && T.opener) T.opener.revealItemInDir(p);
  else toast("No log file");
});

// ---------------------------------------------------------------- events
T.event.listen("ui", (e) => { if (e.payload === "open-pairing") openPairing(); });
T.event.listen("agent", ({ payload: ev }) => {
  switch (ev.type) {
    case "peers_changed":
      refresh();
      break;
    case "pairing_code":
      showCode(ev.code, ev.expires_in_secs);
      break;
    case "pairing_closed":
      $("#dlg-pair").close();
      break;
    case "paired":
      toast(`Paired with ${ev.name}`);
      refresh();
      break;
    case "pairing_failed":
      if ($("#dlg-pair").open) toast(`Pairing attempt failed: ${ev.reason}`);
      break;
    case "remote_request":
      remoteQueue.push(ev);
      nextRemote();
      break;
    case "hosting":
      if (ev.active) state.hosting.set(ev.peer_id, ev.name);
      else state.hosting.delete(ev.peer_id);
      renderBanners();
      break;
    case "remote_request_closed": {
      const i = remoteQueue.findIndex((r) => r.request_id === ev.request_id);
      if (i === 0 && $("#dlg-remote").open) { remoteQueue.shift(); $("#dlg-remote").close(); nextRemote(); }
      else if (i >= 0) remoteQueue.splice(i, 1);
      break;
    }
    case "viewing":
      state.pending.delete(ev.peer_id);
      if (!ev.active && ev.reason && ev.reason !== "stopped" && ev.reason !== "viewer window closed") {
        const mac = /screen recording|produced no frames/i.test(ev.reason);
        toast(mac ? `${ev.reason}. On the Mac, open Tether → Settings and click Fix next to Screen Recording.` : ev.reason, mac ? 10000 : 3500);
      }
      refresh();
      break;
    case "file_progress": {
      const t = state.transfers.get(ev.transfer_id) || {};
      state.transfers.set(ev.transfer_id, { ...t, ...ev });
      renderTransfers();
      break;
    }
    case "file_finished": {
      const t = state.transfers.get(ev.transfer_id) || { done: 0, total: 0 };
      state.transfers.set(ev.transfer_id, { ...t, ...ev, finished: true });
      renderTransfers();
      if (ev.error) toast(`${ev.name}: ${ev.error}`, 6000);
      else if (ev.incoming && ev.name.startsWith("Clipboard: ")) toast(`Ready to paste: ${ev.name.slice(11)}`);
      else if (ev.incoming) toast(`Received ${ev.name}`);
      break;
    }
    case "notifications_status":
      state.notifyWarning = ev.status === "running" ? null : ev;
      renderBanners();
      break;
    case "system_action_result":
      if (!ev.ok) toast(ev.error || "The other computer refused", 6000);
      break;
    case "kvm":
      refresh();
      break;
    case "shared":
      toast(ev.what === "link" ? `${ev.name} opened a link: ${ev.text}` : `${ev.name} sent text, now on the clipboard: ${ev.text}`, 5000);
      break;
    case "audio_silent":
      state.audioSilent = true;
      renderBanners();
      break;
    case "kvm_locked":
      toast(ev.locked ? "Pointer locked to this computer (Ctrl+Alt+L to unlock)" : "Pointer unlocked");
      break;
    case "error":
      toast(ev.message, 6000);
      break;
  }
});

// ---------------------------------------------------------------- updates
const RELEASES_API = "https://api.github.com/repos/ham-sandwitch/Tether/releases/latest";
const DAY = 24 * 60 * 60 * 1000;

// Compare "1.2.3" style versions; a pre-release suffix sorts before the release.
function cmpVersion(a, b) {
  const parse = (v) => {
    const [core, pre] = v.replace(/^v/, "").split("-", 2);
    return { nums: core.split(".").map((n) => parseInt(n, 10) || 0), pre };
  };
  const x = parse(a), y = parse(b);
  for (let i = 0; i < Math.max(x.nums.length, y.nums.length); i++) {
    const d = (x.nums[i] || 0) - (y.nums[i] || 0);
    if (d) return Math.sign(d);
  }
  if (x.pre === y.pre) return 0;
  if (!x.pre) return 1;
  if (!y.pre) return -1;
  return x.pre < y.pre ? -1 : 1;
}

function openRelease(url) {
  if (T.opener?.openUrl) T.opener.openUrl(url);
  else invoke("plugin:opener|open_url", { url });
}

// Notes for every release newer than `current` (newest first), from the
// release pages. Only the written notes, not the commit list below them.
async function releaseNotes(current, latest) {
  let releases = [latest];
  try {
    const r = await fetch(RELEASES_API.replace(/\/latest$/, "?per_page=15"), { cache: "no-store", headers: { Accept: "application/vnd.github+json" } });
    if (r.ok) releases = await r.json();
  } catch { /* the latest release's notes are enough */ }
  return releases
    .filter((r) => !r.draft && !r.prerelease)
    .map((r) => ({ version: String(r.tag_name || "").replace(/^v/, ""), body: String(r.body || "").split("<details>")[0].trim() }))
    .filter((r) => r.version && cmpVersion(r.version, current) > 0)
    .sort((a, b) => cmpVersion(b.version, a.version));
}

// A small, safe subset of Markdown: "## " headings, "- " bullets, **bold**
// and `code`. Built as DOM nodes, never as HTML.
function inlineMd(text) {
  const out = [];
  const re = /\*\*([^*]+)\*\*|`([^`]+)`/g;
  let last = 0, m;
  while ((m = re.exec(text))) {
    if (m.index > last) out.push(text.slice(last, m.index));
    out.push(m[1] != null ? h("b", {}, m[1]) : h("code", {}, m[2]));
    last = re.lastIndex;
  }
  if (last < text.length) out.push(text.slice(last));
  return out;
}
function renderMd(md) {
  const box = h("div", { class: "notes" });
  let list = null;
  for (const raw of md.split(/\r?\n/)) {
    const line = raw.trim();
    if (!line) { list = null; continue; }
    if (line.startsWith("- ") || line.startsWith("* ")) {
      if (!list) { list = h("ul"); box.append(list); }
      list.append(h("li", {}, inlineMd(line.slice(2))));
    } else if (line.startsWith("#")) {
      list = null;
      box.append(h("div", { class: "notes-h" }, inlineMd(line.replace(/^#+\s*/, ""))));
    } else {
      list = null;
      box.append(h("p", {}, inlineMd(line)));
    }
  }
  return box;
}
function whatsNew(u) {
  if (!u.notes?.length) return null;
  const d = h("details", { class: "whats-new" }, h("summary", {}, "What's new"));
  for (const n of u.notes) {
    if (u.notes.length > 1) d.append(h("div", { class: "notes-h" }, `Tether ${n.version}`));
    d.append(n.body ? renderMd(n.body) : h("p", { class: "muted" }, "No notes for this version."));
  }
  if (state.whatsNewOpen) d.open = true;
  d.addEventListener("toggle", () => { state.whatsNewOpen = d.open; });
  return d;
}

// Download, verify, install and restart, all inside the app (the updater
// checks the download against the signing key built into Tether).
async function installUpdate() {
  const u = state.update;
  if (!u || u.installing) return;
  Object.assign(u, { installing: true, failed: false, status: `Downloading Tether ${u.version}…` });
  renderBanners();
  try {
    await invoke("install_update");
    // On success the app restarts and this line is never reached.
  } catch (e) {
    Object.assign(u, { installing: false, failed: true, status: `Couldn't install the update: ${e}` });
    renderBanners();
  }
}

T.event.listen("update-progress", ({ payload: p }) => {
  const u = state.update;
  if (!u?.installing) return;
  const mb = (n) => (n / 1048576).toFixed(1);
  u.status = p.total
    ? (p.downloaded >= p.total ? "Installing… Tether will restart by itself." : `Downloading Tether ${u.version}… ${Math.floor(100 * p.downloaded / p.total)}%`)
    : `Downloading Tether ${u.version}… ${mb(p.downloaded)} MB`;
  renderBanners();
});

async function checkForUpdate(manual) {
  const status = $("#update-status");
  if (manual) status.textContent = "Checking…";
  try {
    const current = await T.app.getVersion();
    const r = await fetch(RELEASES_API, { cache: "no-store", headers: { Accept: "application/vnd.github+json" } });
    localStorage.setItem("lastUpdateCheck", String(Date.now()));
    if (r.status === 404) {
      status.textContent = `You have ${current}. GitHub shows no releases here (is the repository private?).`;
      return;
    }
    if (!r.ok) throw new Error(`GitHub answered ${r.status}`);
    const rel = await r.json();
    const version = String(rel.tag_name || "").replace(/^v/, "");
    if (version && cmpVersion(version, current) > 0) {
      status.textContent = `Version ${version} is available.`;
      if (manual || localStorage.getItem("skipVersion") !== version) {
        state.update = { version, current, url: rel.html_url, notes: await releaseNotes(current, rel) };
        renderBanners();
      }
    } else {
      status.textContent = `You have the latest version (${current}).`;
    }
  } catch (e) {
    status.textContent = manual ? `Could not check for updates: ${e.message || e}` : "";
  }
}

const autoUpdate = $("#auto-update");
autoUpdate.checked = localStorage.getItem("autoUpdate") !== "off";
autoUpdate.addEventListener("change", () => localStorage.setItem("autoUpdate", autoUpdate.checked ? "on" : "off"));
$("#btn-check-update").addEventListener("click", () => checkForUpdate(true));

function maybeCheckForUpdate() {
  const last = Number(localStorage.getItem("lastUpdateCheck") || 0);
  if (autoUpdate.checked && Date.now() - last > DAY) checkForUpdate(false);
}
setTimeout(maybeCheckForUpdate, 5000);
setInterval(maybeCheckForUpdate, 60 * 60 * 1000);

refresh();
renderTransfers();
checkFirewall();
setTimeout(checkMacAccess, 800);
