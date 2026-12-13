"use strict";

const $ = id => document.getElementById(id);
const player = document.querySelector("video");
const clamp = (n, min = 0, max = 1) => Math.min(max, Math.max(min, n));
const time = new Intl.DateTimeFormat(undefined, {hour: "2-digit", minute: "2-digit", second: "2-digit"});
const date = new Intl.DateTimeFormat(undefined, {month: "short", day: "numeric"});
const timestamp = seconds => `${date.format(seconds * 1000)} · ${time.format(seconds * 1000)}`;
let session = null, epoch = 0, tiles = [], focusTile = null, editor = null;
let noticeTimer, clockTimer, eventRequest, selectedEvent, activeClip;
let activityOn = false, activityRequest, activityTimer, highlightTimer;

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
    if (response.status !== 204) {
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
  activityOn = false;
  $("activity-dialog").close();
  $("activity-list").replaceChildren();
  syncActivity();
  clearTimeout(clockTimer);
  leaveFullscreen();
  tiles.forEach(stopPreview);
  tiles = [];
  stopEvents();
  $("app").hidden = true;
  $("wall").replaceChildren();
  $("camera").replaceChildren();
  $("username").textContent = $("editor-camera").textContent = "";
  $("welcome").hidden = false;
  $("login").reset();
  $("key").type = "password";
  $("reveal").setAttribute("aria-pressed", "false");
  $("credentials").disabled = false;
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
$("logout").onclick = async () => {
  signIn("Signing out…");
  $("credentials").disabled = true;
  try {
    await api("/logout", {method: "POST", body: {}});
    $("login-message").textContent = "";
  } catch {
    $("login-message").textContent = "Couldn’t confirm sign out. Reconnect and sign out again.";
  } finally {
    $("credentials").disabled = false;
  }
};

function selectView(view) {
  $("notice").hidden = true;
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
    if (editor || !tile.bitmap || !event.deltaY) return;
    event.preventDefault();
    zoom(tile, tile.zoom * (event.deltaY < 0 ? 1.25 : 0.8), point(tile, event));
  }, {passive: false});
  button.onpointerdown = event => beginZone(tile, event);
  button.onpointermove = event => moveZone(tile, event);
  button.onpointerup = event => finishZone(tile, event);
  button.onpointercancel = button.onlostpointercapture = () => {
    if (editor?.drag) {
      editor.drag = null;
      updateEditor();
    }
  };
  $("wall").append(button);
  return tile;
}

function showWall(tile = null) {
  if (editor || !tiles.length) return;
  stopEvents();
  selectView("live");
  const previous = focusTile;
  focusTile = tile;
  const count = tiles.length;
  const columns = Math.ceil(Math.sqrt(count));
  const layout = count === 10 ? "featured" : count === 2 ? "pair" : count === 1 ? "single" : "";
  $("wall").className = tile ? "focused" : `cols${columns} ${layout}`;
  $("overview").hidden = Boolean(tile);
  $("focus-bar").hidden = !tile;
  $("step").hidden = count < 2;
  $("edit").hidden = !tile?.camera.zones;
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
}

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

function point(tile, event) {
  const rect = tile.canvas.getBoundingClientRect();
  const scale = Math.min(rect.width / tile.canvas.width, rect.height / tile.canvas.height);
  const width = tile.canvas.width * scale, height = tile.canvas.height * scale;
  return {
    x: (event.clientX - rect.left - (rect.width - width) / 2) / width,
    y: (event.clientY - rect.top - (rect.height - height) / 2) / height
  };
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
    for (const zone of editor.zones) drawZone(ctx, zone, width, height);
    if (editor.drag) drawZone(ctx, editor.drag.rect, width, height);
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

function zoom(tile, value, at = {x: 0.5, y: 0.5}) {
  const next = clamp(value, 1, 8);
  for (const axis of ["x", "y"]) {
    tile[axis] = clamp(tile[axis] + clamp(at[axis]) * (1 / tile.zoom - 1 / next), 0, 1 - 1 / next);
  }
  tile.zoom = next;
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
$("live-tab").onclick = $("back").onclick = () => showWall();
$("previous").onclick = () => step(-1);
$("next").onclick = () => step(1);
$("zoom-in").onclick = () => zoom(focusTile, focusTile.zoom * 1.25);
$("zoom-out").onclick = () => zoom(focusTile, focusTile.zoom * 0.8);
$("zoom-reset").onclick = () => zoom(focusTile, 1);
document.addEventListener("keydown", event => {
  if (!focusTile || event.altKey || event.ctrlKey || event.metaKey) return;
  if (event.key === "Escape") {
    if (editor) closeEditor();
    else showWall();
  } else if (!editor) {
    if (event.key === "ArrowLeft") step(-1);
    if (event.key === "ArrowRight") step(1);
    if (event.key === "+" || event.key === "=") $("zoom-in").click();
    if (event.key === "-") $("zoom-out").click();
    if (event.key === "0") $("zoom-reset").click();
  }
});

// Event playback never creates another camera connection.
function resetPlayer() {
  selectedEvent = null;
  activeClip = null;
  player.pause();
  player.removeAttribute("src");
  player.load();
  $("player").hidden = $("codec-warning").hidden = true;
  $("download-clip").removeAttribute("href");
  $("clips").replaceChildren();
  $("event-time").textContent = "";
}

function stopEvents() {
  eventRequest?.abort();
  eventRequest = null;
  $("event-list").replaceChildren();
  resetPlayer();
}

function playClip(index, play) {
  const clip = selectedEvent.clips[index];
  const camera = $("camera").value;
  const path = "/api" + cameraPath(camera) + "/clips/" + segment(clip.id);
  activeClip = {camera, path, play, tried: false};
  $("clips").selectedIndex = index;
  $("download-clip").href = path;
  $("codec-warning").hidden = true;
  player.src = path;
  if (play) player.play().catch(() => {});
}

function chooseEvent(event, button, play) {
  const old = $("event-list").querySelector("[aria-current]");
  old?.removeAttribute("aria-current");
  button.setAttribute("aria-current", "true");
  selectedEvent = event;
  $("player-message").hidden = true;
  $("player").hidden = false;
  $("event-time").textContent = timestamp(event.start);
  $("clips").replaceChildren();
  event.clips.forEach((clip, index) => {
    $("clips").add(new Option(`Clip ${index + 1} of ${event.clips.length} · ${time.format(clip.start * 1000)}`, index));
  });
  playClip(0, play);
}

function eventsMessage(text) {
  $("player-message").hidden = false;
  $("player-message").textContent = text;
}

async function loadEvents() {
  stopEvents();
  const controller = new AbortController();
  eventRequest = controller;
  eventsMessage("Loading events…");
  try {
    const data = await api(cameraPath($("camera").value) + "/events", {controller});
    if (controller !== eventRequest) return;
    const rows = data.events.filter(e => e.clips.length).sort((a, b) => b.start - a.start);
    if (!rows.length) return eventsMessage("No motion events yet.");
    for (const row of rows) {
      const button = document.createElement("button");
      button.className = "event";
      button.textContent = timestamp(row.start);
      const duration = document.createElement("span");
      const seconds = Math.max(1, Math.round(row.end - row.start));
      duration.textContent = seconds < 60 ? seconds + "s" : `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
      button.append(duration);
      button.onclick = () => chooseEvent(row, button, true);
      $("event-list").append(button);
    }
    $("event-list").scrollTop = 0;
    chooseEvent(rows[0], $("event-list").firstElementChild, false);
  } catch {
    if (controller === eventRequest) eventsMessage("Couldn’t load events. Try refreshing.");
  }
}

function showEvents() {
  if (editor || !$("camera").options.length) return;
  if (focusTile?.camera.events) $("camera").value = focusTile.camera.id;
  focusTile = null;
  selectView("events");
  syncPreviews();
  document.title = "Events · Kestrel";
  loadEvents();
}
$("events-tab").onclick = showEvents;
$("camera").onchange = $("refresh").onclick = loadEvents;
$("clips").onchange = () => playClip($("clips").selectedIndex, true);
player.onended = () => {
  const index = $("clips").selectedIndex + 1;
  if (selectedEvent && index < selectedEvent.clips.length) playClip(index, true);
};
player.onloadedmetadata = () => {
  if (!activeClip?.tried || !player.currentSrc.endsWith("/compatible")) return;
  $("codec-warning").hidden = true;
  if (activeClip.resume > 0 && activeClip.resume < player.duration) player.currentTime = activeClip.resume;
};
player.onerror = async () => {
  const clip = activeClip, error = player.error;
  if (!clip || !error || (player.currentSrc && player.currentSrc !== player.src)) return;
  const status = $("codec-warning");
  status.hidden = false;
  if (!clip.tried && [MediaError.MEDIA_ERR_DECODE, MediaError.MEDIA_ERR_SRC_NOT_SUPPORTED].includes(error.code)) {
    clip.tried = true;
    clip.resume = player.currentTime;
    const play = clip.play || !player.paused;
    status.textContent = "Preparing browser playback…";
    try {
      // A rejected media request can look like an unsupported codec. Recheck
      // access before requesting a conversion, and respect any new selection.
      const grants = await api("/cameras");
      if (activeClip !== clip) return;
      if (grants.username !== session.username || !grants.cameras.some(c => c.id === clip.camera && c.events)) {
        return signIn("Access changed. Sign in again.");
      }
      player.src = clip.path + "/compatible";
      if (play && !document.hidden) player.play().catch(() => {});
      return;
    } catch {
      if (activeClip !== clip) return;
    }
  }
  status.textContent = "This clip couldn’t play here. Download it to try another player.";
};

// Edit an independent draft on the full source frame. Zoom is restored on exit.
function drawZone(ctx, zone, width, height) {
  const rect = [zone.x * width, zone.y * height, zone.w * width, zone.h * height];
  ctx.fillStyle = zone.exclude ? "#ff784340" : "#43ecc139";
  ctx.strokeStyle = zone.exclude ? "#ff956a" : "#6dffcd";
  ctx.lineWidth = Math.max(1.5, width / 360);
  ctx.setLineDash(zone.exclude ? [ctx.lineWidth * 4, ctx.lineWidth * 2] : []);
  ctx.fillRect(...rect);
  ctx.strokeRect(...rect);
}

function setTool(exclude) {
  editor.exclude = exclude;
  $("include").setAttribute("aria-pressed", String(!exclude));
  $("exclude").setAttribute("aria-pressed", String(exclude));
}

function updateEditor() {
  $("tools").disabled = !editor.ready || editor.saving;
  $("save").disabled = !editor.stale && ($("tools").disabled || Boolean(editor.drag));
  $("save").textContent = editor.stale ? "Reload zones" : "Save zones";
  $("cancel").disabled = editor.saving;
  $("cancel").textContent = editor.ready ? "Cancel" : "Close";
  $("undo-zone").disabled = !editor.history.length;
  $("clear-zones").disabled = !editor.zones.length;
  $("level").value = $("sensitivity").value;
  paint(focusTile);
}

function setZones(zones) {
  editor.history.push(editor.zones);
  editor.zones = zones;
  $("editor-message").textContent = "";
  updateEditor();
}

function beginZone(tile, event) {
  if (!editor?.ready || editor.saving || editor.drag || !tile.bitmap || event.button !== 0) return;
  const {x, y} = point(tile, event);
  if (x < 0 || y < 0 || x > 1 || y > 1) return;
  tile.button.setPointerCapture(event.pointerId);
  editor.drag = {id: event.pointerId, x, y, rect: {x, y, w: 0, h: 0, exclude: editor.exclude}};
  updateEditor();
}
function moveZone(tile, event) {
  const drag = editor?.drag;
  if (!drag || event.pointerId !== drag.id) return;
  const p = point(tile, event);
  const x = clamp(p.x), y = clamp(p.y);
  drag.rect = {x: Math.min(x, drag.x), y: Math.min(y, drag.y),
               w: Math.abs(x - drag.x), h: Math.abs(y - drag.y), exclude: editor.exclude};
  paint(tile);
}
function finishZone(tile, event) {
  if (editor?.drag?.id !== event.pointerId) return;
  moveZone(tile, event);
  const rect = editor.drag.rect;
  editor.drag = null;
  if (tile.bitmap && rect.w >= 1 / 160 && rect.h >= 1 / 90) setZones([...editor.zones, rect]);
  else updateEditor();
}

async function openEditor() {
  if (!focusTile?.camera.zones || !focusTile.bitmap) return notice("Wait for a camera preview.");
  leaveFullscreen();
  $("notice").hidden = true;
  const draft = {zones: [], history: [], ready: false, saving: false};
  editor = draft;
  syncActivity();
  $("editor-camera").textContent = focusTile.camera.name;
  $("editor").hidden = false;
  $("wall").classList.add("editing");
  $("focus-bar").hidden = $("events-tab").disabled = $("live-tab").disabled = true;
  $("editor-message").textContent = "Loading zones…";
  $("sensitivity").value = 50;
  setTool(false);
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
  syncActivity();
  $("editor").hidden = true;
  $("wall").classList.remove("editing");
  $("focus-bar").hidden = $("events-tab").disabled = $("live-tab").disabled = false;
  paint(focusTile);
  $("edit").focus();
}

$("include").onclick = () => setTool(false);
$("exclude").onclick = () => setTool(true);
$("sensitivity").oninput = () => { $("level").value = $("sensitivity").value; };
$("cancel").onclick = closeEditor;
$("clear-zones").onclick = () => setZones([]);
$("undo-zone").onclick = () => {
  editor.zones = editor.history.pop();
  updateEditor();
};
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

document.addEventListener("visibilitychange", () => {
  if (document.hidden) player.pause();
  syncPreviews();
});
openSession();
