"use strict";

const $ = id => document.getElementById(id);
const player = document.querySelector("video");
const clamp = (n, min = 0, max = 1) => Math.min(max, Math.max(min, n));
const time = new Intl.DateTimeFormat(undefined, {hour: "2-digit", minute: "2-digit", second: "2-digit"});
const date = new Intl.DateTimeFormat(undefined, {month: "short", day: "numeric"});
const timestamp = seconds => `${date.format(Math.round(seconds * 1000))} · ${time.format(Math.round(seconds * 1000))}`;
const preciseTime = new Intl.DateTimeFormat(undefined, {
  hour: "2-digit", minute: "2-digit", second: "2-digit", fractionalSecondDigits: 3
});
const slider = $("timeline");
let timeline, scrub;
let session = null, epoch = 0, tiles = [], focusTile = null, editor = null;
let noticeTimer, clockTimer, eventRequest, selectedEvent, activeClip, accessCheck;
let eventAt = null;
let activityOn = false, activityRequest, activityTimer, highlightTimer;
let zoneTest = null;

function notice(text) {
  clearTimeout(noticeTimer);
  $("notice").textContent = text;
  $("notice").hidden = false;
  noticeTimer = setTimeout(() => { $("notice").hidden = true; }, 2500);
}

// Ignore late responses after a sign-out or a change of account.
async function api(path, {body, method = "GET", controller = new AbortController(), jpeg = false,
                         tagged = false, ifMatch, timeout = jpeg ? 3000 : 12000} = {}) {
  const start = epoch;
  const timer = setTimeout(() => controller.abort(), timeout);
  try {
    const headers = body ? {"Content-Type": "application/json"} : {};
    if (ifMatch) headers["If-Match"] = ifMatch;
    const response = await fetch("/api" + path, {
      method, mode: "same-origin", credentials: "same-origin", redirect: "error",
      cache: "no-store", signal: controller.signal, headers,
      body: body ? JSON.stringify(body) : undefined
    });
    if (response.status === 401 && session && start === epoch) signIn("Session expired. Sign in again.");
    if (!response.ok) throw new Error(String(response.status));
    let value = null;
    if (response.status !== 204 && method !== "HEAD") {
      value = jpeg ? await response.blob() : await response.json();
    }
    if (start !== epoch) throw new Error("Session changed");
    return tagged ? {value, etag: response.headers.get("ETag")} : value;
  } finally {
    clearTimeout(timer);
  }
}

function segment(id) {
  if (!id || id === "." || id === "..") throw new Error("Invalid identifier");
  return encodeURIComponent(id);
}
const cameraPath = id => "/cameras/" + segment(id);

function signIn(message = "") {
  epoch++;
  session = null;
  focusTile = null;
  editor = null;
  syncZoneTest();
  activityOn = false;
  $("activity-dialog").close();
  clearJump();
  setEventAt(null);
  $("activity-list").replaceChildren();
  syncActivity();
  clearTimeout(clockTimer);
  leaveFullscreen();
  tiles.forEach(stopPreview);
  tiles = [];
  stopEvents();
  selectView("empty");
  $("app").hidden = true;
  $("wall").replaceChildren();
  $("camera").replaceChildren();
  $("username").textContent = $("editor-camera").textContent = "";
  $("welcome").hidden = false;
  $("login").reset();
  $("key").type = "password";
  $("reveal").setAttribute("aria-pressed", "false");
  $("retry-logout").hidden = true;
  $("credentials").hidden = $("credentials").disabled = false;
  $("login-message").textContent = message;
  document.title = "Kestrel";
}

async function openSession() {
  try {
    session = await api("/cameras");
    $("welcome").hidden = true;
    $("app").hidden = false;
    $("sample").hidden = !session.sample;
    $("username").textContent = session.username;
    const live = session.cameras.filter(c => c.live);
    $("activity-controls").hidden = session.sample || !live.length;
    $("activity-label").textContent = session.motion_only ? "Motion" : "Recorder";
    $("activity-title").textContent = session.motion_only ? "Motion highlights" : "Recorder status";
    $("activity-help").hidden = !session.motion_only;
    $("show-activity").title = session.motion_only
      ? "Show recorder status and recent motion on this wall" : "Show recorder status on this wall";
    $("show-activity").setAttribute("aria-label", $("activity-label").textContent);
    $("activity-options").title = session.motion_only ? "Recorder status and motion highlights" : "Recorder status";
    $("activity-options").setAttribute("aria-label", $("activity-options").title);
    const history = session.cameras.filter(c => c.events);
    $("live-tab").hidden = !live.length;
    $("events-tab").hidden = !history.length;
    $("empty").hidden = Boolean(live.length || history.length);
    $("editor").hidden = $("notice").hidden = true;
    $("live-tab").disabled = $("events-tab").disabled = false;
    tiles = live.map(makeTile);
    for (const c of history) $("camera").add(new Option(c.name, c.id));
    if (live.length) showWall();
    else if (history.length) showEvents();
    else selectView("empty");
  } catch (error) {
    signIn(error.message === "401" ? "" : "Couldn’t reach Kestrel. Check your connection.");
  }
}

$("login").onsubmit = async event => {
  event.preventDefault();
  if ($("credentials").disabled) return;
  const body = {username: $("account").value.trim(), key: $("key").value};
  $("credentials").disabled = true;
  $("login-message").textContent = "Signing in…";
  try {
    await api("/login", {method: "POST", body});
    await openSession();
  } catch (error) {
    $("credentials").disabled = false;
    $("login-message").textContent = error.message === "401" ? "Check the account name and access key."
      : error.message === "429" ? "Too many attempts. Try again later." : "Unable to sign in. Try again.";
  } finally {
    $("key").value = "";
  }
};
$("reveal").onclick = () => {
  const show = $("key").type === "password";
  $("key").type = show ? "text" : "password";
  $("reveal").setAttribute("aria-pressed", String(show));
};
// Keep only a flag in this tab. Reloading after a failed sign-out must not
// silently open the wall with a still-valid cookie.
const logoutFlag = "kestrel-logout-pending";
function logoutPending() {
  if (history.state?.[logoutFlag]) return true;
  try { return sessionStorage.getItem(logoutFlag) === "1"; }
  catch { return false; }
}

function markLogout(pending) {
  try {
    if (pending) sessionStorage.setItem(logoutFlag, "1");
    else sessionStorage.removeItem(logoutFlag);
    if (!history.state?.[logoutFlag]) return;
  } catch { /* Private browsing can block tab storage. */ }
  try { history.replaceState({[logoutFlag]: pending}, ""); }
  catch { /* This page can still retry without either persistence mechanism. */ }
}

function retryLogout() {
  $("login-message").textContent = "Couldn’t confirm sign-out. Reconnect and retry.";
  $("credentials").hidden = $("credentials").disabled = true;
  $("retry-logout").hidden = false;
  $("retry-logout").focus();
}

$("logout").onclick = $("retry-logout").onclick = async () => {
  markLogout(true);
  signIn("Signing out…");
  $("credentials").hidden = $("credentials").disabled = true;
  try {
    await api("/logout", {method: "POST", body: {}});
  } catch {
    return retryLogout();
  }
  markLogout(false);
  $("login-message").textContent = "";
  $("credentials").hidden = $("credentials").disabled = false;
  $("account").focus();
};

function selectView(view) {
  $("notice").hidden = true;
  const returning = view === "events" && tiles.length > 0;
  const label = returning && focusTile ? "Live" : "Wall";
  $("live-label").textContent = $("return-label").textContent = label;
  $("live-tab").querySelector("use").setAttribute("href", returning && focusTile ? "#left" : "#grid");
  $("return-key").hidden = !returning;
  $("live-tab").title = returning ? "Back to " + (focusTile?.camera.name || "the wall") + " (Esc)" : "Camera wall";
  if (returning) $("live-tab").setAttribute("aria-keyshortcuts", "Escape");
  else $("live-tab").removeAttribute("aria-keyshortcuts");
  $("events-tab").title = view === "live" && focusTile?.camera.events
    ? "Open events for " + focusTile.camera.name + " (E)" : "Open events (E)";
  for (const name of ["live", "events"]) {
    $(name === "live" ? "live" : "history").hidden = view !== name;
    $(name + "-tab").setAttribute("aria-current", view === name ? "page" : "false");
  }
}

// Canvas dimensions match the source. CSS object-fit preserves its aspect ratio.
function makeTile(camera) {
  const button = $("camera-tile").content.firstElementChild.cloneNode(true);
  const canvas = button.querySelector("canvas");
  button.querySelector(".camera-name").textContent = camera.name;
  const tile = {button, canvas, camera, context: canvas.getContext("2d"), zoom: 1, x: 0, y: 0,
                highlight: true, stateLabel: button.querySelector(".recorder-state")};
  button.onclick = () => {
    if (!editor) showWall(focusTile ? null : tile);
  };
  button.addEventListener("wheel", event => {
    if (editor || event.ctrlKey || event.metaKey || event.altKey) return;
    if (event.shiftKey && !focusTile) {
      // Some browsers turn Shift + wheel into a horizontal delta.
      const wall = $("wall");
      const unit = event.deltaMode === 2 ? wall.clientHeight : event.deltaMode === 1 ? 16 : 1;
      event.preventDefault();
      wall.scrollTop += (event.deltaY || event.deltaX) * unit;
      return;
    }
    if (!tile.bitmap || !event.deltaY) return;
    event.preventDefault();
    zoom(tile, tile.zoom * (event.deltaY < 0 ? 1.25 : 0.8), point(tile.canvas, event));
  }, {passive: false});
  button.onpointerdown = event => beginZone(tile, event);
  button.onpointermove = event => moveZone(tile, event);
  button.onpointerup = event => finishZone(tile, event);
  button.onpointercancel = button.onlostpointercapture = event => {
    if (editor?.drag?.id === event.pointerId) cancelZoneDrag();
  };
  button.oncontextmenu = event => { if (editor) event.preventDefault(); };
  $("wall").append(button);
  return tile;
}

function showWall(tile = null) {
  if (editor || !tiles.length) return;
  const previous = focusTile;
  focusTile = tile;
  stopEvents();
  selectView("live");
  const count = tiles.length;
  const columns = Math.ceil(Math.sqrt(count));
  const layout = count === 10 ? "featured" : count === 2 ? "pair" : count === 1 ? "single" : "";
  $("wall").className = tile ? "focused" : `cols${columns} ${layout}`;
  $("overview").hidden = Boolean(tile);
  $("focus-bar").hidden = !tile;
  $("step").hidden = count < 2;
  $("focus-events").hidden = !tile?.camera.events;
  $("edit").hidden = !tile?.camera.zones;
  $("edit").disabled = !tile?.bitmap;
  $("fullscreen").hidden = !document.fullscreenEnabled;
  for (const item of tiles) {
    item.button.hidden = Boolean(tile && item !== tile);
    item.button.title = tile ? "Back to all cameras" : "Open " + item.camera.name;
    item.button.setAttribute("aria-label", item.button.title);
  }
  if (!tile) leaveFullscreen();
  if (tile) updateZoom(tile);
  document.title = tile ? tile.camera.name + " · Kestrel" : "Wall · Kestrel";
  syncPreviews();
  if (tile || previous) (tile || previous).button.focus({preventScroll: true});
  if (!tile && previous) previous.button.scrollIntoView({block: "nearest"});
  updateWallPaging();
}

function updateWallPaging() {
  const wall = $("wall");
  const end = wall.scrollHeight - wall.clientHeight;
  $("wall-paging").hidden = end <= 1 || Boolean(focusTile);
  $("wall-up").disabled = wall.scrollTop <= 1;
  $("wall-down").disabled = wall.scrollTop >= end - 1;
}
$("wall-up").onclick = () => { $("wall").scrollTop -= $("wall").clientHeight * 0.85; };
$("wall-down").onclick = () => { $("wall").scrollTop += $("wall").clientHeight * 0.85; };
$("wall").onscroll = updateWallPaging;
new ResizeObserver(updateWallPaging).observe($("wall"));

function step(direction) {
  if (focusTile && !editor) showWall(tiles[(tiles.indexOf(focusTile) + direction + tiles.length) % tiles.length]);
}

function updateHealth() {
  const count = tiles.filter(t => t.bitmap).length;
  $("health").textContent = `${count} of ${tiles.length} ${session.sample ? "previews" : "connected"}`;
  $("health").classList.toggle("ready", count === tiles.length);
}

// Recorder status is separate from the browser preview's connection dot.
// Only the visible wall polls, with one request for all authorized cameras.
const recorderStates = {
  connecting: "Connecting", watching: "Watching", recording: "Recording",
  retry: "Reconnecting", denied: "Login failed", stalled: "No frames"
};

function renderActivity() {
  clearTimeout(highlightTimer);
  const now = performance.now();
  const unavailable = !$("recorder-warning").hidden;
  let next = Infinity;
  for (const tile of tiles) {
    const status = tile.status;
    const motion = Boolean(session?.motion_only && status && tile.highlight && tile.motionUntil > now);
    if (motion) next = Math.min(next, tile.motionUntil - now);
    const fault = ["retry", "denied", "stalled"].includes(status?.state);
    const issue = fault || Boolean(status?.invalid_zones) || unavailable;
    const state = recorderStates[status?.state] || (unavailable ? "Unavailable" : "Checking…");
    const details = status?.invalid_zones ? state + " · Check zones" : state;
    const caption = status?.invalid_zones && !fault ? "Check zones" : state;
    const visible = status ? issue || tile === focusTile : unavailable && tile === focusTile;
    tile.button.classList.toggle("motion", motion);
    tile.stateLabel.classList.toggle("issue", issue);
    tile.stateLabel.textContent = motion ? "Motion" : visible ? caption : "";
    tile.stateLabel.title = status || visible ? "Recorder · " + details : "";
    if (status) tile.button.setAttribute("aria-description", (motion ? "Motion. " : "") + "Recorder " + details);
    else tile.button.removeAttribute("aria-description");
    if (tile.statusLabel) {
      tile.statusLabel.textContent = details;
      tile.statusLabel.classList.toggle("issue", issue);
    }
  }
  // A slow or failed next request cannot extend a motion highlight.
  if (next < Infinity) highlightTimer = setTimeout(renderActivity, Math.ceil(next));
}

function syncActivity() {
  $("show-activity").setAttribute("aria-pressed", String(activityOn));
  $("activity-options").hidden = !activityOn;
  if (!activityOn || !session || session.sample || !tiles.length || editor || document.hidden || $("live").hidden) {
    clearTimeout(activityTimer);
    activityRequest?.abort();
    activityRequest = null;
    $("recorder-warning").hidden = true;
    for (const tile of tiles) tile.status = null;
  } else if (!activityRequest) {
    pollActivity();
  }
  renderActivity();
}

async function pollActivity() {
  const request = new AbortController();
  activityRequest = request;
  // Count time in transit against each short window, independent of clock skew.
  const start = performance.now();
  let delay = 2000;
  try {
    const result = await api("/activity", {controller: request, timeout: 3000});
    if (activityRequest !== request) return;
    const statuses = new Map(result.cameras.map(status => [status.id, status]));
    for (const tile of tiles) {
      tile.status = statuses.get(tile.camera.id);
      tile.motionUntil = start + clamp(tile.status?.motion_ms || 0, 0, 8000);
    }
    $("recorder-warning").hidden = true;
  } catch (error) {
    if (activityRequest !== request) return;
    for (const tile of tiles) tile.status = null;
    const busy = error.message === "429";
    $("recorder-warning").hidden = busy;
    delay = busy ? 1000 : 6000;
  }
  renderActivity();
  activityTimer = setTimeout(pollActivity, delay);
}

$("show-activity").onclick = () => {
  activityOn = !activityOn;
  syncActivity();
};
$("activity-options").onclick = () => {
  $("activity-list").replaceChildren();
  for (const tile of tiles) {
    const row = $("activity-row").content.firstElementChild.cloneNode(true);
    row.querySelector(".camera-name").textContent = tile.camera.name;
    tile.statusLabel = row.querySelector("small");
    const check = row.querySelector("input");
    check.hidden = !session.motion_only;
    check.checked = tile.highlight;
    check.onchange = () => {
      tile.highlight = check.checked;
      renderActivity();
    };
    $("activity-list").append(row);
  }
  renderActivity();
  $("activity-dialog").showModal();
};
$("close-activity").onclick = () => $("activity-dialog").close();

function clock() {
  clearTimeout(clockTimer);
  if (session && !document.hidden && !$("live").hidden && !focusTile) {
    $("clock").textContent = time.format(Date.now());
    clockTimer = setTimeout(clock, 1000);
  }
}

function stopPreview(tile) {
  clearTimeout(tile.timer);
  tile.request?.abort();
  tile.request = null;
  tile.connectingSince = null;
  tile.bitmap?.close();
  tile.bitmap = null;
  if (tile === focusTile) $("edit").disabled = true;
  tile.button.classList.remove("ready");
  tile.button.querySelector(".placeholder").textContent = "Connecting…";
  paint(tile);
}

function syncPreviews() {
  const visible = session && !document.hidden && !$("live").hidden;
  for (const tile of tiles) {
    if (!visible || tile.button.hidden) stopPreview(tile);
    else if (!tile.request) poll(tile);
  }
  if (visible) updateHealth();
  syncActivity();
  clock();
}

async function poll(tile) {
  const request = new AbortController();
  tile.request = request;
  const start = performance.now();
  let frame = null, message = "Waiting for feed";
  try {
    const blob = await api(cameraPath(tile.camera.id) + "/preview.jpg", {controller: request, jpeg: true});
    if (blob) frame = await createImageBitmap(blob);
  } catch (error) {
    message = error.message === "403" ? "Access denied" : "Disconnected";
  }
  if (tile.request !== request) {
    frame?.close();
    return;
  }
  tile.bitmap?.close();
  tile.bitmap = frame;
  if (tile === focusTile && editor?.drag && (!frame || frame.width !== tile.canvas.width ||
      frame.height !== tile.canvas.height)) cancelZoneDrag();
  if (tile === focusTile) $("edit").disabled = !frame;
  tile.button.classList.toggle("ready", Boolean(frame));
  tile.button.querySelector(".placeholder").textContent = message;
  paint(tile);
  if (!focusTile) updateHealth();
  // Poll promptly while a fresh pipeline negotiates its first keyframe.
  // Slow down again for unavailable cameras and for the full grid.
  if (frame) tile.connectingSince = null;
  else tile.connectingSince ??= start;
  const fast = frame ? focusTile : start - tile.connectingSince < 3000;
  const interval = fast ? 250 : 1000;
  tile.timer = setTimeout(() => poll(tile), Math.max(0, interval - (performance.now() - start)));
}

function picture(frame) {
  const rect = frame.getBoundingClientRect();
  const w = frame.videoWidth || frame.width, h = frame.videoHeight || frame.height;
  const scale = Math.min(rect.width / w, rect.height / h);
  const width = w * scale, height = h * scale;
  return {width, height, left: rect.left + (rect.width - width) / 2, top: rect.top + (rect.height - height) / 2};
}

function point(frame, event) {
  const {width, height, left, top} = picture(frame);
  return {x: (event.clientX - left) / width, y: (event.clientY - top) / height, width, height};
}

function paint(tile) {
  const {canvas, context: ctx, bitmap} = tile;
  if (!bitmap) {
    ctx.clearRect(0, 0, canvas.width, canvas.height);
    return;
  }
  const {width, height} = bitmap;
  if (canvas.width !== width) canvas.width = width;
  if (canvas.height !== height) canvas.height = height;
  if (editor && tile === focusTile) {
    ctx.drawImage(bitmap, 0, 0);
    const frame = picture(canvas);
    if (!frame.width || !frame.height) return;
    const zones = previewZones();
    ctx.save();
    ctx.scale(width / frame.width, height / frame.height);
    for (const zone of zones) drawZone(ctx, zone, frame);
    if (editor.selected !== null) drawHandles(ctx, zones[editor.selected], frame);
    ctx.restore();
  } else {
    ctx.drawImage(bitmap, tile.x * width, tile.y * height, width / tile.zoom, height / tile.zoom,
                  0, 0, width, height);
  }
}

function updateZoom(tile) {
  const text = Number(tile.zoom.toFixed(2)) + "×";
  tile.button.querySelector(".magnification").textContent = tile.zoom === 1 ? "" : text;
  if (tile === focusTile) {
    $("zoom-reset").textContent = text;
    $("zoom-in").disabled = tile.zoom >= 8;
    $("zoom-out").disabled = tile.zoom <= 1;
  }
}

function setCrop(view, value, at = {x: 0.5, y: 0.5}) {
  const next = clamp(value, 1, 8);
  for (const axis of ["x", "y"]) {
    view[axis] = clamp(view[axis] + clamp(at[axis]) * (1 / view.zoom - 1 / next), 0, 1 - 1 / next);
  }
  view.zoom = next;
}

function zoom(tile, value, at) {
  setCrop(tile, value, at);
  paint(tile);
  updateZoom(tile);
}

function leaveFullscreen() {
  if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
}
$("fullscreen").onclick = () => {
  if (document.fullscreenElement) leaveFullscreen();
  else $("app").requestFullscreen().catch(() => notice("Full screen unavailable"));
};
document.addEventListener("fullscreenchange", () => {
  const full = Boolean(document.fullscreenElement);
  const button = $("fullscreen");
  button.querySelector("use").setAttribute("href", full ? "#shrink" : "#expand");
  button.title = full ? "Exit full screen" : "Full screen";
  button.setAttribute("aria-label", button.title);
});
$("live-tab").onclick = () => showWall($("history").hidden ? null : focusTile);
$("back").onclick = () => showWall();
$("previous").onclick = () => step(-1);
$("next").onclick = () => step(1);
$("zoom-in").onclick = () => zoom(focusTile, focusTile.zoom * 1.25);
$("zoom-out").onclick = () => zoom(focusTile, focusTile.zoom * 0.8);
$("zoom-reset").onclick = () => zoom(focusTile, 1);
function reviewKey(event) {
  if (!selectedEvent || accessCheck || scrub || !event.target.matches(
    "body, #events-tab, #event-list, .event, #previous-clip, #next-clip, #inspect button, #timeline"
  )) return;
  const current = $("event-list").querySelector("[aria-current]");
  let button;
  switch (event.key) {
    case "ArrowUp": button = current?.previousElementSibling; break;
    case "ArrowDown": button = current?.nextElementSibling; break;
    case "ArrowLeft": button = $("previous-clip"); break;
    case "ArrowRight": button = $("next-clip"); break;
    case "+": case "=": button = $("inspect-in"); break;
    case "-": button = $("inspect-out"); break;
    case "0": button = $("inspect-reset"); break;
    default: return;
  }
  event.preventDefault();
  if (!button || button.disabled || event.repeat) return;
  if (button.classList.contains("event")) {
    button.focus({preventScroll: true});
    button.scrollIntoView({block: "nearest"});
  }
  button.click();
}

document.addEventListener("keydown", event => {
  if (!session || document.hidden || event.defaultPrevented || event.isComposing ||
      event.altKey || $("activity-dialog").open || $("jump-dialog").open) return;
  if (editor?.ready && !editor.saving && zoneKey(event)) return;
  if (event.ctrlKey || event.metaKey) return;
  const reviewing = !$("history").hidden;
  if (event.key === "Escape") {
    if (event.repeat) return;
    if (document.fullscreenElement) leaveFullscreen();
    else if (scrub) cancelScrub(true);
    else if (editor) closeEditor();
    else if (reviewing && tiles.length) showWall(focusTile);
    else if (focusTile) showWall();
    return;
  }
  if (editor || !(event.target instanceof Element) || event.target.isContentEditable ||
      event.target.closest("input, select, textarea, video, dialog")) return;
  if (reviewing) {
    if ((!event.shiftKey || event.key === "+") && !document.fullscreenElement) reviewKey(event);
    return;
  }
  if (event.key === "e" && !event.repeat) {
    showEvents();
    return;
  }
  if (!focusTile) return;
  if (event.key === "ArrowLeft") step(-1);
  if (event.key === "ArrowRight") step(1);
  if (event.key === "+" || event.key === "=") $("zoom-in").click();
  if (event.key === "-") $("zoom-out").click();
  if (event.key === "0") $("zoom-reset").click();
});

// Event playback never creates another camera connection.
// Crop the decoded picture only. Transforming the video element would also
// move the browser's transport, timeline and fullscreen controls.
const inspection = {zoom: 1, x: 0, y: 0};
const nativeCrop = CSS.supports("object-view-box", "inset(10%)");
let pan, fallbackFrame;

function drawFallback() {
  fallbackFrame = undefined;
  const canvas = $("clip-fallback");
  if (canvas.hidden || player.readyState < 2) return;
  const {x, y, zoom} = inspection;
  const w = player.videoWidth, h = player.videoHeight;
  const width = Math.ceil(w / zoom), height = Math.ceil(h / zoom);
  if (canvas.width !== width) canvas.width = width;
  if (canvas.height !== height) canvas.height = height;
  canvas.getContext("2d").drawImage(player, x * w, y * h, w / zoom, h / zoom, 0, 0, width, height);
  if (!player.paused && !player.ended) {
    fallbackFrame = player.requestVideoFrameCallback?.(drawFallback) ?? requestAnimationFrame(drawFallback);
  }
}

function updateInspection() {
  const {x, y, zoom} = inspection;
  const ready = activeClip && player.readyState >= 2 && player.videoWidth && !player.error &&
    !document.hidden && !accessCheck;
  const magnified = Boolean(ready && zoom > 1 && (nativeCrop || !document.fullscreenElement));
  if (!magnified) pan = null;
  player.classList.toggle("magnified", magnified);
  $("inspect-level").textContent = Number(zoom.toFixed(2)) + "×";
  $("inspect-reset").disabled = zoom === 1;
  $("inspect-in").disabled = !ready || zoom >= 8;
  $("inspect-out").disabled = !ready || zoom === 1;
  if (nativeCrop) {
    const cut = 1 - 1 / zoom;
    player.style.objectViewBox = magnified
      ? "inset(" + [y, cut - x, cut - y, x].map(v => v * 100 + "%").join(" ") + ")" : "";
  } else {
    // Older browsers keep their own controls over a canvas sampled from
    // this same decoder. Native fullscreen shows the original frame.
    if (fallbackFrame !== undefined) {
      if (player.cancelVideoFrameCallback) player.cancelVideoFrameCallback(fallbackFrame);
      else cancelAnimationFrame(fallbackFrame);
      fallbackFrame = undefined;
    }
    const canvas = $("clip-fallback");
    canvas.hidden = !magnified;
    if (magnified) drawFallback();
    else if (canvas.width) canvas.width = 0;
  }
}

function inspect(value, at) {
  setCrop(inspection, value, at);
  updateInspection();
}
$("inspect-in").onclick = () => inspect(inspection.zoom * 1.25);
$("inspect-out").onclick = () => inspect(inspection.zoom * 0.8);
$("inspect-reset").onclick = () => inspect(1);
for (const type of ["loadeddata", "playing", "pause", "seeked", "emptied", "error", "fullscreenchange"]) {
  player.addEventListener(type, updateInspection);
}
player.addEventListener("wheel", event => {
  if (!event.deltaY || event.ctrlKey || event.metaKey || event.altKey || !player.videoWidth || player.readyState < 2 ||
      (!nativeCrop && document.fullscreenElement)) return;
  event.preventDefault();
  inspect(inspection.zoom * (event.deltaY < 0 ? 1.25 : 0.8), point(player, event));
}, {passive: false});

// Leave taps and drags on the browser's bottom control strip alone.
player.onpointerdown = event => {
  pan = null;
  if (!event.isPrimary || event.button || !player.classList.contains("magnified") ||
      event.clientY > player.getBoundingClientRect().bottom - 80) return;
  pan = {id: event.pointerId, start: point(player, event), x: inspection.x, y: inspection.y};
};
player.onpointermove = event => {
  if (event.pointerId !== pan?.id || !(event.buttons & 1)) return;
  const p = point(player, event);
  if (!pan.moved && Math.hypot(p.x - pan.start.x, p.y - pan.start.y) < 0.01) return;
  pan.moved = true;
  for (const axis of ["x", "y"]) {
    inspection[axis] = clamp(pan[axis] + (pan.start[axis] - p[axis]) / inspection.zoom,
                             0, 1 - 1 / inspection.zoom);
  }
  updateInspection();
};
player.onclick = event => {
  if (pan?.moved) event.preventDefault();
  pan = null;
};
player.onpointercancel = () => { pan = null; };

function durationLabel(seconds) {
  const total = Math.max(1, Math.round(seconds));
  const hours = Math.floor(total / 3600), minutes = Math.floor(total / 60) % 60;
  return [hours && hours + "h", minutes && minutes + "m", total % 60 && total % 60 + "s"]
    .filter(Boolean).join(" ");
}

function eventDuration(event) {
  return durationLabel(event.duration ?? event.end - event.start);
}

// Only the applied instant follows the user between cameras. The dialog is
// local to the browser until Go, including validation of clock changes.
function setEventAt(at) {
  eventAt = at;
  const label = at === null ? "" : timestamp(at);
  $("event-range").hidden = at === null;
  $("event-target").textContent = label;
  $("event-at").title = at === null ? "" : "Change search time · " + offsetText(at * 1000);
  $("event-gap").textContent = "";
  $("event-list").setAttribute("aria-label", at === null ? "Recent events" : "Events near " + label);
}

function clearJump() {
  $("jump-dialog").close();
  $("jump-form").reset();
  $("jump-zone").textContent = "";
  $("jump-offset").replaceChildren();
}

const twoDigits = n => String(n).padStart(2, "0");
function offsetText(ms) {
  const minutes = -new Date(ms).getTimezoneOffset();
  return "UTC" + (minutes < 0 ? "−" : "+") + twoDigits(Math.floor(Math.abs(minutes) / 60)) +
    ":" + twoDigits(Math.abs(minutes) % 60);
}

function readJump() {
  const day = $("jump-date"), clock = $("jump-time"), offset = $("jump-offset");
  const wall = day.valueAsNumber + clock.valueAsNumber;
  const zone = $("jump-zone");
  offset.hidden = true;
  zone.classList.add("invalid");
  if (!day.validity.valid || !clock.validity.valid || !Number.isFinite(wall)) {
    zone.textContent = "Enter a valid date and time.";
    return null;
  }
  // HTML's date and time controls encode wall time without an offset.
  // Try offsets either side of a transition and require a round trip.
  const offsets = new Set([wall - 86400000, wall + 86400000].map(ms => new Date(ms).getTimezoneOffset()));
  const choices = [...offsets].map(minutes => wall + minutes * 60000)
    .filter(ms => ms - new Date(ms).getTimezoneOffset() * 60000 === wall);
  if (!choices.length) {
    zone.textContent = "Clocks skip this time. Choose another time.";
    return null;
  }
  let ms = choices[0];
  if (choices.length > 1) {
    const selected = offset.options.length ? offset.selectedIndex : choices.indexOf(eventAt * 1000);
    offset.replaceChildren(...choices.map((value, i) =>
      new Option((i ? "Second" : "First") + " · " + offsetText(value), value)));
    offset.selectedIndex = Math.max(0, selected);
    ms = Number(offset.value);
    offset.hidden = false;
  }
  if (ms < 0 || ms > 253402300799000) {
    zone.textContent = "Choose a date from 1970 to 9999.";
    return null;
  }
  zone.classList.remove("invalid");
  zone.textContent = choices.length > 1 ? "This time occurs twice. Choose one." :
    "Device time · " + offsetText(ms);
  return ms / 1000;
}

function setJumpDate(day) {
  $("jump-date").value = [day.getFullYear(), twoDigits(day.getMonth() + 1), twoDigits(day.getDate())].join("-");
  readJump();
}
$("jump").onclick = $("event-at").onclick = () => {
  const when = eventAt === null ? new Date() : new Date(eventAt * 1000);
  $("jump-time").value = [when.getHours(), when.getMinutes(), eventAt === null ? 0 : when.getSeconds()]
    .map(twoDigits).join(":");
  setJumpDate(when);
  $("jump-dialog").showModal();
};
$("jump-today").onclick = () => setJumpDate(new Date());
$("jump-yesterday").onclick = () => {
  const day = new Date();
  setJumpDate(new Date(day.getFullYear(), day.getMonth(), day.getDate() - 1, 12));
};
$("jump-date").oninput = $("jump-time").oninput = readJump;
$("jump-cancel").onclick = $("jump-dialog").oncancel = clearJump;
$("jump-form").onsubmit = event => {
  event.preventDefault();
  const at = readJump();
  if (at === null) return;
  clearJump();
  setEventAt(at);
  loadEvents(true);
};
$("latest").onclick = () => {
  setEventAt(null);
  $("jump").focus();
  loadEvents(true);
};

function clipOffset(clip, at) {
  return at < clip.end ? Math.max(0, at - clip.start) : Math.max(0, clip.end - clip.start - 0.1);
}

function nearestClip(rows, at) {
  let best;
  for (const row of rows) {
    for (const [index, clip] of row.clips.entries()) {
      const covered = clip.start <= at && at < clip.end;
      const offset = clipOffset(clip, at);
      // Intervals are half-open. The final usable seek point lies before
      // the clip end, so a contiguous next clip wins at their boundary.
      const distance = covered ? 0 : Math.abs(at - (clip.start + offset));
      // Imported events can share clips. Prefer the trigger that spans the
      // request over another trigger with overlapping pre-roll.
      const contains = row.start <= at && at < row.end;
      if (best && (distance > best.distance || (distance === best.distance && (!contains || best.contains)))) continue;
      const gap = covered ? "" : "No match · " + durationLabel(distance) + (at < clip.start ? " later" : " earlier");
      best = {row, index, offset, distance, contains, gap};
    }
  }
  return best;
}

// Merge overlaps before marking gaps. The track spans the returned clips,
// including pre-trigger footage, and never invents a missing event prefix.
function clipRange(clips) {
  const start = clips[0].start, gaps = [];
  let end = start, covered = start;
  for (const clip of clips) {
    end = Math.max(end, clip.end);
    if (clip.expired) continue;
    if (clip.start >= covered + 0.001) gaps.push([covered, clip.start]);
    covered = Math.max(covered, clip.end);
  }
  if (end >= covered + 0.001) gaps.push([covered, end]);
  return {start, end, span: end - start, gaps};
}

function coverage(event, range = clipRange(event.clips)) {
  if (range.gaps.length || range.end <= event.end - 1) return "Partial event";
  if (range.start >= event.start + 1) {
    const tail = event.end - range.start;
    if (tail >= Math.round(event.duration)) return "Partial event";
    return "Last " + durationLabel(tail) + " of " + eventDuration(event);
  }
  return "";
}

function trackPosition(when) {
  return 100 * clamp((when - timeline.start) / timeline.span) + "%";
}

function buildTimeline() {
  const clips = selectedEvent.clips;
  const range = clipRange(clips);
  $("event-coverage").textContent = coverage(selectedEvent, range);
  timeline = clips.length > 1 && range.span > 0 && clips.some(c => !c.expired) ? range : null;
  slider.hidden = !timeline;
  slider.classList.remove("preview");
  $("track-gaps").replaceChildren();
  if (!timeline) return;
  const count = timeline.gaps.length;
  timeline.caption = clips.length + " clips" + (count ? " · " + count + (count === 1 ? " gap" : " gaps") : "");
  $("track-start").textContent = time.format(timeline.start * 1000);
  $("track-end").textContent = time.format(timeline.end * 1000);
  slider.setAttribute("aria-valuemax", timeline.span.toFixed(3));
  for (const [from, to] of timeline.gaps) {
    const gap = document.createElement("span");
    gap.style.left = trackPosition(from);
    gap.style.setProperty("--span", 100 * (to - from) / timeline.span);
    $("track-gaps").append(gap);
  }
  clearPreview();
}

function trackValue(when, label) {
  slider.setAttribute("aria-valuenow", clamp(when - timeline.start, 0, timeline.span).toFixed(3));
  slider.setAttribute("aria-valuetext", label);
}

function previewTime(when) {
  const gap = timeline.gaps.some(([from, to]) => when >= from && when < to);
  const ms = Math.round(when * 1000);
  const label = date.format(ms) + " · " + preciseTime.format(ms) + (gap ? " · No recording" : "");
  slider.classList.add("preview");
  slider.classList.toggle("gap", gap);
  slider.style.setProperty("--preview", trackPosition(when));
  $("track-caption").textContent = label;
  if (scrub) {
    scrub.when = when;
    trackValue(when, label);
  }
}

function clearPreview() {
  slider.classList.remove("preview");
  slider.classList.toggle("gap", Boolean(timeline?.gaps.length));
  $("track-caption").textContent = timeline?.caption || "";
}

function playbackPosition() {
  return activeClip.start + (activeClip.seek ?? player.currentTime);
}

function beginScrub(control) {
  const play = !player.paused || (activeClip.play && player.readyState === 0);
  scrub = {control, play, when: playbackPosition()};
  activeClip.play = false;
  player.pause();
}

function resumeClip(play) {
  activeClip.play = play;
  if (activeClip.pendingError) playbackError();
  else {
    applySeek();
    if (play && player.paused && !player.error) player.play().catch(() => {});
  }
}

function cancelScrub(resume) {
  const old = scrub;
  scrub = null;
  clearPreview();
  if (!old || !activeClip) return;
  if (resume && !document.hidden && !accessCheck) resumeClip(old.play);
  updatePlaybackTime();
}

// Forward seeks into a gap land on the next frame. Backward keyboard
// jumps land just before the gap so repeated presses always make progress.
function seekTarget(clips, when, backwards) {
  let previous = -1;
  for (let i = 0; i < clips.length; i++) {
    const clip = clips[i];
    if (clip.expired) continue;
    if (clip.end > when) return backwards && clip.start > when && previous >= 0 ? previous : i;
    if (previous < 0 || clip.end > clips[previous].end) previous = i;
  }
  return previous;
}

function commitScrub() {
  const {when, play, backwards} = scrub;
  cancelScrub(false);
  if (!selectedEvent || document.hidden || accessCheck) return;
  const {clips} = selectedEvent;
  const index = seekTarget(clips, when, backwards);
  if (index < 0) return;
  const clip = clips[index];
  const offset = clipOffset(clip, when);
  if (clip.id !== activeClip.id || (player.error && !activeClip.pendingError && !activeClip.checking)) {
    playClip(index, play, offset);
  } else {
    activeClip.seek = offset;
    resumeClip(play);
    updatePlaybackTime();
  }
}

function pointerTime(event) {
  const rect = $("track").getBoundingClientRect();
  return timeline.start + timeline.span * clamp((event.clientX - rect.left) / rect.width);
}
slider.onpointerdown = event => {
  if (!timeline || scrub || accessCheck || event.button || !event.isPrimary) return;
  slider.focus({preventScroll: true});
  slider.setPointerCapture(event.pointerId);
  beginScrub(event.pointerId);
  previewTime(pointerTime(event));
};
slider.onpointermove = event => {
  if (timeline && (!scrub || scrub.control === event.pointerId)) previewTime(pointerTime(event));
};
slider.onpointerleave = () => { if (!scrub) clearPreview(); };
slider.onpointerup = event => {
  if (scrub?.control !== event.pointerId) return;
  previewTime(pointerTime(event));
  commitScrub();
};
slider.onlostpointercapture = slider.onpointercancel = event => {
  if (scrub?.control === event.pointerId) cancelScrub(true);
};
slider.onblur = () => { if (scrub) cancelScrub(true); };
slider.onkeydown = event => {
  if (!timeline || accessCheck || event.ctrlKey || event.altKey || event.metaKey ||
      (scrub && scrub.control !== event.key)) return;
  const delta = {ArrowLeft: -1, ArrowDown: -1, ArrowRight: 1, ArrowUp: 1,
    PageDown: -10, PageUp: 10, Home: -timeline.span, End: timeline.span}[event.key];
  if (typeof delta !== "number") return;
  event.preventDefault();
  if (!scrub) beginScrub(event.key);
  scrub.backwards = delta < 0;
  const target = event.key === "Home" ? timeline.start : event.key === "End" ? timeline.end : scrub.when + delta;
  previewTime(clamp(target, timeline.start, timeline.end));
};
slider.onkeyup = event => { if (scrub?.control === event.key) commitScrub(); };

function resetPlayer() {
  timeline = scrub = null;
  slider.hidden = true;
  $("track-gaps").replaceChildren();
  $("track-start").textContent = $("track-end").textContent = "";
  slider.removeAttribute("aria-valuetext");
  slider.removeAttribute("aria-valuenow");
  slider.removeAttribute("aria-valuemax");
  clearPreview();
  selectedEvent = null;
  activeClip = null;
  inspect(1);
  player.pause();
  player.removeAttribute("src");
  player.load();
  $("player").hidden = $("codec-warning").hidden = true;
  $("download-clip").removeAttribute("href");
  $("clips").replaceChildren();
  $("event-time").textContent = $("event-coverage").textContent = "";
}

function stopEvents() {
  eventRequest?.abort();
  eventRequest = null;
  accessCheck?.abort();
  accessCheck = null;
  $("history").classList.remove("checking");
  $("refresh").disabled = false;
  $("player-message").textContent = "";
  $("event-note").textContent = "";
  $("event-list").replaceChildren();
  resetPlayer();
}

function adjacentClip(step) {
  const {clips} = selectedEvent;
  let index = $("clips").selectedIndex + step;
  while (clips[index]?.expired) index += step;
  return clips[index] ? index : -1;
}

function updateClipControls(index) {
  const count = selectedEvent.clips.length;
  $("clips").selectedIndex = index;
  $("previous-clip").hidden = $("next-clip").hidden = count === 1;
  $("previous-clip").disabled = adjacentClip(-1) < 0;
  $("next-clip").disabled = adjacentClip(1) < 0;
  updatePlaybackTime();
}

function playClip(index, play, offset = 0) {
  const clip = selectedEvent.clips[index];
  if (!clip || clip.expired) return;
  cancelScrub(false);
  const camera = $("camera").value;
  const route = cameraPath(camera) + "/clips/" + segment(clip.id);
  activeClip = {camera, id: clip.id, route, play, tried: false, start: clip.start, seek: offset};
  updateClipControls(index);
  $("download-clip").href = "/api" + route;
  $("codec-warning").hidden = true;
  // A delayed search result can arrive while locked. Never start a media
  // fetch or conversion until the account is checked on return.
  if (document.hidden || accessCheck) {
    activeClip.waiting = true;
    activeClip.play = false;
    return;
  }
  player.src = "/api" + route;
  if (play) player.play().catch(() => {});
}

function chooseEvent(event, button, play, keep = -1, jump = null) {
  if (scrub) cancelScrub(keep >= 0);
  const old = $("event-list").querySelector("[aria-current]");
  old?.removeAttribute("aria-current");
  button.setAttribute("aria-current", "true");
  if (keep < 0 && event !== selectedEvent) inspect(1);
  // Retry the original catalog when explicitly reopening an event. The
  // transient missing-clip markers apply to this review session only.
  if (keep < 0) for (const clip of event.clips) delete clip.expired;
  selectedEvent = event;
  $("player-message").hidden = true;
  $("player").hidden = false;
  buildTimeline();
  $("clips").replaceChildren(...event.clips.map((clip, i) =>
    new Option(`${i + 1}/${event.clips.length} · ${time.format(clip.start * 1000)}`, i)));
  if (keep >= 0 && (!player.error || activeClip.checking || activeClip.pendingError)) {
    // Preserve the media element, including the fallback source and playhead.
    updateClipControls(keep);
  } else if (keep >= 0) {
    playClip(keep, play, activeClip.seek ?? player.currentTime);
  } else {
    playClip(jump?.index ?? 0, play, jump?.offset ?? 0);
  }
}

function updatePlaybackTime() {
  if (!activeClip) return;
  const when = playbackPosition();
  if (!Number.isFinite(when)) return;
  const label = timestamp(when);
  $("event-time").textContent = label;
  if (timeline) {
    slider.style.setProperty("--position", trackPosition(when));
    if (!scrub) trackValue(when, label + " · Clip " + ($("clips").selectedIndex + 1) + " of " + selectedEvent.clips.length);
  }
}
player.ontimeupdate = updatePlaybackTime;

function eventsMessage(text) {
  $("player-message").hidden = false;
  $("player-message").textContent = text;
}

function eventButton(row) {
  const button = document.createElement("button");
  button.className = "event";
  button.textContent = timestamp(row.start);
  const duration = document.createElement("span");
  duration.textContent = eventDuration(row);
  if (coverage(row)) {
    const tag = document.createElement("small");
    tag.textContent = "Partial";
    duration.append(tag);
  }
  button.append(duration);
  button.onclick = () => chooseEvent(row, button, true);
  return button;
}

async function loadEvents(jump = false) {
  const camera = $("camera").value;
  const at = eventAt;
  const refresh = !jump && activeClip?.camera === camera;
  if (refresh) {
    eventRequest?.abort();
  } else {
    stopEvents();
    $("event-gap").textContent = "";
    eventsMessage("Loading events…");
  }
  const controller = new AbortController();
  eventRequest = controller;
  $("event-note").textContent = "";
  $("refresh").disabled = true;
  try {
    const request = at === null ? {controller} : {controller, method: "POST", body: {at}};
    const data = await api(cameraPath(camera) + "/events", request);
    if (controller !== eventRequest) return;
    const list = $("event-list");
    const rows = data.events.filter(e => e.clips.length).sort((a, b) => b.start - a.start);
    if (!rows.length) {
      list.replaceChildren();
      resetPlayer();
      $("event-gap").textContent = "";
      return eventsMessage(at === null ? "No motion events yet." :
        "No motion recordings within 30 minutes of " + timestamp(at) + ".");
    }
    // Resolve the current selection after the request. Playback may have
    // advanced, and two imported events may include the same clip.
    const sameClip = clip => clip.id === activeClip?.id;
    const sameEvent = selectedEvent && rows.find(row => selectedEvent.id != null
      ? row.id === selectedEvent.id
      : row.id == null && row.start === selectedEvent.start);
    const nearest = at === null ? null : nearestClip(rows, at);
    $("event-gap").textContent = nearest?.gap ?? "";
    const row = sameEvent || rows.find(row => row.clips.some(sameClip)) || nearest?.row || rows[0];
    const keep = row.clips.findIndex(sameClip);
    const old = list.querySelector("[aria-current]");
    const offset = old ? old.offsetTop - list.scrollTop : 0;
    const buttons = rows.map(eventButton);
    const button = buttons[rows.indexOf(row)];
    list.replaceChildren(...buttons);
    chooseEvent(row, button, false, keep, nearest?.row === row ? nearest : null);
    list.scrollTop = old && keep >= 0 ? button.offsetTop - offset : 0;
    if (at !== null && keep < 0) button.scrollIntoView({block: "center"});
    if (refresh && keep < 0) {
      button.scrollIntoView({block: "nearest"});
      $("event-note").textContent = sameEvent
        ? "The selected clip is no longer listed for this event."
        : "The selected clip is no longer listed.";
    }
  } catch (error) {
    if (controller !== eventRequest) return;
    if (["403", "404"].includes(error.message)) {
      stopEvents();
      eventsMessage("Camera access changed. Sign in again.");
    } else if (refresh) {
      $("event-note").textContent = "Couldn’t refresh. Showing the previous list.";
    } else {
      eventsMessage("Couldn’t load events. Try refreshing.");
    }
  } finally {
    if (controller === eventRequest) {
      eventRequest = null;
      $("refresh").disabled = false;
    }
  }
}

function showEvents() {
  if (editor || !$("camera").options.length) return;
  // Keep the originating tile and zoom, but release all live bitmaps and
  // polling. Changing the archive selector should never change the return view.
  if (!$("live").hidden && focusTile?.camera.events) $("camera").value = focusTile.camera.id;
  leaveFullscreen();
  selectView("events");
  syncPreviews();
  document.title = "Events · Kestrel";
  loadEvents();
}
$("events-tab").onclick = $("focus-events").onclick = showEvents;
$("camera").onchange = $("refresh").onclick = () => loadEvents();
$("clips").onchange = () => playClip($("clips").selectedIndex, true);
$("previous-clip").onclick = () => playClip(adjacentClip(-1), true);
$("next-clip").onclick = () => playClip(adjacentClip(1), true);
$("retry-playback").onclick = () => playClip($("clips").selectedIndex, activeClip.play, activeClip.seek ?? player.currentTime);
player.onended = () => {
  if (!selectedEvent || document.hidden || accessCheck || scrub || !player.ended) return;
  const {clips} = selectedEvent, index = $("clips").selectedIndex;
  const end = clips[index].end;
  const next = clips.findIndex((c, i) => i > index && !c.expired && c.end > end);
  if (next >= 0) playClip(next, true, Math.max(0, end - clips[next].start));
};

// Keep the intended offset through source changes and decode failures.
// The compatible rendition can finish a little earlier than the original.
function applySeek() {
  if (activeClip?.seek == null || player.error || player.readyState < 1 || player.currentSrc !== player.src ||
      document.hidden || accessCheck || scrub) return;
  const target = activeClip.seek >= player.duration ? Math.max(0, player.duration - 0.1) : activeClip.seek;
  if (Math.abs(player.currentTime - target) < 0.001) activeClip.seek = null;
  else player.currentTime = target;
}
player.onseeked = () => {
  if (activeClip && !player.seeking && !player.error && player.currentSrc === player.src) activeClip.seek = null;
  updatePlaybackTime();
};
player.onloadedmetadata = () => {
  if (!activeClip || player.currentSrc !== player.src) return;
  if (activeClip.tried) $("codec-warning").hidden = true;
  applySeek();
  updatePlaybackTime();
};

function allowedEvents(grants, camera) {
  // A second tab may have signed in again while this one was suspended.
  // Verify the remembered live wall as well as the current event camera.
  return grants.username === session?.username && grants.cameras.some(c => c.id === camera && c.events)
    && session.cameras.every(old => grants.cameras.some(c => c.id === old.id &&
      (!old.events || c.events) && (!old.live || c.live) && (!old.zones || c.zones)));
}

async function playbackError(grants) {
  const clip = activeClip, error = player.error;
  if (!clip || clip.waiting || !error || (player.currentSrc && player.currentSrc !== player.src)) return;
  // A pending media failure can arrive after the tab was hidden. Delay any
  // additional requests or conversion until the session has been checked.
  const suspended = () => {
    if (activeClip !== clip) return true;
    clip.pendingError = document.hidden || Boolean(accessCheck || scrub);
    return clip.pendingError;
  };
  if (suspended()) return;
  const convert = !clip.tried && [MediaError.MEDIA_ERR_DECODE, MediaError.MEDIA_ERR_SRC_NOT_SUPPORTED].includes(error.code);
  const message = $("codec-message");
  $("codec-warning").hidden = false;
  $("retry-playback").hidden = true;
  message.textContent = convert ? "Preparing browser playback…" : "Checking clip…";
  clip.checking = true;
  try {
    // Browsers can report missing or busy media as an unsupported codec.
    // Probe the original only. A HEAD on the fallback can start a conversion.
    grants ??= await api("/cameras");
    if (suspended()) return;
    if (!allowedEvents(grants, clip.camera)) return signIn("Access changed. Sign in again.");
    await api(clip.route, {method: "HEAD"});
    if (suspended()) return;
    if (!convert) {
      message.textContent = "Playback unavailable. Retry or download the original clip.";
      $("retry-playback").hidden = false;
      return;
    }
    // A complete tab suspension and access check may have paused playback
    // while HEAD was in flight. Read the intent just before switching sources.
    const play = clip.play || !player.paused;
    clip.tried = true;
    clip.seek ??= player.currentTime;
    player.src = "/api" + clip.route + "/compatible";
    if (play) player.play().catch(() => {});
  } catch (error) {
    if (suspended()) return;
    if (["403", "404"].includes(error.message)) {
      $("download-clip").removeAttribute("href");
      message.textContent = "This clip is no longer available. Refresh events.";
      clip.play = false;
      const index = $("clips").selectedIndex;
      selectedEvent.clips[index].expired = true;
      $("clips").options[index].disabled = true;
      buildTimeline();
      updateClipControls(index);
    } else {
      message.textContent = error.message === "429" ? "Playback is busy. Try again shortly."
        : "Couldn’t reach this clip. Check your connection.";
      $("retry-playback").hidden = false;
    }
  } finally {
    clip.checking = false;
  }
}
player.onerror = () => playbackError();

// Edit an independent draft on the full source frame. Zoom is restored on exit.
function drawZone(ctx, zone, {width, height}) {
  const rect = [zone.x * width, zone.y * height, zone.w * width, zone.h * height];
  ctx.fillStyle = zone.exclude ? "#ff784340" : "#43ecc139";
  ctx.fillRect(...rect);
  ctx.strokeStyle = "#0009";
  ctx.lineWidth = 4;
  ctx.setLineDash([]);
  ctx.strokeRect(...rect);
  ctx.fillStyle = ctx.strokeStyle = zone.exclude ? "#ff956a" : "#6dffcd";
  ctx.lineWidth = 2;
  if (zone.exclude) ctx.setLineDash([7, 4]);
  ctx.strokeRect(...rect);
  if (rect[2] > 64 && rect[3] > 26) {
    ctx.fillRect(rect[0], rect[1], 60, 22);
    ctx.font = "bold 12px system-ui";
    ctx.fillStyle = "#0a1717";
    ctx.fillText(zone.exclude ? "Ignore" : "Watch", rect[0] + 7, rect[1] + 15);
  }
}

// Both drawing and hit testing use displayed picture pixels, including at
// letterboxed edges. Keep the center of even a tiny zone available for moving.
function handles(zone, {width, height}) {
  const half = clamp(0.2 * Math.min(zone.w * width, zone.h * height), 1.5, 4);
  const margin = half + 1;
  return [[true, true], [false, true], [true, false], [false, false]].map(([left, top]) => ({
    left, top, half,
    x: clamp((zone.x + (left ? 0 : zone.w)) * width, margin, width - margin),
    y: clamp((zone.y + (top ? 0 : zone.h)) * height, margin, height - margin)
  }));
}

function drawHandles(ctx, zone, frame) {
  ctx.setLineDash([]);
  ctx.fillStyle = "white";
  ctx.strokeStyle = "#081014";
  ctx.lineWidth = 1.5;
  for (const {x, y, half} of handles(zone, frame)) {
    ctx.fillRect(x - half, y - half, half * 2, half * 2);
    ctx.strokeRect(x - half, y - half, half * 2, half * 2);
  }
}

function cornerAt(zone, p, touch) {
  const x = (p.x - zone.x) / zone.w, y = (p.y - zone.y) / zone.h;
  if (x >= 0.25 && x <= 0.75 && y >= 0.25 && y <= 0.75) return null;
  let hit = null, radius = touch ? 18 : 10;
  for (const corner of handles(zone, p)) {
    const distance = Math.hypot(corner.x - p.x * p.width, corner.y - p.y * p.height);
    if (distance <= radius) {
      hit = corner;
      radius = distance;
    }
  }
  return hit;
}

function zoneAt({x, y}) {
  for (let i = editor.zones.length - 1; i >= 0; i--) {
    const z = editor.zones[i];
    if (x >= z.x && x <= z.x + z.w && y >= z.y && y <= z.y + z.h) return i;
  }
  return null;
}

function sameZone(a, b) {
  if (!a || !b) return a === b;
  return a.x === b.x && a.y === b.y && a.w === b.w && a.h === b.h && a.exclude === b.exclude;
}

// A resize keeps the opposite corner fixed. Each axis can shrink to one
// motion sample, or to its original size if an imported zone is smaller.
function adjustedZones(dx, dy, corner) {
  const zones = editor.zones, original = zones[editor.selected];
  const zone = {...original};
  for (const [axis, size, delta, near, step] of [
    ["x", "w", dx, corner?.left, 1 / 160], ["y", "h", dy, corner?.top, 1 / 90]
  ]) {
    if (!delta) continue;
    const min = Math.min(step, zone[size]);
    if (!corner) zone[axis] = clamp(zone[axis] + delta, 0, 1 - zone[size]);
    else if (near) {
      const far = zone[axis] + zone[size];
      zone[axis] = clamp(zone[axis] + delta, 0, far - min);
      zone[size] = far - zone[axis];
    } else zone[size] = clamp(zone[size] + delta, min, 1 - zone[axis]);
  }
  if (sameZone(zone, original)) return zones;
  const changed = zones.slice();
  changed[editor.selected] = zone;
  return changed;
}

function previewZones() {
  return editor.drag?.preview ?? editor.zones;
}

function verdict(score) {
  if (score.triggered) return "Would trigger";
  if (score.changed >= score.threshold) return "Needs repeat";
  if (score.changed) return "Below threshold";
  return score.ignored ? "Ignored" : "Quiet";
}

function showScore(score, message = "Waiting…") {
  $("zone-test").classList.toggle("triggered", Boolean(score?.triggered));
  $("zone-test").classList.toggle("waiting", !score);
  $("zone-verdict").textContent = score ? verdict(score) : message;
  $("zone-meter").max = score?.threshold ?? 1;
  $("zone-meter").value = score?.changed ?? 0;
  $("zone-changed").textContent = (score?.changed ?? "—") + " changed";
  $("zone-needed").textContent = (score?.threshold ?? "—") + " needed";
  $("zone-ignored").textContent = (score?.ignored ?? "—") + " ignored";
}

// Sample the live draft, including an in-progress drag. No probe overlaps its
// predecessor, and a result for a previous edit can never replace a newer one.
async function testDraft(test) {
  if (zoneTest !== test) return;
  const start = performance.now();
  const revision = test.revision;
  let interval = 500;
  if (!focusTile.bitmap) {
    showScore(null, "Waiting for feed");
    interval = 1000;
  } else {
    const body = {zones: previewZones(), sensitivity: Number($("sensitivity").value)};
    test.request = new AbortController();
    try {
      const score = await api(cameraPath(focusTile.camera.id) + "/zone-test",
        {method: "POST", body, controller: test.request, timeout: 2000});
      if (zoneTest !== test) return;
      if (test.revision === revision) showScore(score);
    } catch (error) {
      if (zoneTest !== test) return;
      const invalid = ["400", "413", "422"].includes(error.message);
      interval = invalid || error.message === "429" ? 1000 : 4000;
      if (test.revision === revision) {
        showScore(null, invalid ? "Check zones" : "Unavailable");
      }
    }
  }
  test.timer = setTimeout(() => testDraft(test), Math.max(50, interval - (performance.now() - start)));
}

function syncZoneTest() {
  const enabled = editor?.ready && session?.motion_only && !session.sample && focusTile?.camera.zones;
  $("zone-test").hidden = !enabled;
  if (!enabled || editor.saving || document.hidden) {
    clearTimeout(zoneTest?.timer);
    zoneTest?.request?.abort();
    if (zoneTest) showScore(null, enabled ? "Paused" : "");
    zoneTest = null;
    return;
  }
  showScore(null);
  if (zoneTest) {
    zoneTest.revision++;
  } else {
    zoneTest = {revision: 0};
    testDraft(zoneTest);
  }
}

function updateEditor(retest = true) {
  const {zones, selected, drag, exclude} = editor;
  const editing = selected !== null;
  $("tools").disabled = !editor.ready || editor.saving;
  $("save").disabled = !editor.stale && ($("tools").disabled || Boolean(drag));
  $("save").textContent = editor.stale ? "Reload zones" : "Save zones";
  $("cancel").disabled = editor.saving;
  $("cancel").textContent = editor.ready ? "Cancel" : "Close";
  $("include").setAttribute("aria-pressed", String(!editing && !exclude));
  $("exclude").setAttribute("aria-pressed", String(!editing && exclude));
  $("zone-edit").setAttribute("aria-pressed", String(editing));
  $("zone-number").textContent = editing ? (selected + 1) + "/" + zones.length : "";
  $("zone-draw-hint").hidden = editing;
  $("zone-edit-hint").hidden = !editing;
  $("zone-edit").disabled = !zones.length || Boolean(drag);
  $("undo-zone").disabled = !drag && !editor.history.length;
  $("delete-zone").disabled = !editing || Boolean(drag);
  $("clear-zones").disabled = !zones.length || Boolean(drag);
  focusTile.button.setAttribute("aria-label", editing
    ? (zones[selected].exclude ? "Ignore" : "Watch") + " zone " + (selected + 1) + " of " + zones.length
    : "Motion zones, " + zones.length + " drawn");
  if (!drag) focusTile.button.style.cursor = editing ? "default" : "";
  $("level").value = $("sensitivity").value;
  if (retest) syncZoneTest();
  paint(focusTile);
}

function setZones(zones, selected = editor.selected) {
  if (zones === editor.zones) return;
  if (editor.history.length >= 64) editor.history.shift();
  editor.history.push({zones: editor.zones, selected: editor.selected});
  editor.zones = zones;
  editor.selected = selected;
  $("editor-message").textContent = "";
  updateEditor();
}

function cancelZoneDrag() {
  editor.drag = null;
  updateEditor();
}

function undoZone() {
  if (editor.drag) return cancelZoneDrag();
  if (!editor.history.length) return;
  Object.assign(editor, editor.history.pop());
  $("editor-message").textContent = "";
  updateEditor();
}

function deleteZone(index) {
  if (index !== null && !editor.drag) setZones(editor.zones.filter((_, i) => i !== index), null);
}

function cycleZone(direction) {
  const count = editor.zones.length;
  if (!count || editor.drag) return;
  editor.selected = ((editor.selected ?? (direction > 0 ? -1 : 0)) + direction + count) % count;
  updateEditor(false);
}

function setTool(exclude) {
  editor.exclude = exclude;
  editor.selected = null;
  const changed = Boolean(editor.drag);
  editor.drag = null;
  updateEditor(changed);
}

function zoneKey(event) {
  const key = event.key;
  if (key === "Escape" && !event.ctrlKey && !event.metaKey) {
    if (event.repeat) return true;
    if (editor.drag) cancelZoneDrag();
    else if (editor.selected !== null) setTool(editor.exclude);
    else return false;
    return true;
  }
  if (!(event.target instanceof Element) || !event.target.matches("body, #tools button, .tile")) return false;
  if (event.ctrlKey || event.metaKey) {
    if (event.shiftKey || key !== "z") return false;
    if (!event.repeat) undoZone();
  } else if (key === "PageUp" || key === "PageDown") {
    cycleZone(key === "PageDown" ? 1 : -1);
  } else if (editor.selected !== null && !editor.drag) {
    const delta = {ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1]}[key];
    if (key === "Delete") deleteZone(editor.selected);
    else if (delta) setZones(adjustedZones(delta[0] / 160, delta[1] / 90,
      event.shiftKey ? {left: false, top: false} : null));
    else return false;
  } else return false;
  event.preventDefault();
  return true;
}

function inPicture(p) {
  return p.x >= 0 && p.x <= 1 && p.y >= 0 && p.y <= 1;
}

function beginZone(tile, event) {
  if (!editor?.ready || editor.saving || editor.drag || !tile.bitmap || !event.isPrimary) return;
  const p = point(tile.canvas, event);
  if (!inPicture(p)) return;
  if (event.button === 2) return deleteZone(zoneAt(p));
  if (event.button !== 0) return;
  let corner = null;
  if (editor.selected !== null) {
    corner = cornerAt(editor.zones[editor.selected], p, event.pointerType === "touch");
    if (!corner) editor.selected = zoneAt(p);
    if (editor.selected === null) return updateEditor(false);
  }
  tile.button.setPointerCapture(event.pointerId);
  editor.drag = {id: event.pointerId, start: p, corner};
  updateEditor(false);
}

function moveZone(tile, event) {
  if (!editor?.ready || editor.saving || !tile.bitmap) return;
  const {drag, selected, zones} = editor;
  if (!drag && selected === null) return;
  const p = point(tile.canvas, event);
  if (!drag) {
    const corner = cornerAt(zones[selected], p, false);
    tile.button.style.cursor = !inPicture(p) ? "default"
      : corner ? corner.left === corner.top ? "nwse-resize" : "nesw-resize"
      : zoneAt(p) !== null ? "move" : "default";
    return;
  }
  if (event.pointerId !== drag.id) return;
  const {x, y, width, height} = drag.start;
  if (width !== p.width || height !== p.height) return cancelZoneDrag();
  const dx = clamp(p.x) - x, dy = clamp(p.y) - y;
  if (!drag.moved && Math.max(Math.abs(dx * width), Math.abs(dy * height)) < 3) return;
  drag.moved = true;
  const index = selected ?? zones.length;
  const previous = previewZones()[index];
  if (selected !== null) drag.preview = adjustedZones(dx, dy, drag.corner);
  else {
    const rect = {x: Math.min(x, clamp(p.x)), y: Math.min(y, clamp(p.y)),
                  w: Math.abs(dx), h: Math.abs(dy), exclude: editor.exclude};
    drag.preview = rect.w >= 1 / 160 && rect.h >= 1 / 90 ? [...zones, rect] : zones;
  }
  if (sameZone(previous, drag.preview[index])) return;
  if (zoneTest) {
    zoneTest.revision++;
    if (!$("zone-test").classList.contains("waiting")) showScore(null);
  }
  paint(tile);
}

function finishZone(tile, event) {
  const drag = editor?.drag;
  if (!drag || event.pointerId !== drag.id) return;
  moveZone(tile, event);
  if (editor.drag !== drag) return;
  const preview = previewZones();
  editor.drag = null;
  // A tap selects. A drag with Watch or Ignore always adds a rectangle,
  // even when it starts inside another one.
  if (!drag.moved && editor.selected === null) editor.selected = zoneAt(drag.start);
  if (tile.bitmap && preview !== editor.zones) setZones(preview);
  else updateEditor(Boolean(drag.moved));
}

async function openEditor() {
  if (!focusTile?.camera.zones || !focusTile.bitmap) return notice("Wait for a camera preview.");
  leaveFullscreen();
  $("notice").hidden = true;
  const draft = {zones: [], history: [], selected: null, exclude: false, ready: false, saving: false};
  editor = draft;
  syncActivity();
  $("editor-camera").textContent = focusTile.camera.name;
  $("editor").hidden = false;
  $("wall").classList.add("editing");
  focusTile.button.title = "";
  $("focus-bar").hidden = $("events-tab").disabled = $("live-tab").disabled = true;
  $("editor-message").textContent = "Loading zones…";
  $("sensitivity").value = 50;
  updateEditor();
  try {
    const {value, etag} = await api(cameraPath(focusTile.camera.id) + "/zones", {tagged: true});
    if (editor !== draft) return;
    if (!etag) throw new Error("Missing zone version");
    editor.etag = etag;
    editor.zones = value.zones;
    editor.ready = true;
    $("sensitivity").value = value.sensitivity;
    $("editor-message").textContent = "";
    updateEditor();
  } catch {
    if (editor === draft) $("editor-message").textContent = "Couldn’t load zones. Close and try again.";
  }
}
$("edit").onclick = openEditor;

function closeEditor() {
  if (editor.saving) return;
  editor = null;
  syncZoneTest();
  syncActivity();
  $("editor").hidden = true;
  $("wall").classList.remove("editing");
  focusTile.button.style.cursor = "";
  focusTile.button.title = "Back to all cameras";
  focusTile.button.setAttribute("aria-label", focusTile.button.title);
  $("focus-bar").hidden = $("events-tab").disabled = $("live-tab").disabled = false;
  paint(focusTile);
  $("edit").focus();
}

$("include").onclick = () => setTool(false);
$("exclude").onclick = () => setTool(true);
$("zone-edit").onclick = () => cycleZone(editor.selected === null ? -1 : 1);
$("delete-zone").onclick = () => deleteZone(editor.selected);
$("sensitivity").oninput = () => {
  $("level").value = $("sensitivity").value;
  syncZoneTest();
};
$("cancel").onclick = closeEditor;
$("clear-zones").onclick = () => setZones([], null);
$("undo-zone").onclick = undoZone;
$("editor").onsubmit = async event => {
  event.preventDefault();
  if ($("save").disabled) return;
  const draft = editor;
  if (draft.stale) return openEditor();
  editor.saving = true;
  $("editor-message").textContent = "Saving…";
  updateEditor();
  try {
    const body = {zones: draft.zones, sensitivity: Number($("sensitivity").value)};
    const result = await api(cameraPath(focusTile.camera.id) + "/zones",
                             {method: "PUT", body, ifMatch: draft.etag});
    if (editor !== draft) return;
    draft.saving = false;
    if (result?.durable === false) {
      draft.ready = false;
      $("editor-message").textContent = "Zones updated. Disk sync failed, so a crash could lose this change.";
      return updateEditor();
    }
    closeEditor();
    notice("Motion zones saved");
  } catch (error) {
    if (editor !== draft) return;
    draft.saving = false;
    const message = $("editor-message");
    if (["412", "428"].includes(error.message)) {
      draft.ready = false;
      draft.stale = true;
      message.textContent = "Zones changed elsewhere. Reload to discard this draft and see the latest settings.";
    } else if (["400", "422"].includes(error.message)) {
      message.textContent = "Check the zones. Leave part of the frame active.";
    } else if (error.message === "413") {
      message.textContent = "Too many zones. Remove some and try again.";
    } else if (error.message === "409") {
      message.textContent = "Couldn’t update the current settings. Try saving again.";
    } else {
      message.textContent = "Couldn’t confirm the save. Reopen the editor to check.";
    }
    updateEditor();
  }
};

// A buffered frame needs no network request. Recheck the session before
// revealing it after a tab switch or a screen lock.
async function resumeEvents() {
  const controller = new AbortController();
  accessCheck = controller;
  try {
    const grants = await api("/cameras", {controller});
    if (accessCheck !== controller) return;
    if (!allowedEvents(grants, $("camera").value)) return signIn("Access changed. Sign in again.");
    accessCheck = null;
    $("history").classList.remove("checking");
    if (activeClip?.waiting) return playClip($("clips").selectedIndex, false, activeClip.seek);
    applySeek();
    updateInspection();
    if (activeClip?.pendingError) playbackError(grants);
  } catch {
    if (accessCheck === controller) signIn("Couldn’t verify access. Sign in again.");
  }
}

document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    if ($("jump-dialog").open) clearJump();
    if (editor?.drag) cancelZoneDrag();
    cancelScrub(false);
    player.pause();
    if (activeClip) activeClip.play = false;
    updateInspection();
  }
  syncZoneTest();
  if (session && !$("history").hidden) {
    if (document.hidden) {
      accessCheck?.abort();
      accessCheck = null;
      $("history").classList.add("checking");
    } else {
      resumeEvents();
    }
  }
  syncPreviews();
});
if (logoutPending()) retryLogout();
else openSession();
