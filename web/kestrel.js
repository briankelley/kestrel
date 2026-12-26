"use strict";

const $ = id => document.getElementById(id);
const player = document.querySelector("video");
const clamp = (n, min = 0, max = 1) => Math.min(max, Math.max(min, n));
let time, date, preciseTime;
const timestamp = seconds => `${date.format(Math.round(seconds * 1000))} · ${time.format(Math.round(seconds * 1000))}`;
const slider = $("timeline");
let timeline, scrub;
let session = null, epoch = 0, tiles = [], focusTile = null, editor = null;
let noticeTimer, clockTimer, eventRequest, selectedEvent, activeClip;
let eventAt = null, followedClip = null, eventPage = null, eventBounds = {};
let activityOn = false, activityRequest, activityTimer, highlightTimer;
let dataSaver = false;
let zoneTest = null;
const accessStatus = $("access-status");
const viewBlocked = () => document.hidden || !accessStatus.hidden;
let accessTimer, accessRequest, accessDue;

function notice(text) {
  clearTimeout(noticeTimer);
  $("notice").textContent = text;
  $("notice").hidden = false;
  noticeTimer = setTimeout(() => { $("notice").hidden = true; }, 2500);
}

// Cookies on the same host can cross ports. This second half of the
// session stays in this tab's origin and never enters a URL or a message.
const proofKey = "kestrel-tab-proof";
const validProof = value => typeof value === "string" && /^[a-fA-F0-9]{64}$/.test(value);
// Duplicate tabs inherit a random login ID along with the proof. Only this
// independent, non-authorizing ID may identify the login in a peer message.
const loginKey = "kestrel-tab-login";
const validId = id => typeof id === "string" && /^[0-9a-f]{32}$/.test(id);
function randomId() {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), n => n.toString(16).padStart(2, "0")).join("");
}
// A duplicate tab inherits sessionStorage. Keep its paging history
// independent with a fresh, non-authorizing identifier per document.
const archiveTab = randomId();
let proof = null, retiringProof = null, loginId = null;
try {
  const saved = sessionStorage.getItem(proofKey);
  if (validProof(saved)) {
    proof = saved;
    loginId = sessionStorage.getItem(loginKey);
    if (!validId(loginId)) {
      loginId = randomId();
      sessionStorage.setItem(loginKey, loginId);
    }
  } else if (saved?.startsWith("logout:") && validProof(saved.slice(7))) retiringProof = saved.slice(7);
} catch { /* Without tab storage the session ends on reload. */ }

function setProof(value, retiring = false) {
  proof = retiring ? null : value;
  retiringProof = retiring ? value : null;
  loginId = proof ? randomId() : null;
  try {
    if (value) sessionStorage.setItem(proofKey, retiring ? "logout:" + value : value);
    else sessionStorage.removeItem(proofKey);
    if (loginId) sessionStorage.setItem(loginKey, loginId);
    else sessionStorage.removeItem(loginKey);
  } catch { /* Keep the proof only in memory. */ }
}

// Ignore late responses after a sign-out or a change of account.
async function api(path, {body, method = "GET", controller = new AbortController(), jpeg = false,
                         compact = false, seen, tagged = false, ifMatch, timeout = jpeg ? 3000 : 12000} = {}) {
  const start = epoch;
  const timer = setTimeout(() => controller.abort(), timeout);
  try {
    const headers = body ? {"Content-Type": "application/json"} : {};
    const credential = path === "/logout" ? retiringProof : proof;
    if (path !== "/login" && credential) headers["X-Kestrel-Session"] = credential;
    if (path.endsWith("/events")) headers["X-Kestrel-Tab"] = archiveTab;
    if (ifMatch) headers["If-Match"] = ifMatch;
    if (jpeg && compact) headers["X-Kestrel-Preview"] = "tile";
    if (jpeg && seen) headers["If-None-Match"] = seen;
    const response = await fetch("/api" + path, {
      method, mode: "same-origin", credentials: "same-origin", redirect: "error",
      cache: "no-store", signal: controller.signal, headers,
      body: body ? JSON.stringify(body) : undefined
    });
    if (response.status === 304 && jpeg && seen && start === epoch &&
        response.headers.get("ETag") === seen) return {unchanged: true};
    if (response.status === 401 && session && start === epoch) signIn("Session expired. Sign in again.");
    if (!response.ok) throw new Error(String(response.status));
    // A mismatched cookie and proof (401) cannot confirm retirement.
    // Only login sets a cookie. Late logout responses must never reset
    // another account that has since signed in on this origin.
    if (path === "/logout") {
      if (response.status !== 204 || start !== epoch) throw new Error("Unconfirmed");
      return;
    }
    // A successful login can change the shared cookie even if another
    // tab has already invalidated the request that initiated the change.
    if (path === "/login") {
      notifyTabs("reset");
      if (start !== epoch && (session || proof)) invalidateTab("reset");
      if (start !== epoch) throw new Error("Session changed");
      const issued = response.headers.get("X-Kestrel-Session");
      if (response.status !== 204 || !validProof(issued)) throw new Error("Missing session proof");
      setProof(issued);
      return;
    }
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

function signIn(message = "", pendingLogout = false) {
  epoch++;
  setProof(pendingLogout ? proof || retiringProof : null, pendingLogout);
  session = null;
  stopAccessCheck();
  accessStatus.hidden = true;
  focusTile = null;
  editor = null;
  syncZoneTest();
  $("editor").reset();
  $("editor").hidden = true;
  $("zone-number").textContent = $("editor-message").textContent = "";
  activityOn = false;
  $("show-motion-bar").checked = true;
  setDataSaver(false);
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
  setSpeed(1);
  selectView("empty");
  $("app").hidden = true;
  $("wall").replaceChildren();
  $("camera").replaceChildren();
  $("health").textContent = $("notice").textContent = "";
  $("username").textContent = $("editor-camera").textContent = "";
  $("welcome").hidden = false;
  $("login").reset();
  $("key").type = "password";
  $("reveal").setAttribute("aria-pressed", "false");
  $("retry-logout").hidden = $("dismiss-logout").hidden = true;
  $("session-retry").hidden = true;
  $("credentials").hidden = $("credentials").disabled = false;
  $("login-message").textContent = message;
  document.title = "Kestrel";
}

async function openSession() {
  const start = epoch;
  $("session-retry").hidden = true;
  $("login-message").textContent = "Checking access…";
  try {
    const grants = await api("/cameras");
    if (start !== epoch) return;
    session = grants;
    $("welcome").hidden = true;
    $("app").hidden = false;
    $("sample").hidden = !session.sample;
    $("username").textContent = session.username;
    const live = session.cameras.filter(c => c.live);
    $("activity-controls").hidden = session.sample || !live.length;
    $("activity-label").textContent = session.motion_only ? "Motion" : "Recorder";
    $("activity-title").textContent = session.motion_only ? "Motion alerts" : "Recorder status";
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
    if (document.hidden) coverView();
    else scheduleAccessCheck();
  } catch (error) {
    if (start !== epoch) return;
    if (!session && proof && !["401", "403"].includes(error.message)) {
      // The companion may be restarting. No camera request is allowed
      // until we have a fresh grant list for this proof.
      $("credentials").hidden = $("credentials").disabled = true;
      $("login-message").textContent = "Can’t verify access. Check your connection and retry.";
      $("session-retry").hidden = false;
      $("retry-session").focus();
      return;
    }
    signIn(["401", "403"].includes(error.message) ? "Session expired. Sign in again." :
      "Couldn’t reach Kestrel. Check your connection.");
  }
}
$("retry-session").onclick = () => {
  if (proof && !$("session-retry").hidden) openSession();
};

$("login").onsubmit = async event => {
  event.preventDefault();
  if ($("credentials").disabled) return;
  markLogout(null);
  $("retry-logout").hidden = $("dismiss-logout").hidden = true;
  setProof(null);
  const start = epoch;
  const body = {username: $("account").value.trim(), key: $("key").value};
  $("credentials").disabled = true;
  $("login-message").textContent = "Signing in…";
  try {
    await api("/login", {method: "POST", body});
    if (start === epoch) await openSession();
  } catch (error) {
    if (start !== epoch) return;
    $("credentials").disabled = false;
    $("login-message").textContent = error.message === "401" ? "Check the account name and access key."
      : error.message === "429" ? "Too many attempts. Try again later." : "Unable to sign in. Try again.";
  } finally {
    if (start === epoch) $("key").value = "";
  }
};
$("reveal").onclick = () => {
  const show = $("key").type === "password";
  $("key").type = show ? "text" : "password";
  $("reveal").setAttribute("aria-pressed", String(show));
};
// A pending sign-out retains the proof for a retry, including after reload.
// Never reopen the wall while waiting for confirmation.
const logoutFlag = "kestrel-logout-pending";
let logoutId = history.state?.[logoutFlag];
try { logoutId = sessionStorage.getItem(logoutFlag) || logoutId; }
catch { /* Tab storage can be disabled. */ }
const logoutPending = () => Boolean(retiringProof || logoutId);

function markLogout(id) {
  logoutId = id;
  try {
    if (id) sessionStorage.setItem(logoutFlag, id);
    else sessionStorage.removeItem(logoutFlag);
    if (!history.state?.[logoutFlag]) return;
  } catch { /* Private browsing can block tab storage. */ }
  try { history.replaceState({[logoutFlag]: id}, ""); }
  catch { /* This page can still retry without either persistence mechanism. */ }
}

function retryLogout(message = "Couldn’t confirm sign-out. Reconnect and retry.", canSignIn = false) {
  if (!retiringProof) {
    markLogout(null);
    return signIn("Retry sign-out in the original tab. This tab has no session to retire.");
  }
  $("login-message").textContent = message;
  $("credentials").hidden = $("credentials").disabled = !canSignIn;
  $("dismiss-logout").hidden = !canSignIn;
  $("retry-logout").hidden = false;
  $("retry-logout").focus();
}

// Visible windows share the cookie but can play buffered footage without
// contacting the server. Never send a cookie or proof between tabs.
// Cover the pictures until this tab has confirmed its own access.
const channelName = "kestrel-session";
let peers;
function invalidateTab(message) {
  if (typeof message !== "string") return;
  const match = /^(lock|retired):([0-9a-f]{32})(?::([0-9a-f]{32}))?$/.exec(message);
  const signal = match?.[1] ?? message, id = match?.[2];
  if (signal !== "lock" && signal !== "reset" && signal !== "retired") return;
  if (signal === "retired" && (!id || id !== logoutId || match[3])) return;
  // A delayed lock must never move a newer login's proof into a retry.
  if (signal === "lock" && proof && (!loginId || match?.[3] !== loginId)) return;
  // The wall is already cleared. Neither another lock nor a delayed login
  // reset proves retirement. Keep this request and its retry proof intact
  // until our own 204 or its matching retirement acknowledgment arrives.
  if (!session && logoutPending() && signal !== "retired") {
    if (signal === "reset" && $("retry-logout").hidden) {
      $("login-message").textContent = "Another tab signed in. Sign-out is not confirmed yet.";
    }
    return;
  }
  // Login notifications can arrive after a newer sign-in. Cancel any
  // older grant check before verifying this proof against the shared cookie.
  if (signal === "reset" && proof) {
    if (session) {
      suspend();
      checkAccess();
    } else {
      epoch++;
      $("key").value = "";
      openSession();
    }
    return;
  }
  markLogout(signal === "lock" ? id || randomId() : null);
  signIn("Session changed in another tab. Sign in again.", signal === "lock");
  if (signal === "lock") retryLogout("Sign-out started in another tab. Retry if needed.");
}
try {
  peers = new BroadcastChannel(channelName);
  peers.onmessage = event => invalidateTab(event.data);
} catch {
  window.addEventListener("storage", event => {
    if (event.key === channelName) invalidateTab(event.newValue);
  });
}
function notifyTabs(signal) {
  if (peers) return peers.postMessage(signal);
  try {
    localStorage.setItem(channelName, signal);
    localStorage.removeItem(channelName);
  } catch { /* Tab storage can be disabled. Recheck on return as usual. */ }
}

$("logout").onclick = $("access-logout").onclick = $("session-logout").onclick =
$("retry-logout").onclick = async () => {
  if (!proof && !retiringProof) return retryLogout();
  const initial = loginId;
  // Retain one correlation ID on retries so a delayed reply can only
  // release the corresponding lock in another tab.
  const id = !proof && validId(logoutId) ? logoutId : randomId();
  markLogout(id);
  signIn("Signing out…", true);
  const start = epoch;
  if (initial) notifyTabs("lock:" + id + ":" + initial);
  $("credentials").hidden = $("credentials").disabled = true;
  try {
    await api("/logout", {method: "POST", body: {}});
  } catch (error) {
    if (start !== epoch) return;
    if (error.message === "401") {
      retryLogout("Sign-out not confirmed. Your session changed. Retry or sign in again.", true);
    } else retryLogout();
    return;
  }
  if (start !== epoch) return;
  notifyTabs("retired:" + id);
  setProof(null);
  markLogout(null);
  $("login-message").textContent = "";
  $("credentials").hidden = $("credentials").disabled = false;
  $("account").focus();
};

$("dismiss-logout").onclick = () => {
  if ($("dismiss-logout").hidden || !retiringProof) return;
  markLogout(null);
  signIn("Sign-out was not confirmed. This tab forgot its session.");
  $("account").focus();
};

function selectView(view) {
  $("notice").hidden = true;
  $("compare").hidden = view !== "events" || $("camera").length < 2;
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
  button.onclick = event => {
    // Pointer capture still delivers a click after a drag. Keyboard and
    // assistive activation have no click count and must always work.
    if (editor) {
      if (!event.detail) addZone();
    } else if (!event.detail || !tile.dragged) showWall(focusTile ? null : tile);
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
  button.onpointerdown = event => editor ? beginZone(tile, event) : beginPicture(tile, event);
  button.onpointermove = event => editor ? moveZone(tile, event) : movePicture(tile, event);
  button.onpointerup = event => {
    if (editor) return finishZone(tile, event);
    movePicture(tile, event);
    if (gesture?.points.delete(event.pointerId) && !gesture.points.size) gesture = null;
  };
  button.onpointercancel = button.onlostpointercapture = event => {
    if (gesture?.points.has(event.pointerId)) cancelPicture();
    if (editor?.drag?.id === event.pointerId) cancelZoneDrag();
  };
  button.oncontextmenu = event => { if (editor) event.preventDefault(); };
  $("wall").append(button);
  return tile;
}

function labelTile(tile) {
  const action = focusTile ? "Back to all cameras" : "Open " + tile.camera.name;
  tile.button.setAttribute("aria-label", focusTile ? action + " from " + tile.camera.name : action);
  tile.button.title = tile.zoom > 1 ? action + (focusTile ? " · Drag or Shift + arrows to pan" : " · Drag to pan") : action;
  tile.button.classList.toggle("magnified", tile.zoom > 1);
}

function showWall(tile = null) {
  if (editor || !tiles.length) return;
  cancelPicture();
  const previous = focusTile;
  for (const type of ["touchstart", "touchmove"]) {
    previous?.canvas.removeEventListener(type, claimGesture);
    tile?.canvas.addEventListener(type, claimGesture, {passive: false});
  }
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
    labelTile(item);
  }
  if (!tile) leaveFullscreen();
  if (tile) updateZoom(tile);
  document.title = tile ? tile.camera.name + " · Kestrel" : "Wall · Kestrel";
  if (tile || previous) (tile || previous).button.focus({preventScroll: true});
  if (!tile && previous) previous.button.scrollIntoView({block: "nearest"});
  syncPreviews();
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
function layoutWall(event) {
  updateWallPaging();
  syncTiles(event?.type === "scroll");
  if (gesture && frameMoved(gesture.frame, picture(gesture.tile.canvas))) cancelPicture();
  // A quiet camera can keep returning 304. Repaint labels and handles in
  // display pixels immediately, even without a new source frame.
  if (editor && focusTile.bitmap) {
    if (editor.drag && frameMoved(editor.drag.start, picture(focusTile.canvas))) return cancelZoneDrag();
    paint(focusTile);
  }
}
$("wall").onscroll = layoutWall;
new ResizeObserver(layoutWall).observe($("wall"));

function step(direction) {
  if (focusTile && !editor) showWall(tiles[(tiles.indexOf(focusTile) + direction + tiles.length) % tiles.length]);
}

function updateHealth() {
  const visible = tiles.filter(t => t.mode);
  const count = visible.filter(t => t.bitmap).length;
  const health = $("health");
  if (visible.length < tiles.length) {
    health.textContent = `${count}/${visible.length} ready · ${tiles.length} total`;
    health.title = "Only cameras in view request previews.";
  } else {
    health.textContent = `${count} of ${visible.length} ${session.sample ? "previews" : "connected"}`;
    health.title = "";
  }
  health.classList.toggle("ready", count > 0 && count === visible.length);
}

// Recorder status is separate from the browser preview's connection dot.
// Only the visible wall polls, with one request for all authorized cameras.
const recorderStates = {
  connecting: "Connecting", watching: "Watching", recording: "Recording",
  retry: "Reconnecting", denied: "Login failed", stalled: "No frames"
};

// The sound is generated here, only after a gesture in this tab. Never
// queue audio across a reconnect or leave a context running off the wall.
let audio, nextChime = 0;
function soundState(enabled) {
  $("chime").setAttribute("aria-pressed", String(enabled));
  $("chime").title = enabled ? "Mute motion sound" : "Enable motion sound";
  $("chime").querySelector("use").setAttribute("href", enabled ? "#audible" : "#muted");
  $("chime").querySelector("span").textContent = enabled ? "Sound on" : "Sound off";
}

function muteChime() {
  if (!audio) return;
  const context = audio;
  audio = null;
  context.close().catch(() => {});
  soundState(false);
}

$("chime").onclick = async () => {
  if (audio) return muteChime();
  if ($("motion-bar").hidden || viewBlocked()) return;
  let context;
  try {
    context = audio = new AudioContext();
    await context.resume();
    if (audio !== context) return;
    if (context.state !== "running") throw new Error();
    soundState(true);
    context.onstatechange = () => {
      if (audio === context && context.state !== "running") muteChime();
    };
  } catch {
    if (context && audio !== context) return;
    muteChime();
    notice("Sound unavailable in this browser.");
  }
};

function chime() {
  const now = performance.now();
  if (audio?.state !== "running" || $("motion-bar").hidden || viewBlocked() ||
      now < nextChime || Date.now() > accessDue + accessTimeout) return;
  try {
    const tone = audio.createOscillator(), volume = audio.createGain();
    const start = audio.currentTime;
    tone.frequency.value = 740;
    volume.gain.setValueAtTime(0, start);
    volume.gain.linearRampToValueAtTime(0.09, start + 0.012);
    volume.gain.exponentialRampToValueAtTime(0.0001, start + 0.28);
    tone.connect(volume);
    volume.connect(audio.destination);
    tone.start(start);
    tone.stop(start + 0.3);
    nextChime = now + 15000;
  } catch {
    muteChime();
    notice("Sound unavailable in this browser.");
  }
}

function activeMotion(tile, now) {
  return Boolean(session?.motion_only && tile.camera.motion !== false && tile.highlight && tile.status?.state === "watching"
    && tile.motionUntil > now && tile.motionExpiry > Date.now());
}

const motionLinks = $("motion-links");
function motionEdges() {
  const right = motionLinks.scrollWidth - motionLinks.clientWidth - motionLinks.scrollLeft;
  motionLinks.classList.toggle("more-left", motionLinks.scrollLeft > 1);
  motionLinks.classList.toggle("more-right", right > 1);
}
motionLinks.onscroll = motionEdges;
new ResizeObserver(motionEdges).observe(motionLinks);
motionLinks.onwheel = event => {
  if (event.ctrlKey || event.metaKey || event.deltaX || !event.deltaY) return;
  const unit = event.deltaMode === 2 ? motionLinks.clientWidth : event.deltaMode === 1 ? 16 : 1;
  motionLinks.scrollLeft += event.deltaY * unit;
};

function motionLink(tile, active) {
  // Keep each button stable under a pointer or keyboard focus until expiry.
  if (!active) {
    tile.link?.remove();
    tile.link = null;
  } else if (!tile.link) {
    const button = $("motion-link").content.firstElementChild.cloneNode(true);
    button.querySelector("span").textContent = tile.camera.name;
    button.title = "Watch " + tile.camera.name + " live";
    button.setAttribute("aria-label", button.title);
    button.onclick = () => {
      if (!viewBlocked() && !$("motion-bar").hidden && tile.link === button &&
          activeMotion(tile, performance.now())) showWall(tile);
    };
    tile.link = button;
    motionLinks.append(button);
  }
}

function motionSummary(active, watched, unavailable) {
  if (active) return "Motion · " + active;
  if (unavailable) return "Recorder unavailable";
  if (!tiles.some(t => t.camera.motion !== false && t.highlight)) return "No cameras selected";
  if (watched) return "Waiting for motion";
  return tiles.some(t => t.status) ? "Check recorder" : "Checking recorder…";
}

function renderActivity() {
  clearTimeout(highlightTimer);
  const now = performance.now();
  const unavailable = !$("recorder-warning").hidden;
  const bar = activityOn && session?.motion_only && $("show-motion-bar").checked &&
    !viewBlocked() && !$("live").hidden && !editor;
  $("motion-bar").hidden = !bar;
  $("motion-options").hidden = !focusTile;
  if (!bar) muteChime();
  let next = Infinity, active = 0, watched = 0;
  for (const tile of tiles) {
    const status = tile.status;
    const motion = activeMotion(tile, now);
    if (tile.camera.motion !== false && tile.highlight && status?.state === "watching") watched++;
    if (motion) active++;
    motionLink(tile, bar && motion);
    if (motion) next = Math.min(next, tile.motionUntil - now);
    const fault = ["retry", "denied", "stalled"].includes(status?.state);
    const issue = fault || Boolean(status?.invalid_zones) || unavailable;
    const state = recorderStates[status?.state] || (unavailable ? "Unavailable" : "Checking…");
    const details = status?.invalid_zones ? state + " · Check zones" : state;
    const caption = status?.invalid_zones && !fault ? "Check zones" :
      status?.state === "retry" && tile !== focusTile ? "Retrying" : state;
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
  const count = $("motion-count");
  const text = bar ? motionSummary(active, watched, unavailable) : "";
  if (count.textContent !== text) count.textContent = text;
  count.classList.toggle("active", active > 0);
  if (bar) motionEdges();
  // A slow or failed next request cannot extend a motion highlight.
  if (next < Infinity) highlightTimer = setTimeout(renderActivity, Math.ceil(next));
}

function syncActivity() {
  $("show-activity").setAttribute("aria-pressed", String(activityOn));
  $("activity-options").hidden = !activityOn;
  if (!activityOn || !session || session.sample || !tiles.length || editor || viewBlocked() || $("live").hidden) {
    clearTimeout(activityTimer);
    activityRequest?.abort();
    activityRequest = null;
    $("recorder-warning").hidden = true;
    for (const tile of tiles) tile.status = null;
    if (!session) nextChime = 0;
  } else if (!activityRequest) {
    pollActivity();
  }
  renderActivity();
}

async function pollActivity() {
  const request = new AbortController();
  activityRequest = request;
  // Count transit time against each window. Also bound it by wall time
  // because the monotonic clock on some phones pauses during sleep.
  const start = performance.now(), wallStart = Date.now();
  let delay = 2000;
  try {
    const result = await api("/activity", {controller: request, timeout: 3000});
    if (activityRequest !== request) return;
    const statuses = new Map(result.cameras.map(status => [status.id, status]));
    let ring = false;
    for (const tile of tiles) {
      // Only a transition from a known quiet camera can make a sound.
      // Initial and post-outage snapshots may already contain motion.
      const quiet = tile.status?.state === "watching" && tile.motionUntil <= start;
      tile.status = statuses.get(tile.camera.id);
      const duration = clamp(tile.status?.motion_ms || 0, 0, 8000);
      tile.motionUntil = start + duration;
      tile.motionExpiry = wallStart + duration;
      if (quiet && activeMotion(tile, performance.now())) ring = true;
    }
    $("recorder-warning").hidden = true;
    if (ring) chime();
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
$("show-motion-bar").onchange = renderActivity;
$("motion-options").onclick = $("activity-options").onclick = () => {
  $("activity-list").replaceChildren();
  for (const tile of tiles) {
    const row = $("activity-row").content.firstElementChild.cloneNode(true);
    row.querySelector(".camera-name").textContent = tile.camera.name;
    tile.statusLabel = row.querySelector("small");
    const check = row.querySelector("input");
    check.hidden = !session.motion_only || tile.camera.motion === false;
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
  if (session && !viewBlocked() && !$("live").hidden && !focusTile) {
    $("clock").textContent = time.format(Date.now());
    clockTimer = setTimeout(clock, 1000);
  }
}

function cancelPoll(tile) {
  clearTimeout(tile.timer);
  tile.request?.abort();
  tile.request = null;
  tile.connectingSince = null;
}

function stopPreview(tile) {
  cancelPoll(tile);
  tile.mode = tile.etag = null;
  tile.button.classList.remove("ready");
  tile.button.querySelector(".placeholder").textContent = "Connecting…";
  setFrame(tile, null);
  tile.canvas.width = tile.canvas.height = 0;
}

function setFrame(tile, frame, compact = false) {
  // The requested mode changes before decoding finishes. Editing must
  // follow the actual picture, even if two variants have the same size.
  const changed = Boolean(tile.bitmap) !== Boolean(frame) || tile.compact !== compact;
  tile.compact = compact;
  if (!frame && gesture?.tile === tile) cancelPicture();
  if (frame && (!tile.bitmap || tile.bitmap.width !== frame.width || tile.bitmap.height !== frame.height)) {
    tile.canvas.style.setProperty("--aspect", frame.width / frame.height);
  }
  tile.bitmap?.close();
  tile.bitmap = frame;
  if (tile === focusTile) {
    $("edit").disabled = !frame;
    if (editor?.drag && (!frame || frame.width !== tile.canvas.width ||
        frame.height !== tile.canvas.height)) return cancelZoneDrag();
    // Invalidate the pending motion result as soon as the picture is lost.
    // Re-enable Save and sample the same draft when the picture returns.
    if (editor && changed) return updateEditor();
  }
  paint(tile);
}

function setDataSaver(enabled) {
  dataSaver = enabled;
  $("data-saver").setAttribute("aria-pressed", String(enabled));
  $("data-saver").title = enabled ? "Restore normal preview quality and speed" :
    "Use smaller, less frequent previews";
}

$("data-saver").onclick = () => {
  setDataSaver(!dataSaver);
  syncTiles();
  notice(dataSaver ? "Data saver on · Zoom for detail" : "Normal previews restored");
};

function syncTiles(scrolling = false) {
  const visible = session && !viewBlocked() && !$("live").hidden;
  const bounds = visible && $("wall").getBoundingClientRect();
  // Read the layout in one pass. A tall wall should only open streams
  // for the part in view. In data saver, request detail on zoom or edit.
  const modes = tiles.map(tile => {
    if (!visible || tile.button.hidden) return null;
    const small = dataSaver && !editor && tile.zoom === 1;
    if (tile === focusTile) return small ? "compact-focus" : "focus";
    const rect = tile.button.getBoundingClientRect();
    if (!rect.height || rect.bottom <= bounds.top || rect.top >= bounds.bottom) return null;
    if (small) return "compact-wall";
    const pixels = Math.max(rect.width, rect.height) * Math.min(2, window.devicePixelRatio || 1);
    return tile.zoom === 1 && pixels <= 512 ? "tile" : "wall";
  });
  tiles.forEach((tile, i) => {
    if (tile.mode === modes[i]) return;
    if (!modes[i]) return stopPreview(tile);
    // Keep the existing picture during a size change, but never wait
    // on the wall's next one-second tick for a newly focused feed.
    // Don't start a decoder for every row passed during a quick swipe.
    const entering = scrolling && !tile.mode && !focusTile;
    cancelPoll(tile);
    tile.mode = modes[i];
    if (entering) tile.timer = setTimeout(() => poll(tile), 90);
    else poll(tile);
  });
  if (visible && !focusTile) updateHealth();
}

function syncPreviews() {
  syncTiles();
  syncActivity();
  clock();
}

async function poll(tile) {
  const request = new AbortController();
  tile.request = request;
  const start = performance.now();
  let frame = null, tag = null, unchanged = false, message = "Waiting for feed";
  const compact = tile.mode === "tile" || tile.mode.startsWith("compact-");
  try {
    const reply = await api(cameraPath(tile.camera.id) + "/preview.jpg", {
      controller: request, jpeg: true, tagged: true,
      compact, seen: compact === tile.compact ? tile.etag : null
    });
    if (tile.request !== request) return;
    if (reply.unchanged) unchanged = true;
    else if (reply.value) {
      frame = await createImageBitmap(reply.value);
      tag = reply.etag;
    }
  } catch (error) {
    message = error.message === "403" ? "Access denied" : "Disconnected";
  }
  if (tile.request !== request) {
    frame?.close();
    return;
  }
  tile.request = null;
  if (!unchanged) {
    tile.etag = tag;
    tile.button.classList.toggle("ready", Boolean(frame));
    tile.button.querySelector(".placeholder").textContent = message;
    setFrame(tile, frame, compact);
    if (!focusTile) updateHealth();
  }
  // Poll promptly while a fresh pipeline negotiates its first keyframe.
  // Slow down again for unavailable cameras and for the full grid.
  if (tile.bitmap) tile.connectingSince = null;
  else tile.connectingSince ??= start;
  const fast = tile.bitmap ? focusTile : start - tile.connectingSince < 3000;
  const interval = tile.bitmap && dataSaver && !editor ? (focusTile ? 1000 : 3000)
    : fast ? 250 : 1000;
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
  return {x: (event.clientX - left) / width, y: (event.clientY - top) / height, width, height, left, top};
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
    drawZones(ctx, zones, frame, editor.selected);
    ctx.restore();
  } else {
    ctx.drawImage(bitmap, tile.x * width, tile.y * height, width / tile.zoom, height / tile.zoom,
                  0, 0, width, height);
  }
}

function updateZoom(tile) {
  const text = Number(tile.zoom.toFixed(2)) + "×";
  if (tile.button.classList.contains("magnified") !== (tile.zoom > 1)) labelTile(tile);
  tile.button.querySelector(".magnification").textContent = tile.zoom === 1 ? "" : text;
  if (tile === focusTile) {
    $("zoom-level").textContent = text;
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
  cancelPicture();
  setCrop(tile, value, at);
  paint(tile);
  updateZoom(tile);
  if (!focusTile || dataSaver) syncTiles();
}

// Live gestures only redraw the current frame. Keep ordinary wall swipes
// native and reserve two-finger zoom for the focused picture.
let gesture = null;
function cancelPicture() {
  if (gesture) gesture.tile.dragged = true;
  gesture = null;
}
window.addEventListener("blur", cancelPicture);

// Chromium can treat a fast drag or pinch as a fling and consume the next
// tap. Claim only gestures already handled inside the focused picture.
function claimGesture(event) {
  if (event.cancelable && (gesture?.tile.dragged || editor?.drag?.moved)) event.preventDefault();
}

function pinch(points) {
  const [a, b] = points.values();
  return {x: (a.x + b.x) / 2, y: (a.y + b.y) / 2,
          span: Math.hypot((a.x - b.x) * a.width, (a.y - b.y) * a.height)};
}

function beginPicture(tile, event) {
  if (event.button) return;
  if (event.isPrimary) {
    cancelPicture();
    tile.dragged = false;
  }
  const touch = event.pointerType === "touch";
  if (!tile.bitmap || (tile.zoom === 1 && !(touch && tile === focusTile))) return;
  const p = point(tile.canvas, event);
  if (touch && !inPicture(p)) return;
  if (event.isPrimary) {
    gesture = {tile, frame: p, points: new Map()};
  } else if (!touch || tile !== focusTile || gesture?.tile !== tile || gesture.points.size !== 1) {
    return;
  }
  event.target.setPointerCapture(event.pointerId);
  gesture.points.set(event.pointerId, p);
  if (gesture.points.size === 2) {
    tile.dragged = true;
    gesture.anchor = pinch(gesture.points);
    gesture.base = {zoom: tile.zoom, x: tile.x, y: tile.y};
  }
}

function movePicture(tile, event) {
  if (gesture?.tile !== tile) return;
  const last = gesture.points.get(event.pointerId);
  if (!last) return;
  if (event.type === "pointermove" && !(event.buttons & 1)) return cancelPicture();
  const p = point(tile.canvas, event);
  if (frameMoved(gesture.frame, p)) return cancelPicture();
  if (!tile.dragged && Math.hypot((last.x - p.x) * p.width, (last.y - p.y) * p.height) < 6) return;
  tile.dragged = true;
  gesture.points.set(event.pointerId, p);
  // Pan incrementally so reversing at an edge responds straight away.
  // Pinching instead locks the original midpoint under the two fingers.
  const pair = gesture.points.size === 2;
  if (!pair && (tile.zoom === 1 || (p.x === last.x && p.y === last.y))) return;
  const from = pair ? gesture.anchor : last, to = pair ? pinch(gesture.points) : p;
  const base = pair ? gesture.base : tile;
  const scale = pair ? clamp(Math.round(100 * base.zoom * to.span / Math.max(1, from.span)) / 100, 1, 8)
    : tile.zoom;
  for (const axis of ["x", "y"]) {
    tile[axis] = clamp(base[axis] + from[axis] / base.zoom - to[axis] / scale, 0, 1 - 1 / scale);
  }
  if (scale !== tile.zoom) {
    tile.zoom = scale;
    updateZoom(tile);
    if (dataSaver) syncTiles();
  }
  paint(tile);
}

function leaveFullscreen() {
  if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
}
$("access-exit").onclick = leaveFullscreen;
$("fullscreen").onclick = () => {
  if (document.fullscreenElement) leaveFullscreen();
  else $("app").requestFullscreen().catch(() => notice("Full screen unavailable"));
};
document.addEventListener("fullscreenchange", () => {
  const full = document.fullscreenElement === $("app");
  const button = $("fullscreen");
  button.querySelector("use").setAttribute("href", full ? "#shrink" : "#expand");
  button.title = full ? "Exit full screen (Esc)" : "Full screen";
  button.setAttribute("aria-label", full ? "Exit full screen" : "Full screen");
  $("back").title = full ? "Back to all cameras" : "Back to all cameras (Esc)";
  (full ? $("back") : button).removeAttribute("aria-keyshortcuts");
  (full ? button : $("back")).setAttribute("aria-keyshortcuts", "Escape");
  // Leaving full screen reveals the Events tab after the live bar is gone.
  if (!document.fullscreenElement && !$("history").hidden && document.activeElement === document.body)
    $("events-tab").focus({preventScroll: true});
});
$("live-tab").onclick = () => showWall($("history").hidden ? null : focusTile);
$("back").onclick = () => showWall();
$("previous").onclick = () => step(-1);
$("next").onclick = () => step(1);
$("zoom-in").onclick = () => zoom(focusTile, focusTile.zoom * 1.25);
$("zoom-out").onclick = () => zoom(focusTile, focusTile.zoom * 0.8);
$("zoom-reset").onclick = () => zoom(focusTile, 1);
function reviewKey(event) {
  if (!selectedEvent || viewBlocked() || scrub) return;
  if (event.key === "c" && !$("compare").hidden && !event.repeat) {
    event.preventDefault();
    $("compare").click();
    return;
  }
  if (["[", "]", "Backspace"].includes(event.key)) {
    event.preventDefault();
    if (event.repeat) return;
    if (event.key === "Backspace") return setSpeed(1);
    const slower = event.key === "[";
    const steps = slower ? [...rates].reverse() : rates;
    const next = steps.find(rate => slower ? rate < player.playbackRate : rate > player.playbackRate);
    if (next) setSpeed(next);
    return;
  }
  if (!event.target.matches(
    "body, #events-tab, #compare, #event-scroll, #event-list, .event, #previous-clip, #next-clip, #inspect button, #timeline, #motion-nav button"
  )) return;
  const current = $("event-list").querySelector("[aria-current]");
  let button;
  switch (event.key) {
    case "ArrowUp": button = current?.previousElementSibling || $("newer-events"); break;
    case "ArrowDown": button = current?.nextElementSibling || $("older-events"); break;
    case "ArrowLeft": button = $("previous-clip"); break;
    case "ArrowRight": button = $("next-clip"); break;
    case "+": case "=": button = $("inspect-in"); break;
    case "-": button = $("inspect-out"); break;
    case "0": button = $("inspect-reset"); break;
    default: return;
  }
  event.preventDefault();
  if (!button || button.hidden || button.disabled || event.repeat) return;
  if (button.classList.contains("event")) {
    button.focus({preventScroll: true});
    button.scrollIntoView({block: "nearest"});
  }
  button.click();
}

document.addEventListener("keydown", event => {
  if (!accessStatus.hidden && event.key === "Escape") return leaveFullscreen();
  if (!session || viewBlocked() || event.defaultPrevented || event.isComposing ||
      event.altKey || $("activity-dialog").open || $("jump-dialog").open || $("compare-dialog").open) return;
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
      event.target.closest("input, select, textarea, dialog")) return;
  if (reviewing) {
    if (document.fullscreenElement) return;
    if (motionShortcut(event)) {
      event.preventDefault();
      if (!event.repeat) jumpMotion(event.key === "ArrowLeft");
    } else if (!event.shiftKey || event.key === "+") reviewKey(event);
    return;
  }
  if (event.key === "e" && !event.repeat) {
    showEvents();
    $("events-tab").focus({preventScroll: true});
    return;
  }
  if (!focusTile) return;
  if (event.shiftKey && focusTile.zoom > 1 && event.key.startsWith("Arrow")) {
    event.preventDefault();
    const axis = ["ArrowLeft", "ArrowRight"].includes(event.key) ? "x" : "y";
    const step = ["ArrowLeft", "ArrowUp"].includes(event.key) ? -0.15 : 0.15;
    focusTile[axis] = clamp(focusTile[axis] + step / focusTile.zoom, 0, 1 - 1 / focusTile.zoom);
    return paint(focusTile);
  }
  if (event.key === "ArrowLeft") step(-1);
  if (event.key === "ArrowRight") step(1);
  if (event.key === "+" || event.key === "=") $("zoom-in").click();
  if (event.key === "-") $("zoom-out").click();
  if (event.key === "0") $("zoom-reset").click();
});

// Event playback never creates another camera connection.
// Set both rates so source changes, including a compatible rendition, use
// the chosen speed. Reflect extra choices from the native player menu too.
const speed = $("speed");
const rates = Array.from(speed.options, option => Number(option.value));
function setSpeed(rate) {
  if (player.defaultPlaybackRate !== rate) player.defaultPlaybackRate = rate;
  if (player.playbackRate !== rate) player.playbackRate = rate;
  if (speed.length > rates.length) speed.remove(rates.length);
  if (!rates.includes(rate)) speed.add(new Option(rate + "×", rate));
  speed.value = rate;
}
speed.onchange = () => setSpeed(Number(speed.value));
player.onratechange = () => {
  if (activeClip && player.readyState && player.currentSrc === player.src &&
      player.playbackRate > 0 && player.playbackRate !== Number(speed.value)) setSpeed(player.playbackRate);
};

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
  syncCompare();
  const {x, y, zoom} = inspection;
  const ready = activeClip && player.readyState >= 2 && player.videoWidth && !player.error &&
    !viewBlocked();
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

// Intl formatters remember the time zone at construction. A laptop can
// change zones while this page is open. Relabel the existing instants in
// place without refetching clips or moving the playhead.
function syncTimeZone() {
  const localDate = new Intl.DateTimeFormat(undefined, {month: "short", day: "numeric"});
  if (date && date.resolvedOptions().timeZone === localDate.resolvedOptions().timeZone) return;
  date = localDate;
  const options = {hour: "2-digit", minute: "2-digit", second: "2-digit"};
  time = new Intl.DateTimeFormat(undefined, options);
  preciseTime = new Intl.DateTimeFormat(undefined, {...options, fractionalSecondDigits: 3});
  if (eventAt !== null) {
    labelTarget(eventAt);
    if ($("player-message").hasAttribute("data-empty")) emptyEvents();
  }
  for (const button of $("event-list").children) {
    button.firstChild.textContent = timestamp(Number(button.dataset.start));
  }
  if (selectedEvent) {
    selectedEvent.clips.forEach((clip, i) => {
      $("clips").options[i].text = clipLabel(clip, i);
    });
    if (timeline) {
      labelTrack();
      if (scrub) previewTime(scrub.when);
      else clearPreview();
    }
    updatePlaybackTime();
  }
}
window.addEventListener("focus", () => $("jump-dialog").open ? readJump() : syncTimeZone());

// Only the applied instant follows the user between cameras. The dialog is
// local to the browser until Go, including validation of clock changes.
function setEventAt(at, target = null) {
  eventAt = at;
  followedClip = target;
  $("event-range").hidden = at === null;
  $("event-gap").textContent = "";
  labelTarget(at);
}
function labelTarget(at) {
  const label = at === null ? "" : timestamp(at);
  $("event-target").textContent = label;
  $("event-at").title = at === null ? "" : "Change search time · " + offsetText(at * 1000);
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
  syncTimeZone();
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
    const selected = offset.options.length ? offset.selectedIndex : choices.indexOf(Math.floor(eventAt) * 1000);
    offset.replaceChildren(...choices.map((value, i) =>
      new Option((i ? "Second" : "First") + " · " + offsetText(value), value)));
    offset.selectedIndex = Math.max(0, selected);
    ms = Number(offset.value);
    offset.hidden = false;
  }
  if (ms < 0 || ms > 253402300799000) {
    zone.textContent = "Choose a local time within 1970–9999 UTC.";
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
  loadEvents({jump: true});
};
$("recent-events").onclick = $("latest").onclick = () => {
  setEventAt(null);
  $("jump").focus();
  loadEvents({jump: true});
};
$("older-events").onclick = () => loadEvents({turn: "older"});
$("newer-events").onclick = () => loadEvents({turn: "newer"});

function clipOffset(clip, at) {
  return at < clip.end ? Math.max(0, at - clip.start) : Math.max(0, clip.end - clip.start - 0.1);
}

function nearestClip(rows, at, required = null) {
  let best;
  for (const row of rows) {
    for (const [index, clip] of row.clips.entries()) {
      if (required !== null && clip.id !== required) continue;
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

function labelTrack() {
  $("track-start").textContent = time.format(timeline.start * 1000);
  $("track-end").textContent = time.format(timeline.end * 1000);
}

// The server folds adjacent detector checks within each published clip.
// Merge across clips as on desktop, but never across a recording gap.
// Keep the original source of the first hit, even inside an overlap.
function motionRuns(clips, gaps) {
  const marks = [];
  clips.forEach((clip, index) => {
    if (clip.expired || !clip.motion) return;
    for (const [first, last] of clip.motion) {
      const offset = first / 1000;
      marks.push({start: clip.start + offset, end: clip.start + last / 1000, index, offset});
    }
  });
  marks.sort((a, b) => a.start - b.start || a.index - b.index);
  const runs = [];
  let gap = 0;
  for (const mark of marks) {
    const last = runs.at(-1);
    while (last && gaps[gap]?.[1] <= last.end) gap++;
    if (last && mark.start <= last.end + 1 && (!gaps[gap] || gaps[gap][0] >= mark.start)) {
      last.end = Math.max(last.end, mark.end);
    } else runs.push(mark);
  }
  return runs;
}

function setMotion(motion = []) {
  $("motion-nav").hidden = !motion.length;
  slider.setAttribute("aria-describedby", motion.length ? "timeline-help motion-help" : "timeline-help");
  const marks = $("motion-marks");
  marks.removeAttribute("d");
  if (!motion.length) return;
  const many = motion.length > 1;
  $("previous-motion").hidden = !many;
  $("next-motion").setAttribute("aria-label", many ? "Next motion" : "Jump to motion");
  $("next-motion").title = many ? "Next motion (Shift + Right)" : "Jump to motion (Shift + Left or Right)";
  // A single scalable path keeps even a dense timeline cheap to resize.
  const x = when => (1000 * (when - timeline.start) / timeline.span).toFixed(3);
  marks.setAttribute("d", motion.map(m => "M" + x(m.start) + " 1.5H" + x(m.end)).join(""));
}

function buildTimeline() {
  const clips = selectedEvent.clips;
  const range = clipRange(clips);
  const motion = motionRuns(clips, range.gaps);
  $("event-coverage").textContent = coverage(selectedEvent, range);
  timeline = (clips.length > 1 || motion.length) && range.span > 0 && clips.some(c => !c.expired)
    ? {...range, motion} : null;
  slider.hidden = !timeline;
  slider.classList.remove("preview");
  $("track-gaps").replaceChildren();
  setMotion(timeline?.motion);
  if (!timeline) return;
  const count = timeline.gaps.length;
  const summary = motion.length ? motion.length + (motion.length === 1 ? " motion mark" : " motion marks") :
    clips.length + " clips";
  timeline.caption = summary + (count ? " · " + count + (count === 1 ? " gap" : " gaps") : "");
  labelTrack();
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
  const width = $("track").clientWidth;
  const tolerance = clamp(2 * timeline.span / width, .05, .5);
  const motion = !gap && timeline.motion.some(m => m.start <= when + tolerance && m.end >= when - tolerance);
  const ms = Math.round(when * 1000);
  const instant = date.format(ms) + " · " + preciseTime.format(ms);
  const label = instant + (gap ? " · No recording" : motion ? " · Motion" : "");
  slider.classList.add("preview");
  slider.classList.toggle("gap", gap);
  slider.style.setProperty("--preview", trackPosition(when));
  $("track-caption").textContent = gap && timeline.motion.length && width < 220 ? instant + " · Gap" : label;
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
  old?.releaseRefresh?.();
  clearPreview();
  if (!old || !activeClip) return;
  if (resume && !viewBlocked()) resumeClip(old.play);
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
  if (!selectedEvent || viewBlocked()) return;
  const {clips} = selectedEvent;
  const index = seekTarget(clips, when, backwards);
  if (index < 0) return;
  seekClip(index, clipOffset(clips[index], when), play);
}

function seekClip(index, offset, play) {
  const clip = selectedEvent.clips[index];
  if (clip.id !== activeClip.id || (player.error && !activeClip.pendingError && !activeClip.checking)) {
    playClip(index, play, offset);
  } else {
    activeClip.motionTarget = null;
    activeClip.seek = offset;
    resumeClip(play);
    updatePlaybackTime();
  }
}

function motionShortcut(event) {
  return event.shiftKey && timeline?.motion.length && ["ArrowLeft", "ArrowRight"].includes(event.key);
}

function jumpMotion(back) {
  const runs = timeline?.motion;
  if (!runs?.length || !activeClip || scrub || viewBlocked() || $("compare-dialog").open) return;
  // Ignore a small decoder offset only for the mark we just requested.
  // A nearby manual seek must not hide the next available mark.
  const when = playbackPosition();
  const current = m => m.start === activeClip.motionTarget && Math.abs(m.start - when) <= .15;
  const mark = back ? runs.findLast(m => m.start < when && !current(m)) || runs.at(-1)
    : runs.find(m => m.start > when && !current(m)) || runs[0];
  clearPreview();
  seekClip(mark.index, mark.offset, !player.paused || (activeClip.play && player.readyState === 0));
  activeClip.motionTarget = mark.start;
}
$("previous-motion").onclick = () => jumpMotion(true);
$("next-motion").onclick = () => jumpMotion(false);

function pointerTime(event) {
  const rect = $("track").getBoundingClientRect();
  return timeline.start + timeline.span * clamp((event.clientX - rect.left) / rect.width);
}
slider.onpointerdown = event => {
  if (!timeline || scrub || viewBlocked() || event.button || !event.isPrimary) return;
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
  if (!timeline || viewBlocked() || event.ctrlKey || event.altKey || event.metaKey || motionShortcut(event) ||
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
  comparison.close();
  leaveFloatingVideo();
  timeline = scrub = null;
  slider.hidden = true;
  setMotion();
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

function setPage(page, {older, newer}) {
  eventPage = page ? {camera: $("camera").value, query: page} : null;
  eventBounds = {older, newer};
  $("older-events").hidden = !older;
  $("newer-events").hidden = !newer;
  $("recent-events").hidden = !page;
  $("event-top").hidden = !page && !newer;
  if (eventAt === null) $("event-list").setAttribute("aria-label", page ? "Recorded events" : "Recent events");
}

function eventsBusy(busy) {
  $("refresh").disabled = $("older-events").disabled = $("newer-events").disabled = busy;
  $("event-scroll").setAttribute("aria-busy", String(busy));
}

function stopEvents() {
  followedClip = null;
  eventRequest?.abort();
  eventRequest = null;
  eventsBusy(false);
  setPage(null, {});
  $("player-message").textContent = "";
  $("player-message").removeAttribute("data-empty");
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
  if (viewBlocked()) {
    activeClip.waiting = true;
    activeClip.play = false;
    return;
  }
  player.src = "/api" + route;
  if (play) player.play().catch(() => {});
}

function clipLabel(clip, index) {
  return `${index + 1}/${selectedEvent.clips.length} · ${time.format(clip.start * 1000)}`;
}

function chooseEvent(event, button, play, keep = -1, jump = null) {
  if (scrub) cancelScrub(keep >= 0);
  const old = $("event-list").querySelector("[aria-current]");
  old?.removeAttribute("aria-current");
  if (old) old.tabIndex = -1;
  button.tabIndex = 0;
  button.setAttribute("aria-current", "true");
  if (keep < 0 && event !== selectedEvent) inspect(1);
  // Retry the original catalog when explicitly reopening an event. The
  // transient missing-clip markers apply to this review session only.
  if (keep < 0) for (const clip of event.clips) delete clip.expired;
  selectedEvent = event;
  $("player-message").hidden = true;
  $("player").hidden = false;
  buildTimeline();
  $("clips").replaceChildren(...event.clips.map((clip, i) => new Option(clipLabel(clip, i), i)));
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
  syncCompare();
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

function eventsMessage(text, empty = false) {
  $("player-message").toggleAttribute("data-empty", empty);
  $("player-message").hidden = false;
  $("player-message").textContent = text;
}

function emptyEvents() {
  if (eventAt !== null) {
    eventsMessage("No motion recordings within 30 minutes of " + timestamp(eventAt) + ".", true);
  } else {
    eventsMessage(eventPage || eventBounds.older ? "No playable recordings on this page." : "No motion events yet.", true);
  }
}

function eventButton(row) {
  const button = document.createElement("button");
  button.tabIndex = -1;
  button.className = "event";
  button.dataset.start = row.start;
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

function eventRows(data) {
  // Imported archive timestamps can be finite but outside Date's range.
  // Keep playable siblings and leave the server's page cursors untouched.
  const validTime = t => Number.isFinite(t) && Number.isFinite(new Date(t * 1000).getTime());
  const validRange = item => validTime(item.start) && validTime(item.end);
  return data.events.filter(validRange)
    .map(row => ({...row, clips: row.clips.filter(validRange)}))
    .filter(row => row.clips.length).sort((a, b) => b.start - a.start);
}

function matchesSelection(row) {
  // Imported IDs now include the precise timestamp and tie position. Keep
  // the start check for native rows and older companions that reuse IDs.
  return selectedEvent && row.start === selectedEvent.start &&
    (row.id ?? null) === (selectedEvent.id ?? null);
}

function displayEvents(rows, nearest, refresh, move = null) {
  const list = $("event-list");
  const scroll = $("event-scroll");
  if (!rows.length) {
    list.replaceChildren();
    resetPlayer();
    $("event-gap").textContent = "";
    return emptyEvents();
  }
  // Resolve the current selection after the request. Playback may have
  // advanced, and two imported events may include the same clip.
  const sameClip = clip => clip.id === activeClip?.id;
  const matches = rows.filter(matchesSelection);
  const sameEvent = matches.find(row => row.clips.some(sameClip)) || matches[0];
  $("event-gap").textContent = nearest?.gap ?? "";
  const row = sameEvent || rows.find(row => row.clips.some(sameClip)) || nearest?.row ||
    (move === "newer" ? rows.at(-1) : rows[0]);
  const keep = row.clips.findIndex(sameClip);
  const old = list.querySelector("[aria-current]");
  const offset = old ? old.offsetTop - scroll.scrollTop : 0;
  const focus = move || list.contains(document.activeElement);
  const buttons = rows.map(eventButton);
  const button = buttons[rows.indexOf(row)];
  list.replaceChildren(...buttons);
  chooseEvent(row, button, false, keep, nearest?.row === row ? nearest : null);
  scroll.scrollTop = old && keep >= 0 ? button.offsetTop - offset : move === "newer" ? scroll.scrollHeight : 0;
  if (eventAt !== null && keep < 0) {
    button.scrollIntoView({block: scroll.clientHeight < 3 * button.offsetHeight ? "start" : "center"});
  }
  if (focus && !viewBlocked() && !$("jump-dialog").open && !$("compare-dialog").open) {
    button.focus({preventScroll: true});
    button.scrollIntoView({block: "nearest"});
  }
  if (refresh && keep < 0) {
    button.scrollIntoView({block: "nearest"});
    $("event-note").textContent = sameEvent
      ? "The selected clip is no longer listed for this event."
      : "The selected clip is no longer listed.";
  }
}

// An imported player can follow an instant beyond the calendar accepted
// by Jump. Carry only that instant when changing cameras or selections.
function eventSearch(at) {
  if (session.sample && (at < -62135596800 || at >= 253402300800)) return {playhead: at};
  return {at};
}

async function loadEvents({jump = false, turn = null} = {}) {
  syncTimeZone();
  const camera = $("camera").value;
  let at = turn ? null : eventAt;
  const refresh = !jump && !turn && (activeClip?.camera === camera || eventPage?.camera === camera);
  let page = turn ? {[turn]: eventBounds[turn]} : refresh ? eventPage?.query : null;
  if (refresh || turn) {
    eventRequest?.abort();
  } else {
    stopEvents();
    $("event-gap").textContent = "";
    eventsMessage("Loading events…");
  }
  const controller = new AbortController();
  eventRequest = controller;
  syncCompare();
  $("event-note").textContent = "";
  eventsBusy(true);
  async function read(body) {
    const request = body ? {controller, method: "POST", body} : {controller};
    const data = await api(cameraPath(camera) + "/events", request);
    data.events = eventRows(data);
    // Keep the same track under the pointer or held key. After release,
    // match the newly sought clip against the refreshed list. Navigation
    // and sign-out must still be able to discard this response immediately.
    if (refresh && scrub && controller === eventRequest) {
      await new Promise(resolve => {
        scrub.releaseRefresh = resolve;
        controller.signal.addEventListener("abort", resolve, {once: true});
      });
    }
    return data;
  }
  try {
    // A comparison refresh must rank the same subsecond instant. Never
    // carry its handle to a different camera or a different selection.
    const follow = refresh && followedClip && activeClip?.camera === camera && activeClip.id === followedClip;
    let data = await read(at === null ? page : follow ? {at, target: followedClip} : eventSearch(at));
    if (controller !== eventRequest) return;
    if (turn && !data.events.length) {
      // Retention may have removed every playable clip on this page.
      // Advance only that edge and leave the current player untouched.
      setPage(eventPage?.query, {...eventBounds, [turn]: data[turn]});
      $("event-note").textContent = data[turn] ? "No recordings on that page. Keep browsing." :
        turn === "older" ? "No earlier recordings." : "No later recordings.";
      return;
    }
    if (turn) {
      resetPlayer();
      setEventAt(null);
    }
    // A busy camera can push a playing clip off Latest between refreshes.
    // Make at most one bounded lookup and require the same recording.
    let lookupFailed = false;
    const hasClip = result => result.events.some(row =>
      matchesSelection(row) && row.clips.some(clip => clip.id === activeClip?.id));
    if (refresh && activeClip && at === null && (data.older || data.newer) && !hasClip(data)) {
      const when = playbackPosition();
      const inRange = session.sample ? when >= -8640000000000 && when < 8640000000000 :
        when >= 0 && when < 253402300800;
      let nearby = null;
      if (inRange) {
        try {
          nearby = await read(eventSearch(when));
        } catch (error) {
          // The first response already advanced the server's page history.
          // Keep its cursors unless access changed or navigation superseded it.
          if (["401", "403", "404"].includes(error.message)) throw error;
          lookupFailed = true;
        }
      }
      if (controller !== eventRequest) return;
      if (nearby && hasClip(nearby)) {
        data = nearby;
        page = null;
        at = when;
        setEventAt(at);
      }
    }
    setPage(page, data);
    const rows = data.events;
    displayEvents(rows, at === null ? null : nearestClip(rows, at), refresh, jump ? "jump" : turn);
    if (lookupFailed) $("event-note").textContent = "Events refreshed. Couldn’t find the previous playback position.";
  } catch (error) {
    if (controller !== eventRequest) return;
    if (["403", "404"].includes(error.message)) {
      stopEvents();
      eventsMessage("Camera access changed. Sign in again.");
    } else if (error.message === "409") {
      $("event-note").textContent = "That clip is no longer listed. Choose another event.";
    } else if (error.message === "410") {
      $("event-note").textContent = "This page expired. Choose Latest to start again.";
      // On the first page both Latest controls are normally hidden.
      // Leave the current recording alone until the reader chooses Latest.
      if (eventAt === null) {
        $("event-top").hidden = $("recent-events").hidden = false;
        $("event-scroll").scrollTop = 0;
      }
    } else if (refresh || turn) {
      $("event-note").textContent = turn ? "Couldn’t load that page. Try again." :
        "Couldn’t refresh. Showing the previous list.";
    } else {
      eventsMessage("Couldn’t load events. Try refreshing.");
    }
  } finally {
    if (controller === eventRequest) {
      eventRequest = null;
      syncCompare();
      eventsBusy(false);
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
player.onplay = () => {
  if (viewBlocked() || $("compare-dialog").open) return player.pause();
  if (activeClip && !player.paused && player.currentSrc === player.src) activeClip.play = true;
};
player.onpause = () => {
  // Native controls change the intent used for conversion and Retry.
  // Source rejection before playback starts can also cause a pause.
  if (activeClip && player.paused && !player.error && player.currentSrc === player.src) activeClip.play = false;
};
player.onended = () => {
  if (!selectedEvent || viewBlocked() || scrub || !player.ended || $("compare-dialog").open) return;
  const {clips} = selectedEvent, index = $("clips").selectedIndex;
  const end = clips[index].end;
  // Start-ordered clips can contain one another. The first clip extending
  // past this instant covers the tail, or starts after the next gap.
  const next = clips.findIndex(c => !c.expired && c.end > end);
  if (next >= 0) playClip(next, true, Math.max(0, end - clips[next].start));
};

// Keep the intended offset through source changes and decode failures.
// The compatible rendition can finish a little earlier than the original.
function applySeek() {
  if (activeClip?.seek == null || player.error || player.readyState < 1 || player.currentSrc !== player.src ||
      viewBlocked() || scrub) return;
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
  setSpeed(Number(speed.value));
  if (activeClip.tried) $("codec-warning").hidden = true;
  applySeek();
  updatePlaybackTime();
};

// Another tab may have signed in while this one was suspended. Check the
// whole account before revealing any cached video, including comparison.
function sameAccess(grants) {
  return session && grants?.username === session.username && grants.sample === session.sample &&
    grants.motion_only === session.motion_only && Array.isArray(grants.cameras) &&
    grants.cameras.length === session.cameras.length &&
    session.cameras.every(old => grants.cameras.some(c => c?.id === old.id && c.name === old.name &&
      old.events === c.events && old.live === c.live && old.zones === c.zones && old.motion === c.motion));
}

function allowedEvents(grants, camera) {
  return sameAccess(grants) && grants.cameras.some(c => c.id === camera && c.events);
}

function comparableTime() {
  if (!session || !activeClip || activeClip.seek != null || activeClip.waiting || eventRequest ||
      viewBlocked() || scrub || player.seeking || player.error || player.ended ||
      player.readyState < 2 || !player.videoWidth || player.currentSrc !== player.src) return null;
  const clip = selectedEvent.clips[$("clips").selectedIndex];
  const at = playbackPosition();
  return clip && clip.start <= at && at < clip.end ? at : null;
}

function syncCompare() {
  $("compare").disabled = comparableTime() === null;
}
player.onseeking = () => {
  if (activeClip && activeClip.seek == null) activeClip.motionTarget = null;
  syncCompare();
};

const comparison = setupComparison({
  $, api, cameraPath, segment, verify: allowedEvents,
  expired: () => signIn("Access changed. Sign in again."),
  capture() {
    if (comparableTime() === null) return null;
    activeClip.play = false;
    player.pause();
    const at = comparableTime();
    if (at === null) return null;
    const ms = Math.round(at * 1000);
    const label = date.format(ms) + " · " + preciseTime.format(ms) + " " + offsetText(ms);
    return {at, label, video: player, from: activeClip.camera, original: activeClip.id, username: session.username,
            cameras: session.cameras.filter(c => c.events)};
  },
  openEvent(camera, at, id, data) {
    const rows = eventRows(data);
    const match = nearestClip(rows, at, id);
    // Retention or another writer may have changed the page since the
    // still was captured. Keep the original event unless this clip survives.
    if (match?.distance !== 0) return false;
    stopEvents();
    $("camera").value = camera;
    setEventAt(at, id);
    setPage(null, data);
    displayEvents(rows, match, false, "jump");
    return true;
  }
});

async function playbackError(grants) {
  const clip = activeClip, error = player.error;
  if (!clip || clip.waiting || !error || (player.currentSrc && player.currentSrc !== player.src)) return;
  // A pending media failure can arrive after the tab was hidden. Delay any
  // additional requests or conversion until the session has been checked.
  const suspended = () => {
    if (activeClip !== clip) return true;
    clip.pendingError = viewBlocked() || Boolean(scrub);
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
    const play = clip.play;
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
const zoneColor = zone => zone.exclude ? "#ff956a" : "#6dffcd";

function drawZoneOutline(ctx, zone, {width, height}) {
  const rect = [zone.x * width, zone.y * height, zone.w * width, zone.h * height];
  ctx.fillStyle = zone.exclude ? "#ff784340" : "#43ecc139";
  ctx.fillRect(...rect);
  ctx.strokeStyle = "#0009";
  ctx.lineWidth = 4;
  ctx.setLineDash([]);
  ctx.strokeRect(...rect);
  ctx.strokeStyle = zoneColor(zone);
  ctx.lineWidth = 2;
  if (zone.exclude) ctx.setLineDash([7, 4]);
  ctx.strokeRect(...rect);
}

function drawZones(ctx, zones, frame, selected) {
  for (const zone of zones) drawZoneOutline(ctx, zone, frame);
  const grips = selected === null ? [] : handles(zones[selected], frame);
  const blocked = grips.map(({x, y, half}) => ({
    left: x - half - 1, right: x + half + 1, top: y - half - 1, bottom: y + half + 1
  }));
  const w = 60, h = 22;
  ctx.font = "bold 12px system-ui";
  function label(zone) {
    const left = zone.x * frame.width, top = zone.y * frame.height;
    const dx = zone.w * frame.width - w, dy = zone.h * frame.height - h;
    if (!(dx > 4 && dy > 4)) return;
    function place(x, y) {
      if (blocked.some(b => x < b.right + 2 && x + w > b.left - 2 &&
                            y < b.bottom + 2 && y + h > b.top - 2)) return false;
      blocked.push({left: x, right: x + w, top: y, bottom: y + h});
      ctx.fillStyle = zoneColor(zone);
      ctx.fillRect(x, y, w, h);
      ctx.fillStyle = "#0a1717";
      ctx.fillText(zone.exclude ? "Ignore" : "Watch", x + 7, y + 15, w - 14);
      return true;
    }
    function corners(x, y) {
      return place(left + x, top + y) || place(left + dx - x, top + y) ||
             place(left + x, top + dy - y) || place(left + dx - x, top + dy - y);
    }
    // The selected zone and any coincident rectangles share corner handles.
    if (corners(0, 0) || !grips.length) return;
    if (dx >= 24 && corners(12, 0)) return;
    if (dy >= 24) corners(0, 12);
  }
  // Bound collision checks even in dense drafts. Match the hit-test order.
  if (selected !== null) label(zones[selected]);
  for (let i = zones.length - 1; i >= 0 && blocked.length < grips.length + 64; i--) {
    if (i !== selected) label(zones[i]);
  }
  if (grips.length) drawHandles(ctx, grips);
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

function drawHandles(ctx, grips) {
  ctx.setLineDash([]);
  ctx.fillStyle = "white";
  ctx.strokeStyle = "#081014";
  ctx.lineWidth = 1.5;
  for (const {x, y, half} of grips) {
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

function containsPoint(zone, {x, y}) {
  return x >= zone.x && x <= zone.x + zone.w && y >= zone.y && y <= zone.y + zone.h;
}

function zoneAt(p) {
  for (let i = editor.zones.length - 1; i >= 0; i--) {
    if (containsPoint(editor.zones[i], p)) return i;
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
    if (test.revision === revision) showScore(null, invalid ? "Check zones" : "Unavailable");
  }
  test.timer = setTimeout(() => testDraft(test), Math.max(50, interval - (performance.now() - start)));
}

function canEditZones() {
  return editor?.ready && !editor.saving && focusTile?.bitmap && !focusTile.compact;
}

function syncZoneTest() {
  const enabled = editor?.ready && session?.motion_only && !session.sample && focusTile?.camera.zones && focusTile.camera.motion !== false;
  $("zone-test").hidden = !enabled;
  if (!enabled || viewBlocked() || !canEditZones()) {
    clearTimeout(zoneTest?.timer);
    zoneTest?.request?.abort();
    if (enabled || zoneTest) showScore(null, !enabled ? "" :
      editor.saving || viewBlocked() ? "Paused" : focusTile.bitmap ? "Loading detail…" : "Waiting for feed");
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
  $("tools").disabled = !canEditZones();
  $("save").disabled = editor.loading || (!editor.stale && ($("tools").disabled || Boolean(drag)));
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
    : "Add " + (exclude ? "Ignore" : "Watch") + " zone, " + zones.length + " drawn");
  focusTile.button.setAttribute("aria-describedby", editing ? "zone-edit-hint" : "zone-draw-hint");
  focusTile.button.title = editing ? "Arrows move · Shift + arrows resize · Esc finishes" : "Drag or press Enter to add a zone";
  if (!drag) focusTile.button.style.cursor = editing ? "default" : "";
  $("level").value = $("sensitivity").value;
  if (retest) syncZoneTest();
  paint(focusTile);
}

function setDraft(zones, selected = editor.selected, retest = true) {
  const sensitivity = Number($("sensitivity").value);
  if (zones === editor.zones && sensitivity === editor.sensitivity) return;
  if (editor.history.length >= 64) editor.history.shift();
  editor.history.push({zones: editor.zones, selected: editor.selected, sensitivity: editor.sensitivity});
  Object.assign(editor, {zones, selected, sensitivity});
  $("editor-message").textContent = "";
  updateEditor(retest);
}

function cancelZoneDrag() {
  editor.drag = null;
  updateEditor();
}

function undoZone() {
  if (editor.drag) return cancelZoneDrag();
  if (!editor.history.length) return;
  Object.assign(editor, editor.history.pop());
  $("sensitivity").value = editor.sensitivity;
  $("editor-message").textContent = "";
  updateEditor();
}

function deleteZone(index) {
  if (index !== null && !editor.drag) setDraft(editor.zones.filter((_, i) => i !== index), null);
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
  focusTile.button.focus({preventScroll: true});
}

// A keyboard user can start from a small, centered rectangle, then use
// the existing move, resize, delete and undo controls before saving.
function addZone() {
  if (!canEditZones() || editor.drag || editor.selected !== null) return;
  const zone = {x: .375, y: .375, w: .25, h: .25, exclude: editor.exclude};
  setDraft([...editor.zones, zone], editor.zones.length);
}

function zoneKey(event) {
  const key = event.key;
  // A lost preview leaves the draft and selection intact. Escape can
  // finish that selection even while frame-dependent edits are paused.
  if (key === "Escape" && !event.ctrlKey && !event.metaKey) {
    if (event.repeat) return true;
    if (editor.drag) cancelZoneDrag();
    else if (editor.selected !== null) setTool(editor.exclude);
    else return false;
    return true;
  }
  if (!canEditZones()) return false;
  const modifier = event.ctrlKey || event.metaKey;
  if (!(event.target instanceof Element) || (!event.target.matches("body, #tools button, .tile") &&
      !(modifier && event.target === $("sensitivity")))) return false;
  if (modifier) {
    if (event.shiftKey || key !== "z") return false;
    if (!event.repeat) undoZone();
  } else if (key === "PageUp" || key === "PageDown") {
    cycleZone(key === "PageDown" ? 1 : -1);
  } else if (editor.selected !== null && !editor.drag) {
    const delta = {ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1]}[key];
    if (key === "Delete") deleteZone(editor.selected);
    else if (delta) setDraft(adjustedZones(delta[0] / 160, delta[1] / 90,
      event.shiftKey ? {left: false, top: false} : null));
    else return false;
  } else return false;
  event.preventDefault();
  return true;
}

function inPicture(p) {
  return p.x >= 0 && p.x <= 1 && p.y >= 0 && p.y <= 1;
}

// Mobile browser chrome can shift the letterbox without resizing the image.
// Check again on move and release, before a ResizeObserver can run.
function frameMoved(a, b) {
  return a.width !== b.width || a.height !== b.height || a.left !== b.left || a.top !== b.top;
}

function beginZone(tile, event) {
  if (!canEditZones() || editor.drag || !event.isPrimary) return;
  const p = point(tile.canvas, event);
  if (!inPicture(p)) return;
  if (event.button === 2) return deleteZone(zoneAt(p));
  if (event.button !== 0) return;
  let corner = null;
  if (editor.selected !== null) {
    const selected = editor.zones[editor.selected];
    corner = cornerAt(selected, p, event.pointerType === "touch");
    if (!corner && !containsPoint(selected, p)) editor.selected = zoneAt(p);
    if (editor.selected === null) return updateEditor(false);
  }
  tile.button.setPointerCapture(event.pointerId);
  editor.drag = {id: event.pointerId, start: p, corner};
  updateEditor(false);
}

function moveZone(tile, event) {
  if (!canEditZones()) return;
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
  if (frameMoved(drag.start, p)) return cancelZoneDrag();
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
  // moveZone already invalidated any older result. A valid score for
  // this exact preview should survive releasing the pointer.
  if (tile.bitmap && preview !== editor.zones) setDraft(preview, editor.selected, false);
  else updateEditor(false);
}

function openEditor() {
  if (!focusTile?.camera.zones || !focusTile.bitmap) return notice("Wait for a camera preview.");
  cancelPicture();
  leaveFullscreen();
  $("notice").hidden = true;
  editor = {zones: [], history: [], selected: null, exclude: false, ready: false, saving: false};
  syncActivity();
  if (dataSaver) syncTiles();
  $("editor-camera").textContent = focusTile.camera.name;
  $("editor").hidden = false;
  $("wall").classList.add("editing");
  focusTile.button.title = "";
  $("focus-bar").hidden = $("events-tab").disabled = $("live-tab").disabled = true;
  $("sensitivity").value = 50;
  focusTile.button.focus({preventScroll: true});
  loadZones();
}
$("edit").onclick = openEditor;

function scheduledZones(draft) {
  draft.ready = draft.stale = false;
  $("editor-message").textContent = "This camera uses separate day and night settings. Edit them in Kestrel on the desktop.";
}

function unconfirmedZones(draft, message) {
  // A failed reply can follow a successful publication. Only a new
  // versioned save can establish durability from the browser.
  draft.ready = false;
  draft.stale = draft.retrySync = true;
  $("editor-message").textContent = message;
  updateEditor();
}

async function loadZones() {
  // Keep the stale draft visible and read-only until its replacement and
  // version have both arrived. Ignore responses after closing the editor.
  const draft = editor;
  draft.loading = true;
  $("editor-message").textContent = "Loading zones…";
  updateEditor();
  try {
    const {value, etag} = await api(cameraPath(focusTile.camera.id) + "/zones", {tagged: true});
    if (editor !== draft) return;
    if (!etag || !Array.isArray(value?.zones) || !Number.isInteger(value.sensitivity) ||
        value.sensitivity < 1 || value.sensitivity > 100) {
      throw new Error("Incomplete zone settings");
    }
    Object.assign(draft, {etag, zones: value.zones, sensitivity: value.sensitivity,
      ready: true, stale: false, selected: null, exclude: false, history: []});
    $("sensitivity").value = value.sensitivity;
    $("editor-message").textContent = draft.retrySync ?
      "Check the reloaded zones. Reapply any missing changes and save again when storage is healthy." : "";
  } catch (error) {
    if (editor !== draft) return;
    if (error.message === "423") scheduledZones(draft);
    else $("editor-message").textContent = draft.stale ? "Couldn’t reload. Draft kept. Try again." :
      "Couldn’t load zones. Close and try again.";
  }
  draft.loading = false;
  updateEditor();
}

function closeEditor() {
  if (editor.saving) return;
  editor = null;
  syncZoneTest();
  syncActivity();
  if (dataSaver) syncTiles();
  $("editor").hidden = true;
  $("wall").classList.remove("editing");
  focusTile.button.style.cursor = "";
  focusTile.button.removeAttribute("aria-describedby");
  labelTile(focusTile);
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
// Test every adjustment, but keep one undo step per slider gesture.
$("sensitivity").onchange = () => {
  if (canEditZones()) setDraft(editor.zones, editor.selected, false);
};
$("cancel").onclick = closeEditor;
$("clear-zones").onclick = () => setDraft([], null);
$("undo-zone").onclick = undoZone;
$("editor").onsubmit = async event => {
  event.preventDefault();
  if ($("save").disabled) return;
  const draft = editor;
  if (draft.stale) return loadZones();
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
      return unconfirmedZones(draft, "Disk sync failed. Reload the visible zones, check them and save again to retry.");
    }
    closeEditor();
    notice("Motion zones saved");
  } catch (error) {
    if (editor !== draft) return;
    let status = error.message;
    if (status === "409") {
      // The checked writer can report a busy lock or a concurrent save.
      // Inspect the version without loading over the operator's draft.
      try {
        const {etag} = await api(cameraPath(focusTile.camera.id) + "/zones", {tagged: true});
        if (!etag) status = "unknown";
        else if (etag !== draft.etag) status = "412";
      } catch (check) {
        status = check.message === "423" ? "423" : "unknown";
      }
      if (editor !== draft) return;
    }
    draft.saving = false;
    const message = $("editor-message");
    if (status === "423") {
      scheduledZones(draft);
    } else if (["412", "428"].includes(status)) {
      draft.ready = false;
      draft.stale = true;
      message.textContent = "Zones changed elsewhere. Reload to discard this draft and see the latest settings.";
    } else if (["400", "422"].includes(status)) {
      message.textContent = "Check the zones. Leave part of the frame active.";
    } else if (status === "413") {
      message.textContent = "Too many zones. Remove some and try again.";
    } else if (status === "409" || status === "429") {
      message.textContent = "Zone settings are busy. Try saving again.";
    } else {
      return unconfirmedZones(draft,
        "Save unconfirmed. Changes may already be active. Reload zones, check them and save again when storage is healthy.");
    }
    updateEditor();
  }
};

// A paused event or comparison can stay on screen without a single media
// request. Use one small grant check per visible tab, independent of cameras.
const accessInterval = 20000, accessTimeout = 4000;
function stopAccessCheck() {
  clearTimeout(accessTimer);
  accessDue = undefined;
  accessRequest?.abort();
  accessRequest = null;
}

function scheduleAccessCheck() {
  clearTimeout(accessTimer);
  accessDue = Date.now() + accessInterval;
  if (session && !document.hidden) accessTimer = setTimeout(checkAccess, accessInterval);
}

function leaveFloatingVideo() {
  if (document.pictureInPictureElement === player) document.exitPictureInPicture().catch(() => {});
}
player.addEventListener("enterpictureinpicture", () => {
  if (!session || viewBlocked()) leaveFloatingVideo();
});

function coverView() {
  accessStatus.hidden = false;
  $("access-message").textContent = "Checking access…";
  $("retry-access").hidden = true;
  comparison.close();
  $("activity-dialog").close();
  if ($("jump-dialog").open) clearJump();
  if (editor?.drag) cancelZoneDrag();
  cancelScrub(false);
  if (document.fullscreenElement === player) leaveFullscreen();
  leaveFloatingVideo();
  player.pause();
  if (activeClip) activeClip.play = false;
  updateInspection();
  syncZoneTest();
  syncPreviews();
}

async function checkAccess() {
  if (!session || document.hidden) return;
  // Some screens sleep without a visibility event. Cover an overdue
  // picture before waiting on the network, but never flash on a normal tick.
  if (Date.now() > accessDue + accessTimeout && accessStatus.hidden) coverView();
  if (accessRequest) return;
  clearTimeout(accessTimer);
  const controller = new AbortController();
  accessRequest = controller;
  $("access-message").textContent = "Checking access…";
  $("retry-access").hidden = true;
  try {
    const grants = await api("/cameras", {controller, timeout: accessTimeout});
    if (accessRequest !== controller) return;
    if (!sameAccess(grants)) return signIn("Access changed. Sign in again.");
    if (accessStatus.hidden) return;
    accessStatus.hidden = true;
    syncPreviews();
    if (activeClip?.waiting) return playClip($("clips").selectedIndex, false, activeClip.seek);
    applySeek();
    updateInspection();
    if (activeClip?.pendingError) playbackError(grants);
  } catch (error) {
    if (accessRequest !== controller) return;
    if (error.message === "403") return signIn("Access changed. Sign in again.");
    // Keep the playhead and any draft, but show no pictures on an
    // unverified connection. A successful retry can resume without a key.
    coverView();
    $("access-message").textContent = "Can’t verify access. Retrying automatically.";
    $("retry-access").hidden = false;
  } finally {
    if (accessRequest === controller) {
      accessRequest = null;
      scheduleAccessCheck();
    }
  }
}

function suspend() {
  stopAccessCheck();
  if (session) coverView();
}

$("retry-access").onclick = checkAccess;
window.addEventListener("online", () => { if (!accessStatus.hidden) checkAccess(); });
window.addEventListener("focus", () => { if (Date.now() >= accessDue) checkAccess(); });
window.addEventListener("pagehide", suspend);
window.addEventListener("pageshow", event => { if (event.persisted) checkAccess(); });
document.addEventListener("visibilitychange", () => {
  if (document.hidden) return suspend();
  syncTimeZone();
  checkAccess();
});
syncTimeZone();
if (logoutPending()) retryLogout();
else if (proof) openSession();
else signIn();
