"use strict";

// Only one extra decoder, only while fetching a still. Release it before
// offering another camera. The timeline's video and zoom stay in place.
function setupComparison({$, api, cameraPath, segment, capture, verify, openEvent, expired}) {
  const dialog = $("compare-dialog"), picker = $("compare-camera");
  const original = $("compare-original"), frame = $("compare-frame");
  const open = $("compare-open"), retry = $("compare-retry"), status = $("compare-status");
  let source, request, target, timer;

  function draw(video, canvas) {
    const w = video.videoWidth, h = video.videoHeight;
    if (!w || !h) throw new Error("No picture");
    const scale = Math.min(1, 1920 / Math.max(w, h));
    canvas.width = Math.max(1, Math.round(w * scale));
    canvas.height = Math.max(1, Math.round(h * scale));
    canvas.getContext("2d").drawImage(video, 0, 0, canvas.width, canvas.height);
  }

  function clearTarget(message, again = false) {
    clearTimeout(timer);
    request?.abort();
    request = target = null;
    open.disabled = true;
    frame.hidden = true;
    frame.width = 0;
    status.hidden = false;
    status.textContent = message;
    retry.hidden = !again;
  }

  function close() {
    clearTarget("");
    source = null;
    original.width = 0;
    picker.replaceChildren();
    $("compare-time").textContent = $("compare-from").textContent = "";
    dialog.close();
  }

  // Metadata alone can describe a frame that doesn't exist. Require the
  // actual seek to finish before sampling, never clamp into earlier footage.
  function decode(route, offset, controller) {
    const video = document.createElement("video");
    video.muted = video.playsInline = true;
    video.preload = "auto";
    const signal = controller.signal;
    return new Promise((resolve, reject) => {
      const timeout = setTimeout(() => finish("Timeout"), 20000);
      const cancel = () => finish("Canceled");
      function finish(error) {
        clearTimeout(timeout);
        signal.removeEventListener("abort", cancel);
        video.onloadedmetadata = video.onloadeddata = video.onseeked = video.onerror = null;
        if (error) reject(new Error(error));
        else resolve();
      }
      let sought = offset === 0;
      function ready() {
        if (!sought || video.seeking || video.readyState < 2) return;
        if (offset >= video.duration || Math.abs(video.currentTime - offset) > 0.1) return finish("Gap");
        try { draw(video, frame); }
        catch { return finish("Decode"); }
        finish();
      }
      if (signal.aborted) return cancel();
      signal.addEventListener("abort", cancel, {once: true});
      video.onloadedmetadata = () => {
        if (!Number.isFinite(video.duration) || offset >= video.duration) return finish("Gap");
        if (sought) ready();
        else {
          try { video.currentTime = offset; }
          catch { finish("Decode"); }
        }
      };
      video.onseeked = () => { sought = true; ready(); };
      video.onloadeddata = ready;
      video.onerror = () => finish([MediaError.MEDIA_ERR_DECODE, MediaError.MEDIA_ERR_SRC_NOT_SUPPORTED]
        .includes(video.error?.code) ? "Decode" : "Unavailable");
      video.src = "/api" + route;
    }).finally(() => {
      video.removeAttribute("src");
      video.load();
    });
  }

  async function readFrame(camera, clip, controller) {
    const route = cameraPath(camera) + "/clips/" + segment(clip.id);
    const offset = source.at - clip.start;
    try {
      await decode(route, offset, controller);
    } catch (error) {
      if (request !== controller || error.message === "Gap") throw error;
      // Probe the original before a conversion. Browsers can report an
      // expired clip or a busy transfer slot as an unsupported format.
      await api(route, {controller, method: "HEAD"});
      if (request !== controller || error.message !== "Decode") throw error;
      status.textContent = "Preparing browser playback…";
      await decode(route + "/compatible", offset, controller);
    }
  }

  async function load(follow = false) {
    const camera = picker.value;
    if (!source || !camera) return;
    const {from, at, username} = source;
    const controller = new AbortController();
    request = controller;
    open.disabled = true;
    const options = {controller, method: "POST"};
    let readingMedia = false;
    try {
      if (follow) {
        const data = await api(cameraPath(camera) + "/events", {...options, body: {at, target, keep: source.original}});
        if (request !== controller) return;
        const grants = await api("/cameras", {controller});
        if (request !== controller) return;
        if (!verify(grants, camera)) return expired();
        if (!openEvent(camera, at, target, data)) clearTarget("That clip is no longer listed.", true);
        return;
      }
      const data = await api(cameraPath(camera) + "/compare", {...options, body: {from, at}});
      if (request !== controller) return;
      if (data.username !== username) return expired();
      const clip = data.clip;
      if (!clip || !(clip.start <= at && at < clip.end)) return clearTarget("No recording at this time.");
      readingMedia = true;
      await readFrame(camera, clip, controller);
      if (request !== controller) return;
      // Recheck grants after buffering, before showing any target pixels.
      const grants = await api("/cameras", {controller});
      if (request !== controller) return;
      if (!verify(grants, camera)) return expired();
      target = clip.id;
      status.hidden = true;
      frame.hidden = false;
      open.disabled = false;
    } catch (error) {
      if (request !== controller) return;
      // A denied camera lookup is a change in access. A vanished MP4
      // can also be ordinary retention while reviewing an old event.
      if (error.message === "403" || (!readingMedia && error.message === "404")) return expired();
      const message = {
        "404": "This recording is no longer available.",
        "409": "That clip is no longer listed.",
        "429": "Playback is busy. Try again shortly.",
        "Gap": "The clip ends before this moment."
      }[error.message];
      clearTarget(message || "Couldn’t load this recording.", true);
    } finally {
      if (request === controller) request = null;
    }
  }

  function select() {
    clearTarget("Loading frame…");
    // Stepping through many cameras should not queue archive reads.
    timer = setTimeout(load, 120);
  }
  function step(n) {
    picker.selectedIndex = (picker.selectedIndex + n + picker.length) % picker.length;
    select();
  }

  $("compare").onclick = () => {
    if (dialog.open) return;
    source = capture();
    if (!source) return;
    try { draw(source.video, original); }
    catch { close(); return; }
    const {from, cameras, label} = source;
    $("compare-time").textContent = label;
    $("compare-from").textContent = cameras.find(c => c.id === from).name;
    picker.replaceChildren(...cameras.filter(c => c.id !== from).map(c => new Option(c.name, c.id)));
    $("compare-previous").hidden = $("compare-next").hidden = picker.length < 2;
    dialog.showModal();
    select();
  };
  $("compare-previous").onclick = () => step(-1);
  $("compare-next").onclick = () => step(1);
  $("compare-close").onclick = close;
  dialog.oncancel = close;
  picker.onchange = retry.onclick = select;
  open.onclick = () => load(true);
  return {close};
}
