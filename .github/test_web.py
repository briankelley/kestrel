"""Offline companion checks. Install Playwright and its Chromium to include interactions."""
import base64
import re
import shutil
import subprocess
import unittest
from collections import Counter
from html.parser import HTMLParser
from importlib.util import find_spec
from pathlib import Path
from urllib.parse import urlsplit


WEB = Path(__file__).resolve().parents[1] / "web"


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

    def route(self, route):
        url = urlsplit(route.request.url)
        self.assertEqual(url.hostname, "kestrel.invalid")
        path = url.path
        self.calls[path] += 1
        if path in ("/", "/kestrel.js", "/kestrel.css"):
            route.fulfill(path=WEB / (path[1:] or "index.html"))
        elif path == "/api/cameras":
            route.fulfill(json=dict(cameras=self.cameras, username="sample", sample=True))
        elif path == "/api/logout":
            self.assertEqual(route.request.method, "POST")
            if self.calls[path] == 1:
                route.abort("connectionfailed")
            else:
                route.fulfill(status=204)
        elif path.endswith("/preview.jpg"):
            route.fulfill(content_type="image/jpeg", body=self.preview)
        elif path.endswith("/events"):
            route.fulfill(json={"events": self.events})
        elif path == "/api/cameras/0/clips/test" and self.video:
            route.fulfill(body=self.video, content_type="video/webm")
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

    @unittest.skipUnless(shutil.which("ffmpeg"), "requires FFmpeg for the synthetic clip")
    def test_playback_zoom_preserves_native_controls_and_media(self):
        # A red stripe covers the left quarter. Zooming towards it should
        # change the pixel at 30% from blue to red, including on pause.
        self.video = subprocess.check_output([
            "ffmpeg", "-loglevel", "error", "-nostdin", "-f", "lavfi", "-i",
            "color=blue:size=320x180:rate=8:duration=8,drawbox=0:0:80:180:red:fill",
            "-threads", "1", "-c:v", "libvpx", "-f", "webm", "pipe:1",
        ], timeout=10)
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
