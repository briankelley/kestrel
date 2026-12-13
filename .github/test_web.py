"""Offline companion checks. Install Playwright and its Chromium to include interactions."""
import base64
import re
import shutil
import subprocess
import tempfile
import unittest
from collections import Counter
from html.parser import HTMLParser
from importlib.util import find_spec
from pathlib import Path
from urllib.parse import urlsplit


WEB = Path(__file__).resolve().parents[1] / "web"


def synthetic_clip():
    if not shutil.which("ffmpeg"):
        raise unittest.SkipTest("requires FFmpeg for the synthetic clip")
    # Give the muxer a seekable output so the duration and index are present.
    with tempfile.TemporaryFile() as video:
        subprocess.run([
            "ffmpeg", "-loglevel", "error", "-nostdin", "-f", "lavfi", "-i",
            "color=blue:size=320x180:rate=8:duration=8,drawbox=0:0:80:180:red:fill,"
            "drawbox=140:80:40:20:lime:fill:enable='gte(t,4)'",
            "-threads", "1", "-c:v", "libvpx", "-f", "webm", "-y", "/dev/stdout",
        ], stdout=video, check=True, timeout=10)
        video.seek(0)
        return video.read()


class Markup(HTMLParser):
    def __init__(self):
        super().__init__()
        self.ids = Counter()
        self.links = set()
        self.inline = []

    def handle_starttag(self, tag, attrs):
        for key, value in attrs:
            if key == "id":
                self.ids[value] += 1
            elif key in {"for", "aria-controls", "aria-labelledby", "aria-describedby"}:
                self.links.update(value.split())
            elif key == "href" and value.startswith("#"):
                self.links.add(value[1:])
            elif key.startswith("on") or key == "style":
                self.inline.append(key)


class WebAssets(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.markup = Markup()
        cls.markup.feed((WEB / "index.html").read_text(encoding="utf-8"))
        cls.markup.close()
        cls.script = (WEB / "kestrel.js").read_text(encoding="utf-8")

    def test_unique_ids_across_icons_and_controls(self):
        self.assertFalse([k for k, n in self.markup.ids.items() if n != 1])

    def test_icons_labels_and_literal_script_lookups_resolve(self):
        lookups = set(re.findall(r'\$\("([^"]+)"\)', self.script))
        self.assertIn("refresh", lookups)
        self.assertFalse((self.markup.links | lookups) - self.markup.ids.keys())

    def test_no_inline_handlers_or_styles_blocked_by_content_policy(self):
        self.assertEqual(self.markup.inline, [])


@unittest.skipUnless(find_spec("playwright"), "requires Playwright with Chromium")
class WebInteractions(unittest.TestCase):
    """Intercept every request. No camera, local server, or archive is required."""

    @classmethod
    def setUpClass(cls):
        from playwright.sync_api import sync_playwright

        engine = cls.enterClassContext(sync_playwright())
        cls.browser = engine.chromium.launch(headless=True, args=[
            "--disable-background-networking", "--disable-gpu",
            "--host-resolver-rules=MAP * ~NOTFOUND",
        ])
        cls.addClassCleanup(cls.browser.close)

    def setUp(self):
        context = self.browser.new_context(
            viewport={"width": 850, "height": 360}, service_workers="block"
        )
        self.addCleanup(context.close)
        self.page = context.new_page()
        self.page.set_default_timeout(4000)
        self.errors = []
        self.page.on("pageerror", self.errors.append)
        self.calls = Counter()
        self.events = []
        self.video = None
        self.zones = None
        self.saved_zones = []
        self.hold_probe = None
        self.pending_probe = None
        self.cameras = [
            dict(id=str(i), name=f"Camera {i}", live=True, events=i % 2 == 0, zones=False)
            for i in range(16)
        ]
        preview = self.page.evaluate("document.createElement('canvas').toDataURL('image/jpeg')")
        self.preview = base64.b64decode(preview.split(",")[1])
        context.route("**/*", self.route)
        self.page.goto("http://kestrel.invalid/")
        self.page.wait_for_selector(".tile.ready")

    def tearDown(self):
        self.assertFalse(self.errors)

    def serve_video(self, route):
        size = len(self.video)
        headers = {"Accept-Ranges": "bytes"}
        if route.request.headers.get("range") == "bytes=0-":
            headers["Content-Range"] = f"bytes 0-{size - 1}/{size}"
        route.fulfill(status=206 if "Content-Range" in headers else 200,
                      headers=headers, body=self.video, content_type="video/webm")

    def route(self, route):
        url = urlsplit(route.request.url)
        self.assertEqual(url.hostname, "kestrel.invalid")
        path = url.path
        self.calls[path] += 1
        if path in ("/", "/kestrel.js", "/kestrel.css"):
            route.fulfill(path=WEB / (path[1:] or "index.html"))
        elif path == "/api/cameras":
            route.fulfill(json=dict(cameras=self.cameras, username="sample",
                                    sample=self.zones is None, motion_only=True))
        elif path == "/api/logout":
            self.assertEqual(route.request.method, "POST")
            if self.calls[path] == 1:
                route.abort("connectionfailed")
            else:
                route.fulfill(status=204)
        elif path.endswith("/preview.jpg"):
            route.fulfill(content_type="image/jpeg", body=self.preview)
        elif path == "/api/cameras/0/zones" and self.zones is not None:
            if route.request.method == "GET":
                route.fulfill(headers={"ETag": '"original"'}, json=dict(sensitivity=50, zones=self.zones))
            else:
                self.assertEqual(route.request.method, "PUT")
                self.assertEqual(route.request.headers["if-match"], '"original"')
                self.saved_zones.append(route.request.post_data_json["zones"])
                route.fulfill(status=412)
        elif path == "/api/cameras/0/zone-test":
            if self.hold_probe and self.hold_probe(route.request):
                self.assertIsNone(self.pending_probe)
                self.pending_probe = route
            else:
                route.fulfill(json=dict(changed=0, ignored=0, threshold=35, triggered=False))
        elif path.endswith("/events"):
            route.fulfill(json={"events": self.events})
        elif path == "/api/cameras/0/clips/test" and self.video:
            self.serve_video(route)
        else:
            route.fulfill(status=404)

    def test_retry_sign_out_after_failure_and_reload(self):
        page = self.page
        page.click("#logout")
        page.wait_for_selector("#retry-logout")
        page.reload()
        page.wait_for_selector("#retry-logout")
        self.assertEqual(self.calls["/api/cameras"], 1)
        self.assertFalse(page.is_visible("#app"))
        self.assertFalse(page.is_visible("#credentials"))
        page.click("#retry-logout")
        page.wait_for_selector("#credentials")
        self.assertTrue(page.is_enabled("#account"))
        self.assertEqual(self.calls["/api/logout"], 2)

    def test_wall_paging_zoom_focus_and_return(self):
        page = self.page
        tile = page.locator(".tile.ready:nth-child(3)")
        tile.hover()
        page.mouse.wheel(0, -80)
        page.wait_for_selector(".magnification:not(:empty)")
        page.keyboard.down("Shift")
        page.mouse.wheel(0, 80)
        page.keyboard.up("Shift")
        page.wait_for_selector("#wall-up:enabled")
        page.click("#wall-up")
        page.wait_for_selector("#wall-up:disabled")
        tile.press("Enter")
        tile.hover()
        self.assertTrue(tile.evaluate("e => e.matches(':focus-visible:hover')"))
        self.assertEqual(tile.evaluate("e => getComputedStyle(e).outlineStyle"), "solid")
        self.assertEqual(page.inner_text("#zoom-reset"), "1.25×")
        page.keyboard.press("e")
        page.wait_for_selector("#history")
        self.assertEqual(page.input_value("#camera"), "2")
        page.keyboard.press("Escape")
        self.assertEqual(page.inner_text(".tile:visible .camera-name"), "Camera 2")
        self.assertEqual(page.inner_text("#zoom-reset"), "1.25×")
        page.keyboard.press("Escape")
        page.wait_for_selector("#wall-down:enabled")
        page.set_viewport_size({"width": 1280, "height": 800})
        page.wait_for_selector("#wall-paging", state="hidden")

    def test_overlap_precise_duration_and_selection_with_same_start(self):
        def clip(start, end):
            return dict(id=str(start), start=start, end=end)

        whole = clip(0, 100)
        self.events = [
            dict(id="a", start=0, end=100, duration=99, clips=[whole, clip(40, 80)]),
            dict(id="b", start=0, end=100, duration=100, clips=[whole, clip(20, 30), clip(40, 100)]),
            dict(id="c", start=0, end=100, duration=100, clips=[clip(0, 35), clip(40, 100)]),
        ]
        page = self.page
        page.click("#events-tab")
        page.wait_for_selector(".event")
        self.assertEqual(page.locator(".event span").all_text_contents(),
                         ["1m 39s", "1m 40s", "1m 40sPartial"])
        page.locator(".event").nth(1).click()
        self.events.pop()
        page.click("#refresh")
        page.wait_for_selector("#refresh:enabled")
        self.assertEqual(page.locator(".event").count(), 2)
        self.assertEqual(page.inner_text(".event[aria-current] span"), "1m 40s")
        self.assertEqual(page.locator("#clips option").count(), 3)

    def test_jump_uses_local_clock_and_keeps_the_instant_across_cameras(self):
        page = self.page
        cdp = page.context.new_cdp_session(page)
        cdp.send("Emulation.setTimezoneOverride", {"timezoneId": "America/New_York"})
        page.set_viewport_size({"width": 320, "height": 568})
        page.reload()
        self.video = synthetic_clip()
        page.route("**/2/clips/test", self.serve_video)
        searches = []

        def record(request):
            if "/events" in request.url and request.method == "POST":
                searches.append((request.url, request.post_data_json))

        page.on("request", record)
        page.click("#events-tab")
        page.click("#jump")
        page.fill("#jump-date", "2026-03-08")
        page.fill("#jump-time", "02:30:05")
        page.click("#jump-go")
        self.assertIn("skip", page.inner_text("#jump-zone"))
        page.fill("#jump-date", "2026-11-01")
        page.fill("#jump-time", "01:30:05")
        page.select_option("#jump-offset", index=1)
        self.assertFalse(searches)
        at = 1793514605  # Second 01:30:05, five hours behind UTC.
        shared = dict(id="test", start=at - 5, end=at + 3)
        self.events = [
            dict(id="later", start=at + 1, end=at + 3, duration=2, clips=[shared]),
            dict(id="match", start=at - 13, end=at + 3, duration=16,
                 clips=[dict(id="early", start=at - 13, end=at - 5), shared]),
        ]
        page.click("#jump-go")
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.readyState >= 2 && !v.seeking && v.paused && v.currentTime === 5;
        }""")
        self.assertEqual(page.input_value("#clips"), "1")
        self.assertEqual(self.calls["/api/cameras/0/clips/early"], 0)
        self.assertEqual(page.inner_text("#event-gap"), "")
        page.click("#inspect-in")
        page.click("#refresh")
        page.wait_for_selector("#refresh:enabled")
        self.assertEqual(page.inner_text("#inspect-level"), "1.25×")
        self.assertEqual(self.calls["/api/cameras/0/clips/test"], 1)
        self.events = [dict(id=None, start=at - 10, end=at + 14, duration=24, clips=[
            dict(id="test", start=at - 10, end=at - 2), dict(id="late", start=at + 6, end=at + 14)])]
        page.select_option("#camera", "2")
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith("/2/clips/test") && !v.seeking && v.paused && v.currentTime > 7.8;
        }""")
        self.assertIn("2s earlier", page.inner_text("#event-gap"))
        self.events = []
        page.select_option("#camera", "4")
        page.wait_for_selector("#refresh:enabled")
        self.assertIn("30 minutes", page.inner_text("#player-message"))
        page.click("#event-at")
        self.assertEqual(page.input_value("#jump-offset"), str(at * 1000))
        page.keyboard.press("Escape")
        page.click("#latest")
        page.wait_for_selector("#refresh:enabled")
        self.assertFalse(page.is_visible("#event-range"))
        self.assertEqual(page.inner_text("#player-message"), "No motion events yet.")
        self.assertEqual(searches, [
            (f"http://kestrel.invalid/api/cameras/{i}/events", {"at": at}) for i in (0, 0, 2, 4)
        ])

    def test_search_finishing_while_hidden_waits_for_access_before_loading_media(self):
        page = self.page
        self.video = synthetic_clip()
        page.click("#events-tab")
        page.wait_for_selector("#refresh:enabled")
        waiting = []
        page.route("**/0/events", waiting.append)
        page.click("#jump")
        with page.expect_request("**/0/events"):
            page.click("#jump-go")
        page.evaluate("""() => {
            Object.defineProperty(document, "hidden", {configurable: true, value: true});
            document.dispatchEvent(new Event("visibilitychange"));
        }""")
        route, = waiting
        at = route.request.post_data_json["at"]
        clip = dict(id="test", start=at - 7.95, end=at + .05)
        event = dict(id=None, start=at - 8, end=at + 1, duration=8, clips=[clip])
        route.fulfill(json={"events": [event]})
        page.wait_for_selector("#refresh:enabled", state="attached")
        self.assertFalse(page.locator("video").evaluate("v => v.src"))
        page.evaluate("""() => {
            delete document.hidden;
            document.dispatchEvent(new Event("visibilitychange"));
        }""")
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.readyState >= 2 && !v.seeking && Math.abs(v.currentTime - 7.95) < .01 && v.paused;
        }""")

    def test_edit_live_zone_preview_undo_keyboard_and_conflict(self):
        self.zones = [dict(x=.125, y=.125, w=.375, h=.5, exclude=True)]
        self.cameras[0]["zones"] = True
        page = self.page
        page.set_viewport_size({"width": 1080, "height": 720})
        page.reload()
        page.click(".tile.ready:first-child")
        page.click("#edit")
        page.wait_for_selector("#zone-edit:enabled")
        canvas = page.locator(".tile:visible canvas")
        box = canvas.bounding_box()
        # The test canvas is a black 300×150 JPEG, letterboxed vertically.
        width = box["width"]
        height = width / 2

        def point(x, y):
            return box["x"] + width * x, box["y"] + box["height"] / 2 + height * (y - .5)

        def corner():
            return canvas.evaluate("e => e.getContext('2d').getImageData(37, 18, 1, 1).data[2]")

        def moved(request):
            return request.url.endswith("/zone-test") and request.post_data_json["zones"][0]["x"] > .2

        page.mouse.click(*point(.25, .25))
        self.assertGreater(corner(), 200)  # White selection handle.
        page.wait_for_selector("#zone-changed:text('0 changed')")
        self.hold_probe = moved
        page.mouse.down()
        with page.expect_request(moved) as probe:
            page.mouse.move(*point(.375, .375))
        self.assertTrue(page.is_disabled("#save"))
        self.assertLess(corner(), 30)
        drafts = probe.value.post_data_json["zones"]
        self.assertEqual(len(drafts), 1)
        self.assertAlmostEqual(drafts[0]["x"], .25, places=4)
        self.assertTrue(drafts[0]["exclude"])
        # Move again with a probe pending. No response for the old rectangle
        # should be displayed, even before the next poll arrives.
        page.mouse.move(*point(.5, .5))
        self.assertEqual(page.inner_text("#zone-changed"), "— changed")
        self.hold_probe = None
        self.pending_probe.fulfill(json=dict(changed=70, ignored=0, threshold=35, triggered=True))
        page.wait_for_selector("#zone-changed:not(:text('— changed'))")
        self.assertEqual(page.inner_text("#zone-changed"), "0 changed")
        page.mouse.up()
        page.keyboard.press("Control+z")
        self.assertGreater(corner(), 200)
        page.mouse.move(*point(.5, .625))
        page.mouse.down()
        page.mouse.move(*point(.625, .75))
        page.mouse.up()
        page.keyboard.press("ArrowRight")
        page.keyboard.press("Shift+ArrowDown")
        page.keyboard.press("Delete")
        self.assertTrue(page.is_disabled("#zone-edit"))
        page.keyboard.press("Control+z")
        self.assertTrue(page.is_enabled("#delete-zone"))
        self.assertEqual(self.saved_zones, [])
        page.click("#save")
        page.wait_for_selector("#save:text('Reload zones')")
        zone, = self.saved_zones[0]
        self.assertAlmostEqual(zone["x"], .125 + 1 / 160, places=4)
        self.assertAlmostEqual(zone["w"], .5, places=4)
        self.assertAlmostEqual(zone["h"], .625 + 1 / 90, places=4)
        self.assertTrue(zone["exclude"])
        self.assertTrue(page.is_disabled("#delete-zone"))
        page.click("#save")
        page.wait_for_selector("#zone-edit:enabled")
        self.assertEqual(len(self.saved_zones), 1)

    def test_suspension_while_checking_clip_prevents_fallback_autoplay(self):
        self.video = synthetic_clip()
        clips = [dict(id="test", start=0, end=8), dict(id="broken", start=8, end=16)]
        self.events = [dict(id=None, start=0, end=16, duration=16, clips=clips)]
        pending = []

        def original(route):
            if route.request.method == "HEAD":
                pending.append(route)
            else:
                route.fulfill(body=b"unplayable", content_type="video/mp4")

        page = self.page
        page.route("**/clips/broken", original)
        page.route("**/clips/broken/compatible", self.serve_video)
        page.click("#events-tab")
        page.wait_for_selector("#inspect-in:enabled")
        with page.expect_request(lambda r: r.method == "HEAD" and r.url.endswith("/clips/broken")):
            page.click("#next-clip")
        page.evaluate("""() => {
            Object.defineProperty(document, "hidden", {configurable: true, value: true});
            document.dispatchEvent(new Event("visibilitychange"));
            delete document.hidden;
            document.dispatchEvent(new Event("visibilitychange"));
        }""")
        page.wait_for_selector("#history")
        self.assertEqual(len(pending), 1)
        pending[0].fulfill(status=200)
        page.wait_for_function("""() => {
            const v = document.querySelector('video');
            return v.currentSrc.endsWith('/compatible') && v.readyState >= 2;
        }""")
        self.assertTrue(page.locator("video").evaluate("v => v.paused"))

    def test_event_timeline_seeks_across_gaps_and_compatible_clips_on_release(self):
        page = self.page
        self.video = synthetic_clip()
        clips = [dict(id="test", start=0, end=8), dict(id="broken", start=10, end=18),
                 dict(id="expired", start=18, end=26)]
        self.events = [dict(id=None, start=0, end=26, duration=26, clips=clips)]
        requests = []
        page.on("request", lambda r: requests.append(r.url) if "/clips/" in r.url else None)
        page.route("**/clips/broken", lambda r: r.fulfill(body=b"unsupported", content_type="video/mp4"))
        page.route("**/clips/broken/compatible", self.serve_video)
        page.click("#events-tab")
        page.click("#inspect-in:enabled")
        video = page.locator("video")
        slider = page.get_by_role("slider", name="Event timeline")
        rail = page.locator("#track").bounding_box()

        def at(seconds):
            return rail["x"] + rail["width"] * seconds / 26, rail["y"] + 3

        def paused(suffix, seconds):
            page.wait_for_function("""([suffix, seconds]) => {
                const v = document.querySelector("video");
                return v.currentSrc.endsWith(suffix) && v.readyState >= 2 && !v.seeking &&
                    v.paused && Math.abs(v.currentTime - seconds) < 0.05;
            }""", arg=[suffix, seconds])
            self.assertEqual(page.inner_text("#inspect-level"), "1.25×")
            # The synthetic frame turns green at its centre after four seconds.
            green = video.evaluate("""v => {
                const ctx = document.createElement("canvas").getContext("2d");
                ctx.drawImage(v, 160, 90, 1, 1, 0, 0, 1, 1);
                return ctx.getImageData(0, 0, 1, 1).data[1];
            }""")
            self.assertEqual(green > 200, seconds >= 4)

        paused("/test", 0)
        # Covered timestamps in the last 100 ms must not snap backwards.
        page.mouse.click(*at(7.95))
        paused("/test", 7.95)
        self.assertAlmostEqual(video.evaluate("v => v.currentTime"), 7.95, delta=.01)
        page.mouse.click(*at(5))
        paused("/test", 5)
        count = len(requests)
        page.mouse.move(*at(9))
        self.assertIn("No recording", page.inner_text("#track-caption"))
        page.mouse.down()
        page.mouse.move(*at(15), steps=6)
        self.assertAlmostEqual(float(slider.get_attribute("aria-valuenow")), 15, delta=.05)
        paused("/test", 5)
        self.assertEqual(len(requests), count)
        page.mouse.up()
        paused("/compatible", 5)
        self.assertEqual(page.get_attribute("#download-clip", "href"), "/api/cameras/0/clips/broken")
        count = len(requests)
        page.click("#refresh")
        page.wait_for_selector("#refresh:enabled")
        paused("/compatible", 5)
        page.mouse.click(*at(9))
        paused("/compatible", 0)
        page.keyboard.down("ArrowLeft")
        self.assertIn("No recording", slider.get_attribute("aria-valuetext"))
        self.assertEqual(len(requests), count)
        page.keyboard.up("ArrowLeft")
        paused("/test", 7.9)
        slider.press("End")
        page.wait_for_selector("#clips option:disabled", state="attached")
        self.assertIsNone(page.get_attribute("#download-clip", "href"))
        self.assertEqual(page.locator("#track-gaps span").count(), 2)
        slider.press("Home")
        paused("/test", 0)
        video.evaluate("v => v.play()")
        slider.press("PageUp")
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith("/compatible") && !v.paused && v.currentTime > 0.1;
        }""")
        self.assertTrue(page.is_disabled("#next-clip"))

    def test_dense_timeline_keeps_progress_visible_and_captures_release(self):
        self.video = synthetic_clip()
        clips = [dict(id=str(i), start=8 * i, end=8 * i + 7.94) for i in range(512)]
        self.events = [dict(id=None, start=0, end=4096, duration=4096, clips=clips)]
        page = self.page
        page.set_viewport_size({"width": 320, "height": 568})
        page.route("**/clips/*", self.serve_video)
        page.click("#events-tab")
        page.wait_for_selector("#inspect-in:enabled")
        rail = page.locator("#track").bounding_box()
        gaps = page.locator("#track-gaps span")
        self.assertEqual(gaps.count(), 511)
        self.assertLess(gaps.first.bounding_box()["height"], rail["height"])
        page.mouse.move(rail["x"] + rail["width"] / 2, rail["y"])
        page.mouse.down()
        page.mouse.move(319, 0)
        self.assertEqual(page.input_value("#clips"), "0")
        page.mouse.up()
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith("/511") && !v.seeking && v.currentTime > 7.8;
        }""")
        page.keyboard.press("=")
        self.assertEqual(page.inner_text("#inspect-level"), "1.25×")
        page.keyboard.press("ArrowLeft")
        self.assertAlmostEqual(page.locator("video").evaluate("v => v.currentTime"), 6.84, delta=.05)
        self.assertEqual(page.input_value("#clips"), "511")

    def test_playback_zoom_preserves_native_controls_and_media(self):
        # A red stripe covers the left quarter. Zooming towards it should
        # change the pixel at 30% from blue to red, including on pause.
        self.video = synthetic_clip()
        clip = dict(id="test", start=0, end=8)
        self.events = [dict(id=None, start=0, end=8, duration=8, clips=[clip])]
        page = self.page
        page.set_viewport_size({"width": 1280, "height": 720})
        frame = page.locator("#clip-frame")

        def red():
            image = base64.b64encode(frame.screenshot()).decode()
            return page.evaluate("""async image => {
                const bytes = Uint8Array.from(atob(image), c => c.charCodeAt(0));
                const bitmap = await createImageBitmap(new Blob([bytes], {type: "image/png"}));
                const ctx = document.createElement("canvas").getContext("2d");
                ctx.drawImage(bitmap, bitmap.width * .30, bitmap.height * .35, 1, 1, 0, 0, 1, 1);
                bitmap.close();
                return ctx.getImageData(0, 0, 1, 1).data[0];
            }""", image)

        for fallback in [False, True]:
            if fallback:
                page.add_init_script("""const supports = CSS.supports.bind(CSS);
                    CSS.supports = (...args) => args[0] !== "object-view-box" && supports(...args);""")
                page.reload()
            page.click("#events-tab")
            page.wait_for_selector("#inspect-in:enabled")
            self.assertFalse(page.is_visible("#timeline"))
            count = self.calls["/api/cameras/0/clips/test"]
            video = page.locator("video")
            bounds = video.bounding_box()
            self.assertLess(red(), 30)
            frame.hover(position={"x": 100, "y": 150})
            for level in ("1.25×", "1.56×"):
                page.mouse.wheel(0, -80)
                page.wait_for_function("s => document.querySelector('#inspect-level').textContent === s", arg=level)
            self.assertGreater(red(), 220)
            self.assertTrue(video.evaluate("e => e.paused && e.controls"))
            video.evaluate("e => e.play()")
            page.mouse.wheel(0, -80)
            page.wait_for_function("document.querySelector('#inspect-level').textContent === '1.95×'")
            page.wait_for_function("document.querySelector('video').currentTime > 0.1")
            self.assertGreater(red(), 220)
            self.assertEqual(video.bounding_box(), bounds)
            self.assertTrue(video.evaluate("e => !e.paused && e.controls"))
            frame.hover(position={"x": 500, "y": 150})
            page.mouse.down()
            page.mouse.move(bounds["x"] + 350, bounds["y"] + 150, steps=4)
            page.mouse.up()
            self.assertLess(red(), 30)
            self.assertTrue(video.evaluate("e => !e.paused"))
            page.click("#inspect-reset")
            self.assertEqual(page.inner_text("#inspect-level"), "1×")
            self.assertEqual(self.calls["/api/cameras/0/clips/test"], count)


if __name__ == "__main__":
    unittest.main()
