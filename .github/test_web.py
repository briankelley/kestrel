"""Offline companion checks. Pass WebAssets to run only dependency-free markup tests."""
import base64
import json
import re
import shutil
import subprocess
import tempfile
import unittest
from collections import Counter
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import urlsplit


WEB = Path(__file__).resolve().parents[1] / "web"
# Most UI cases start with a paired tab. Authentication cases below use
# separate browser contexts without this fixture.
PAIRED = """if (location.origin === 'http://kestrel.invalid' && !sessionStorage.getItem('kestrel-tab-proof')) {
    sessionStorage.setItem('kestrel-tab-proof', 'a'.repeat(64));
    sessionStorage.setItem('kestrel-tab-login', '3'.repeat(32));
}"""


def synthetic_clip(duration=8):
    if not shutil.which("ffmpeg"):
        raise RuntimeError("requires FFmpeg for the synthetic clip")
    # Give the muxer a seekable output so the duration and index are present.
    with tempfile.TemporaryFile() as video:
        subprocess.run([
            "ffmpeg", "-loglevel", "error", "-nostdin", "-f", "lavfi", "-i",
            f"color=blue:size=320x180:rate=8:duration={duration},drawbox=0:0:80:180:red:fill,"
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
        if tag == "style" or (tag == "script" and "src" not in dict(attrs)):
            self.inline.append(tag)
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
        cls.script = "\n".join(path.read_text(encoding="utf-8") for path in WEB.glob("*.js"))

    def test_unique_ids_across_icons_and_controls(self):
        self.assertFalse([k for k, n in self.markup.ids.items() if n != 1])

    def test_icons_labels_and_literal_script_lookups_resolve(self):
        lookups = set(re.findall(r'\$\("([^"]+)"\)', self.script))
        self.assertIn("refresh", lookups)
        self.assertFalse((self.markup.links | lookups) - self.markup.ids.keys())

    def test_no_inline_handlers_or_styles_blocked_by_content_policy(self):
        self.assertEqual(self.markup.inline, [])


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
        context.add_init_script(PAIRED)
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
        if path in ("/", "/kestrel.js", "/compare.js", "/kestrel.css"):
            headers = {}
            if path == "/":
                server = (WEB.parent / "src/bin/kestrel-web.rs").read_text(encoding="utf-8")
                policy = re.search(r'"content-security-policy",\s*"([^"]+)"', server)
                self.assertIsNotNone(policy)
                headers["Content-Security-Policy"] = policy[1]
            route.fulfill(path=WEB / (path[1:] or "index.html"), headers=headers)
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

    @staticmethod
    def incident_span(start, end):
        return dict(start_unix=start, end_unix=end, start_utc=f"2026-01-01T00:00:{start:02}Z",
                    end_utc=f"2026-01-01T00:00:{end:02}Z")

    def incident_manifest(self, *, garage_first=False):
        gate, garage = self.incident_span(0, 4), self.incident_span(4, 8)
        if garage_first:
            gate, garage = garage, gate
        cameras = [dict(id="gate", coverage=[gate], gaps=[garage]),
                   dict(id="garage", coverage=[garage], gaps=[gate])]
        clips = [dict(camera="gate", file="000001.mp4", recorded=gate, excerpt=gate),
                 dict(camera="garage", file="000002.mp4", recorded=garage, excerpt=garage)]
        return dict(window=self.incident_span(0, 8), cameras=cameras, clips=clips,
                    playback_order=[1, 0] if garage_first else [0, 1], compilation=None)

    def open_incident(self, manifest):
        player = WEB.parent / "src/review/incident/player.html"
        html = player.read_text(encoding="utf-8").replace("<!--KestrelManifest-->", json.dumps(manifest))

        def incident(route):
            if route.request.url.endswith("/index.html"):
                route.fulfill(content_type="text/html", body=html)
            elif route.request.url.endswith(("/000002.mp4", "/incident.mp4")):
                # Use the portable test video at the actual export filenames.
                if self.video is None:
                    self.video = synthetic_clip()
                self.serve_video(route)
            else:
                route.fulfill(content_type="video/mp4", body=b"damaged")

        self.page.route("**/incident/*", incident)
        self.page.goto("http://kestrel.invalid/incident/index.html")

    def test_offline_incident_checks_names_before_playback_and_download(self):
        for error in ("original", "compilation", "order", "missing order", "missing clips"):
            with self.subTest(error=error):
                manifest = self.incident_manifest()
                if error == "original":
                    manifest["clips"][1]["file"] = "000003.mp4"
                elif error == "compilation":
                    manifest["compilation"] = dict(file="review.mp4", chapters=[dict(start_seconds=0)])
                elif error == "order":
                    manifest["playback_order"] = [0, 2]
                elif error == "missing order":
                    del manifest["playback_order"]
                else:
                    del manifest["clips"]
                self.open_incident(manifest)
                self.assertIn("Check manifest.json", self.page.inner_text("#status"))
                self.assertTrue(self.page.is_disabled("#play"))
                self.assertIsNone(self.page.get_attribute("#player", "src"))
                self.assertTrue(self.page.is_hidden("#reel"))
                self.assertEqual(self.page.locator("#clips a").count(), 0)

    def test_offline_incident_separates_playback_order_from_numbered_downloads(self):
        page = self.page
        manifest = self.incident_manifest(garage_first=True)
        self.open_incident(manifest)
        self.assertEqual(page.get_attribute("#player", "src"), "000002.mp4")
        manifest["compilation"] = dict(file="incident.mp4", chapters=[
            dict(start_seconds=0), dict(start_seconds=4)])
        self.open_incident(manifest)
        self.assertEqual(page.get_attribute("#player", "src"), "incident.mp4")
        self.assertTrue(page.is_visible("#reel"))
        self.assertEqual(page.get_attribute("#reel", "href"), "incident.mp4")
        links = page.locator("#clips a")
        self.assertEqual(links.count(), 2)
        for i, name in enumerate(["000001.mp4", "000002.mp4"]):
            self.assertEqual(links.nth(i).get_attribute("href"), name)
            self.assertEqual(links.nth(i).get_attribute("download"), name)
            self.assertEqual(links.nth(i).get_attribute("target"), "_blank")
            self.assertEqual(links.nth(i).get_attribute("rel"), "noopener")

    def test_offline_incident_keeps_overlapping_original_out_of_reel_order(self):
        from playwright.sync_api import expect

        manifest = self.incident_manifest()
        manifest["clips"][1]["file"] = "000003.mp4"
        manifest["clips"].insert(1, dict(camera="gate", file="000002.mp4",
                                         recorded=self.incident_span(1, 3), excerpt=None))
        manifest["playback_order"] = [0, 2]
        manifest["compilation"] = dict(file="incident.mp4", chapters=[
            dict(start_seconds=0, source="000001.mp4"), dict(start_seconds=4, source="000003.mp4")])
        self.open_incident(manifest)
        page = self.page
        video = page.locator("#player")
        expect(video).to_have_js_property("readyState", 4)
        page.click("#next")
        self.assertIn("garage", page.inner_text("#caption"))
        self.assertEqual(page.inner_text("#position"), "2 / 2")
        self.assertEqual(video.get_attribute("src"), "incident.mp4")
        self.assertGreaterEqual(video.evaluate("v => v.currentTime"), 4)
        page.locator("#clips button", has_text="Overlapping original").click()
        self.assertEqual(video.get_attribute("src"), "000002.mp4")
        self.assertEqual(page.inner_text("#position"), "")
        self.assertLess(video.evaluate("v => v.currentTime"), 1)
        links = page.locator("#clips a")
        self.assertEqual([a.get_attribute("download") for a in links.all()],
                         ["000001.mp4", "000002.mp4", "000003.mp4"])

    def test_offline_incident_skips_failed_originals_only_in_sequence(self):
        from playwright.sync_api import expect

        page = self.page
        self.open_incident(self.incident_manifest())
        page.locator('#status:text("Cannot play 000001.mp4")').wait_for()
        self.assertEqual(page.inner_text("#position"), "1 / 2")
        page.click("#play")
        page.locator('#status:text("Skipped 000001.mp4")').wait_for()
        expect(page.locator("video")).not_to_have_js_property("currentTime", 0)
        self.assertEqual(page.inner_text("#position"), "2 / 2")
        self.assertIn("000001.mp4", page.inner_text("#status"))
        page.locator("#clips button").first.click()
        page.locator('#status:text("Cannot play 000001.mp4")').wait_for()
        self.assertEqual(page.inner_text("#position"), "1 / 2")
        self.assertIn("000001.mp4", page.inner_text("#status"))

    def login_page(self, block_storage=False):
        context = self.browser.new_context(service_workers="block")
        self.addCleanup(context.close)
        page = context.new_page()
        page.set_default_timeout(4000)
        page.on("pageerror", self.errors.append)
        page.route("**/*", self.route)
        if block_storage:
            page.add_init_script("""Object.defineProperty(window, "sessionStorage", {
                get() { throw new Error("Storage disabled") }
            })""")
        page.goto("http://kestrel.invalid/")
        page.wait_for_selector("#account:enabled")
        return page

    def test_session_proof_survives_reload_and_failed_logout_only_in_its_origin(self):
        page = self.login_page()
        proof = "ce" * 32
        requests = []
        page.on("request", requests.append)
        page.route("**/api/login", lambda r: r.fulfill(status=204, headers={"X-Kestrel-Session": proof}))
        page.fill("#account", "sample")
        page.fill("#key", "fixture")
        page.click("#login button.primary")
        page.wait_for_selector(".tile.ready")
        page.reload()
        page.wait_for_selector(".tile.ready")
        page.click("#events-tab")
        page.wait_for_selector("#history")
        self.assertEqual(page.evaluate("localStorage.length"), 0)
        self.assertEqual(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"), proof)
        # A second listener on the same host must not receive this origin's proof.
        page.goto("http://kestrel.invalid:8977/")
        page.wait_for_selector("#account:enabled")
        self.assertIsNone(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"))
        page.goto("http://kestrel.invalid/")
        page.wait_for_selector(".tile.ready")
        page.click("#logout")
        page.wait_for_selector("#retry-logout")
        self.assertTrue(page.evaluate("sessionStorage.getItem('kestrel-tab-proof').startsWith('logout:')"))
        page.evaluate("sessionStorage.removeItem('kestrel-logout-pending')")
        page.reload()
        page.wait_for_selector("#retry-logout")
        page.click("#retry-logout")
        page.wait_for_selector("#account:enabled")
        self.assertIsNone(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"))
        page.reload()
        page.wait_for_selector("#account:enabled")
        self.assertEqual(self.calls["/api/logout"], 2)
        self.assertTrue(any(r.url.endswith("/events") for r in requests))
        for request in requests:
            url = urlsplit(request.url)
            self.assertNotIn(proof, request.url)
            protected = url.path.startswith("/api/") and url.path != "/api/login"
            self.assertEqual(request.headers.get("x-kestrel-session"),
                             proof if protected and url.port is None else None)

    def test_first_access_failure_keeps_the_proof_without_showing_the_wall(self):
        page = self.login_page()
        proof = "19" * 32
        requests = []
        page.on("request", requests.append)
        page.route("**/api/login", lambda r: r.fulfill(status=204, headers={"X-Kestrel-Session": proof}))
        page.route("**/api/cameras", lambda r: r.fulfill(status=503), times=1)
        page.fill("#account", "sample")
        page.fill("#key", "fixture")
        page.click("#login button.primary")
        page.wait_for_selector("#retry-session")
        self.assertFalse(page.is_visible("#app"))
        self.assertFalse(page.input_value("#key"))
        self.assertFalse(any(r.url.endswith("preview.jpg") for r in requests))
        with page.expect_request("**/api/cameras") as retry:
            page.click("#retry-session")
        self.assertEqual(retry.value.headers["x-kestrel-session"], proof)
        page.wait_for_selector(".tile.ready")
        page.route("**/api/cameras", lambda r: r.abort("connectionfailed"), times=1)
        page.reload()
        page.wait_for_selector("#retry-session")
        self.assertEqual(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"), proof)
        self.assertFalse(page.is_visible("#app"))
        page.route("**/api/cameras", lambda r: r.fulfill(status=401), times=1)
        page.click("#retry-session")
        page.wait_for_selector("#account:enabled")
        self.assertIsNone(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"))
        self.assertFalse(page.is_visible("#retry-session"))
        self.assertEqual(sum(r.url.endswith("/api/login") for r in requests), 1)

    def test_invalid_session_proof_cannot_open_the_wall(self):
        page = self.login_page()
        before = self.calls["/api/cameras"]
        for status, value in [(204, ""), (204, "a"*63), (204, "x"*64), (401, "b"*64)]:
            page.route("**/api/login", lambda r: r.fulfill(
                status=status, headers={"X-Kestrel-Session": value}), times=1)
            page.fill("#account", "sample")
            page.fill("#key", "fixture")
            page.click("#login button.primary")
            page.wait_for_selector("#account:enabled")
            self.assertFalse(page.is_visible("#app"))
            self.assertIsNone(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"))
        self.assertEqual(before, self.calls["/api/cameras"])

    def test_duplicate_tab_honors_sign_out_from_the_retry_screen(self):
        page = self.login_page()
        page.context.route("**/*", self.route)
        proof = "16" * 32
        page.route("**/api/login", lambda r: r.fulfill(status=204, headers={"X-Kestrel-Session": proof}))
        page.fill("#account", "sample")
        page.fill("#key", "fixture")
        page.click("#login button.primary")
        page.wait_for_selector(".tile.ready")
        with page.expect_popup() as opened:
            page.evaluate("void window.open('/')")
        sibling = opened.value
        sibling.set_default_timeout(4000)
        sibling.on("pageerror", self.errors.append)
        sibling.wait_for_selector(".tile.ready")
        page.route("**/api/cameras", lambda r: r.fulfill(status=503), times=1)
        page.reload()
        page.set_viewport_size(dict(width=320, height=480))
        page.wait_for_selector("#retry-session")
        self.assertTrue(page.evaluate("""() => {
            const retry = document.querySelector('#retry-session').getBoundingClientRect();
            const out = document.querySelector('#session-logout').getBoundingClientRect();
            return retry.width > 80 && retry.right <= out.left &&
                   out.right <= innerWidth && out.bottom <= innerHeight;
        }"""))
        pending = []
        page.route("**/api/logout", pending.append)
        with page.expect_request("**/api/logout") as request:
            page.click("#session-logout")
        self.assertEqual(request.value.headers["x-kestrel-session"], proof)
        sibling.wait_for_selector("#retry-logout")
        self.assertFalse(sibling.is_visible("#app"))
        pending.pop().fulfill(status=204)
        for tab in [page, sibling]:
            tab.wait_for_selector("#account:enabled")
            self.assertIsNone(tab.evaluate("sessionStorage.getItem('kestrel-tab-proof')"))
            self.assertIsNone(tab.evaluate("sessionStorage.getItem('kestrel-tab-login')"))

    def test_session_proof_in_memory_when_storage_disabled(self):
        page = self.login_page(block_storage=True)
        proof = "9" * 64
        page.route("**/api/login", lambda r: r.fulfill(status=204, headers={"X-Kestrel-Session": proof}))
        page.fill("#account", "sample")
        page.fill("#key", "fixture")
        with page.expect_request("**/api/cameras") as cameras:
            page.click("#login button.primary")
        self.assertEqual(cameras.value.headers["x-kestrel-session"], proof)
        page.wait_for_selector(".tile.ready")
        page.reload()
        page.wait_for_selector("#account:enabled")
        self.assertFalse(page.is_visible("#app"))

    def test_mismatched_session_proof_cannot_confirm_logout(self):
        page = self.login_page()
        proof = "d" * 64
        page.route("**/api/login", lambda r: r.fulfill(status=204, headers={"X-Kestrel-Session": proof}))
        page.route("**/api/logout", lambda r: r.fulfill(status=401), times=1)
        page.fill("#account", "sample")
        page.fill("#key", "fixture")
        page.click("#login button.primary")
        page.click("#logout")
        page.wait_for_selector("#account:enabled")
        self.assertIn("not confirmed", page.inner_text("#login-message"))
        self.assertTrue(page.is_visible("#retry-logout"))
        self.assertEqual(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"), "logout:" + proof)
        page.reload()
        page.wait_for_selector("#retry-logout")
        self.assertFalse(page.is_visible("#app"))
        page.route("**/api/logout", lambda r: r.fulfill(status=204))
        with page.expect_request("**/api/logout") as request:
            page.click("#retry-logout")
        self.assertEqual(request.value.headers["x-kestrel-session"], proof)
        page.wait_for_selector("#account:enabled")
        self.assertIsNone(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"))

    def test_rejected_logout_can_be_forgotten_in_this_tab_only(self):
        page = self.login_page()
        page.route("**/api/login", lambda r: r.fulfill(status=204, headers={"X-Kestrel-Session": "d" * 64}))
        page.fill("#account", "sample")
        page.fill("#key", "fixture")
        page.click("#login button.primary")
        page.route("**/api/logout", lambda r: r.fulfill(status=401))
        page.evaluate("""() => {
            window.signals = [];
            const send = BroadcastChannel.prototype.postMessage;
            BroadcastChannel.prototype.postMessage = function(message) {
                if (this.name === "kestrel-session") signals.push(message);
                return send.call(this, message);
            };
        }""")
        page.click("#logout")
        page.click("#dismiss-logout")
        self.assertIn("not confirmed", page.inner_text("#login-message"))
        self.assertFalse(page.is_visible("#retry-logout"))
        self.assertFalse(page.is_visible("#app"))
        for key in ("kestrel-tab-proof", "kestrel-logout-pending"):
            self.assertIsNone(page.evaluate("k => sessionStorage.getItem(k)", key))
        self.assertTrue(page.evaluate("signals.some(s => s.startsWith('lock:'))"))
        self.assertFalse(page.evaluate("signals.some(s => s.startsWith('retired:'))"))
        page.reload()
        page.wait_for_selector("#account:enabled")
        self.assertFalse(page.is_visible("#app"))

    def test_unpaired_tab_cannot_clear_another_tabs_failed_logout(self):
        page = self.login_page()
        sibling = page.context.new_page()
        sibling.set_default_timeout(4000)
        sibling.route("**/*", self.route)
        sibling.goto("http://kestrel.invalid/")
        sibling.wait_for_selector("#account:enabled")
        proof = "b" * 64
        page.route("**/api/login", lambda r: r.fulfill(status=204, headers={"X-Kestrel-Session": proof}))
        page.fill("#account", "sample")
        page.fill("#key", "fixture")
        page.click("#login button.primary")
        page.click("#logout")
        page.wait_for_selector("#retry-logout")
        sibling.wait_for_selector("#login-message:text('original tab')")
        self.assertFalse(sibling.is_visible("#retry-logout"))
        self.assertEqual(self.calls["/api/logout"], 1)
        self.assertEqual(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"), "logout:" + proof)
        page.click("#retry-logout")
        page.wait_for_selector("#account:enabled")
        self.assertEqual(self.calls["/api/logout"], 2)

    def test_delayed_sign_out_cannot_clear_a_new_session(self):
        page = self.login_page()
        page.route("**/api/login", lambda r: r.fulfill(status=204, headers={"X-Kestrel-Session": "a"*64}))
        page.fill("#account", "sample")
        page.fill("#key", "fixture")
        page.click("#login button.primary")
        pending = []
        page.route("**/api/logout", pending.append)
        with page.expect_request("**/api/logout"):
            page.click("#logout")
        sibling = page.context.new_page()
        sibling.set_default_timeout(4000)
        sibling.route("**/*", self.route)
        sibling.goto("http://kestrel.invalid/")
        sibling.route("**/api/login", lambda r: r.fulfill(status=204, headers={"X-Kestrel-Session": "c"*64}))
        sibling.fill("#account", "sample")
        sibling.fill("#key", "fixture")
        sibling.click("#login button.primary")
        sibling.wait_for_selector(".tile.ready")
        page.wait_for_selector("#login-message:text('not confirmed')")
        with page.expect_response("**/api/logout"):
            pending.pop().fulfill(status=204)
        with sibling.expect_request("**/events"):
            sibling.click("#events-tab")
        self.assertEqual(sibling.evaluate("sessionStorage.getItem('kestrel-tab-proof')"), "c"*64)

    def test_delayed_sign_out_lock_cannot_retire_a_new_session(self):
        page = self.page
        page.evaluate("""() => {
            window.observer = new BroadcastChannel("kestrel-session");
            observer.onmessage = e => { if (e.data.startsWith("lock:")) window.oldLock = e.data; };
        }""")
        page.route("**/api/logout", lambda r: r.fulfill(status=204))
        page.click("#logout")
        page.wait_for_function("() => window.oldLock")
        old = page.evaluate("oldLock")
        proof = "c" * 64
        page.route("**/api/login", lambda r: r.fulfill(status=204, headers={"X-Kestrel-Session": proof}))
        page.fill("#account", "second")
        page.fill("#key", "fixture")
        page.click("#login button.primary")
        page.wait_for_selector(".tile.ready")
        page.reload()
        page.wait_for_selector(".tile.ready")
        page.evaluate("""old => {
            window.observer = new BroadcastChannel("kestrel-session");
            observer.onmessage = e => { if (e.data === "delivered") window.delivered = true; };
            const sender = new BroadcastChannel("kestrel-session");
            sender.postMessage(old);
            sender.postMessage("lock:" + "d".repeat(32));
            sender.postMessage("lock");
            sender.postMessage("delivered");
            sender.close();
        }""", old)
        page.wait_for_function("() => window.delivered")
        self.assertEqual(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"), proof)
        self.assertFalse(page.is_visible("#retry-logout"))
        self.assertTrue(page.is_visible(".tile.ready:first-child"))

    def test_old_retirement_acknowledgment_cannot_clear_a_new_sign_out(self):
        page = self.page
        page.evaluate("""() => {
            window.signals = [];
            window.observer = new BroadcastChannel("kestrel-session");
            observer.onmessage = e => signals.push(e.data);
        }""")
        page.route("**/api/logout", lambda r: r.fulfill(status=204))
        page.click("#logout")
        page.wait_for_function("() => signals.length === 2")
        old = page.evaluate("signals[1]")
        proof = "c" * 64
        page.route("**/api/login", lambda r: r.fulfill(status=204, headers={"X-Kestrel-Session": proof}))
        page.fill("#account", "second")
        page.fill("#key", "fixture")
        page.click("#login button.primary")
        pending = []
        page.route("**/api/logout", pending.append, times=1)
        with page.expect_request("**/api/logout"):
            page.click("#logout")
        # Replay the old acknowledgment, then fail the actual request.
        page.evaluate("""old => {
            const sender = new BroadcastChannel("kestrel-session");
            sender.postMessage(old);
            sender.postMessage("retired");
            sender.postMessage("delivered");
            sender.close();
        }""", old)
        page.wait_for_function("() => signals.includes('delivered')")
        self.assertEqual(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"), "logout:" + proof)
        pending.pop().abort("connectionfailed")
        page.wait_for_selector("#retry-logout")
        page.reload()
        with page.expect_request("**/api/logout") as retry:
            page.click("#retry-logout")
        self.assertEqual(retry.value.headers["x-kestrel-session"], proof)
        page.wait_for_selector("#account:enabled")
        self.assertIsNone(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"))

    def test_delayed_login_reset_covers_then_rechecks_the_current_proof(self):
        page = self.page
        for fallback in [False, True]:
            if fallback:
                page.context.add_init_script("window.BroadcastChannel = undefined")
                page.reload()
            page.wait_for_selector(".tile.ready")
            proof = page.evaluate("sessionStorage.getItem('kestrel-tab-proof')")
            wait = []
            page.route("**/api/cameras", wait.append)
            reset = """() => {
                if (window.BroadcastChannel) {
                    const sender = new BroadcastChannel('kestrel-session');
                    sender.postMessage('reset');
                    sender.close();
                } else dispatchEvent(new StorageEvent('storage', {key:'kestrel-session', newValue:'reset'}));
            }"""
            with page.expect_request("**/api/cameras", timeout=2500) as refreshed:
                page.evaluate(reset)
            page.wait_for_selector("#access-status")
            self.assertEqual(refreshed.value.headers["x-kestrel-session"], proof)
            wait.pop().fallback()
            page.wait_for_selector("#access-status", state="hidden")
            self.assertTrue(page.is_visible("#app"))
            self.assertEqual(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"), proof)
            with page.expect_request("**/api/cameras"):
                page.evaluate(reset)
            page.wait_for_selector("#access-status")
            wait.pop().fulfill(status=401)
            page.wait_for_selector("#credentials")
            self.assertFalse(page.is_visible("#app"))
            self.assertIsNone(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"))
            page.unroute("**/api/cameras")

    def test_delayed_login_reset_replaces_a_pending_initial_check(self):
        page = self.page
        page.wait_for_selector(".tile.ready")
        pending = []
        page.route("**/api/cameras", pending.append)
        with page.expect_request("**/api/cameras"):
            page.reload()
        with page.expect_request("**/api/cameras"):
            page.evaluate("new BroadcastChannel('kestrel-session').postMessage('reset')")
        self.assertFalse(page.is_visible("#app"))
        pending[1].fulfill(status=401)
        page.wait_for_selector("#credentials")
        # A late success for the previous cookie must not reopen the wall.
        with page.expect_event("requestfinished", predicate=lambda req: req.url.endswith("/api/cameras")):
            pending[0].fallback()
        page.evaluate("new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))")
        self.assertFalse(page.is_visible("#app"))
        self.assertEqual(page.locator(".tile").count(), 0)
        self.assertIsNone(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"))

    def test_stale_login_reset_cannot_cancel_a_pending_sign_out(self):
        page = self.page
        pending = []
        page.route("**/api/logout", pending.append)

        def replay_reset():
            # A prior login notification can arrive after this tab has
            # started retiring a newer session. Wait for actual delivery.
            page.evaluate("""() => new Promise(resolve => {
                const name = "kestrel-session";
                if (!window.BroadcastChannel) {
                    dispatchEvent(new StorageEvent("storage", {key: name, newValue: "reset"}));
                    return resolve();
                }
                const observer = new BroadcastChannel(name);
                observer.onmessage = e => {
                    if (e.data === "delivered") { observer.close(); resolve(); }
                };
                const sender = new BroadcastChannel(name);
                sender.postMessage("reset");
                sender.postMessage("delivered");
                sender.close();
            })""")
            self.assertFalse(page.is_visible("#app"))
            self.assertFalse(page.is_visible("#credentials"))
            self.assertEqual(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"), "logout:" + proof)
            self.assertEqual(page.evaluate("sessionStorage.getItem('kestrel-logout-pending')"), attempt)

        for fallback in [False, True]:
            if fallback:
                page.add_init_script("window.BroadcastChannel = undefined")
                page.reload()
                page.wait_for_selector(".tile.ready")
            before = self.calls["/api/cameras"]
            with page.expect_request("**/api/logout") as logout:
                page.click("#logout")
            proof = logout.value.headers["x-kestrel-session"]
            attempt = page.evaluate("sessionStorage.getItem('kestrel-logout-pending')")
            self.assertTrue(attempt)
            replay_reset()
            self.assertFalse(page.is_visible("#retry-logout"))
            pending.pop().abort("connectionfailed")
            page.wait_for_selector("#retry-logout")
            replay_reset()
            self.assertTrue(page.is_visible("#retry-logout"))
            page.reload()
            with page.expect_request("**/api/logout") as retry:
                page.click("#retry-logout")
            self.assertEqual(retry.value.headers["x-kestrel-session"], proof)
            replay_reset()
            pending.pop().fulfill(status=204)
            page.wait_for_selector("#account:enabled")
            self.assertIsNone(page.evaluate("sessionStorage.getItem('kestrel-tab-proof')"))
            self.assertIsNone(page.evaluate("sessionStorage.getItem('kestrel-logout-pending')"))
            self.assertEqual(self.calls["/api/cameras"], before)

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

    def test_sibling_account_change_unloads_playback_and_drops_pending_requests(self):
        self.video = synthetic_clip()
        self.events = [dict(id=None, start=0, end=8, duration=8, clips=[dict(id="test", start=0, end=8)])]
        page = self.page
        for fallback in [False, True]:
            if fallback:
                page.context.add_init_script("window.BroadcastChannel = undefined")
                page.reload()
            self.calls["/api/logout"] = 0
            page.evaluate("""() => {
                window.signals = [];
                if (window.BroadcastChannel) {
                    window.observer = new BroadcastChannel("kestrel-session");
                    observer.onmessage = e => signals.push(e.data);
                } else {
                    window.addEventListener("storage", e => {
                        if (e.key === "kestrel-session" && e.newValue) signals.push(e.newValue);
                    });
                }
            }""")
            page.click("#events-tab")
            page.click("#jump")
            page.click("#jump-go")
            page.wait_for_selector("#inspect-in:enabled")
            self.assertTrue(page.inner_text("#event-target"))
            pending = []
            sibling = page.context.new_page()
            sibling.set_default_timeout(4000)
            sibling.on("pageerror", self.errors.append)
            sibling.goto("http://kestrel.invalid/")
            page.route("**/0/events", pending.append)
            with page.expect_request("**/0/events"):
                page.click("#refresh")
            sibling.click("#logout")  # First attempt fails.
            page.wait_for_selector("#retry-logout")
            self.assertFalse(page.is_visible("#app"))
            self.assertFalse(page.locator("video").evaluate("v => v.src || v.videoWidth"))
            self.assertIsNone(page.get_attribute("#download-clip", "href"))
            self.assertEqual(page.text_content("#event-target"), "")
            pending[0].fulfill(json={"events": self.events})
            page.unroute("**/0/events")
            sibling.click("#retry-logout")
            page.wait_for_selector("#credentials")
            self.assertEqual(page.locator(".event").count(), 0)
            page.fill("#account", "first")
            page.fill("#key", "old")
            delayed = []
            page.route("**/api/login", delayed.append)
            with page.expect_request("**/api/login"):
                page.click("#login button.primary")
            sibling.route("**/api/login", lambda r: r.fulfill(
                status=204, headers={"X-Kestrel-Session": "b" * 64}))
            sibling.fill("#account", "second")
            sibling.fill("#key", "new")
            sibling.click("#login button.primary")
            page.wait_for_function("() => signals.length >= 3 && !document.querySelector('#account').value")
            lock, retired, reset = page.evaluate("signals")
            self.assertRegex(lock, r"^lock:[0-9a-f]{32}:3{32}$")
            self.assertEqual(retired, "retired:" + lock.split(":")[1])
            self.assertEqual(reset, "reset")
            self.assertEqual(page.input_value("#account"), "")
            self.assertEqual(page.input_value("#key"), "")
            self.assertFalse(page.is_visible("#app"))
            # A late successful login can change the cookie even after the
            # page has been cleared. Neither tab should retain another wall.
            sibling.wait_for_selector(".tile.ready")
            # Emulate the server refusing the old proof after cookie replacement.
            sibling.route("**/api/cameras", lambda r: r.fulfill(status=401), times=1)
            delayed[0].fulfill(status=204, headers={"X-Kestrel-Session": "d" * 64})
            sibling.wait_for_selector("#credentials")
            self.assertEqual(sibling.locator(".tile").count(), 0)
            self.assertFalse(page.is_visible("#app"))
            for tab in [page, sibling]:
                self.assertIsNone(tab.evaluate("sessionStorage.getItem('kestrel-tab-proof')"))
            page.unroute("**/api/login")
            self.assertIsNone(page.evaluate("localStorage.getItem('kestrel-session')"))
            sibling.close()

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

    def patterned_wall(self):
        # The red and green components encode the source position, so the
        # tests measure the displayed crop without reading gesture state.
        image = self.page.evaluate("""() => {
            const canvas = document.createElement("canvas"), ctx = canvas.getContext("2d");
            const data = ctx.createImageData(300, 150);
            for (let i = 0; i < 45000; i++)
                data.data.set([i % 300 * .85, Math.floor(i / 300) * 1.7, 32, 255], i * 4);
            ctx.putImageData(data, 0, 0);
            return canvas.toDataURL("image/jpeg", 1);
        }""")
        self.preview = base64.b64decode(image.split(",")[1])
        self.page.reload()
        canvas = self.page.locator(".tile.ready:first-child canvas")
        canvas.wait_for()
        return canvas

    def assert_crop_center(self, canvas, x, y):
        red, green = canvas.evaluate("""c =>
            Array.from(c.getContext('2d').getImageData(150, 75, 1, 1).data.slice(0, 2))""")
        self.assertAlmostEqual(red, x * 255, delta=4)
        self.assertAlmostEqual(green, y * 255, delta=4)

    def test_keyboard_full_screen_pan_and_first_zone_without_a_pointer(self):
        page = self.page
        self.zones = []
        self.cameras[0]["zones"] = True
        page.set_viewport_size(dict(width=320, height=568))
        canvas = self.patterned_wall()
        page.press(".tile.ready:first-child", "Enter")
        page.keyboard.press("+")
        page.keyboard.press("Shift+ArrowRight")
        self.assert_crop_center(canvas, .6, .5)
        page.press("#fullscreen", "Enter")
        page.wait_for_selector('#app:fullscreen #fullscreen[aria-keyshortcuts="Escape"]')
        self.assertEqual(page.inner_text("#fullscreen"), "Exit")
        self.assertIsNone(page.get_attribute("#back", "aria-keyshortcuts"))
        page.keyboard.press("Escape")
        page.wait_for_selector('#app:not(:fullscreen) #back[aria-keyshortcuts="Escape"]')
        page.set_viewport_size(dict(width=960, height=540))
        page.press("#edit", "Enter")
        page.wait_for_selector("#include:enabled")
        self.assertTrue(page.is_visible(".tile:focus"))

        def resized(request):
            if not request.url.endswith("/zone-test"):
                return False
            zones = request.post_data_json["zones"]
            return len(zones) == 1 and zones[0]["h"] > .25

        with page.expect_request(resized) as probe:
            page.keyboard.press("Enter")
            page.keyboard.press("ArrowRight")
            page.keyboard.press("Shift+ArrowDown")
        zone, = probe.value.post_data_json["zones"]
        self.assertAlmostEqual(zone["x"], .375 + 1 / 160)
        self.assertAlmostEqual(zone["h"], .25 + 1 / 90)
        self.assertFalse(zone["exclude"])
        page.keyboard.press("Escape")  # Finish the rectangle.
        self.assertTrue(page.is_visible("#editor"))
        page.keyboard.press("Escape")  # Cancel the draft.
        self.assertTrue(page.is_visible("#edit:focus"))
        self.assertFalse(self.saved_zones)
        self.assert_crop_center(canvas, .6, .5)
        page.press("#fullscreen", "Enter")
        page.wait_for_selector("#app:fullscreen")
        self.assertEqual(page.inner_text("#fullscreen"), "Exit full screen")
        page.keyboard.press("e")
        page.wait_for_selector("#app:not(:fullscreen) #events-tab:focus")

    def test_dense_wall_keeps_names_and_status_visible_at_phone_and_zoomed_widths(self):
        self.cameras = [dict(self.cameras[0], id=str(i), name=f"Camera {i} " + "W" * 100)
                        for i in range(36)]
        self.zones = []
        page = self.page
        statuses = [dict(id=c["id"], state="retry", motion_ms=0, invalid_zones=False)
                    for c in self.cameras]
        page.route("**/api/activity", lambda route: route.fulfill(json=dict(cameras=statuses)))
        page.reload()
        page.click("#show-activity")
        page.wait_for_selector(".recorder-state.issue")
        for width, height in [(640, 360), (568, 320), (320, 568)]:
            page.set_viewport_size(dict(width=width, height=height))
            self.assertTrue(page.eval_on_selector_all(".badge", """badges => badges.every(b => {
                const status = b.querySelector(".recorder-state");
                return b.scrollWidth <= b.clientWidth && status.scrollWidth <= status.clientWidth &&
                    b.querySelector(".camera-name").clientWidth >= 55;
            })"""), width)

    def test_continuous_camera_is_not_a_motion_selection(self):
        page = self.page
        self.zones = []
        self.cameras = [self.cameras[0], dict(self.cameras[1], motion=False)]
        statuses = [dict(id="0", state="watching", motion_ms=0),
                    dict(id="1", state="recording", motion_ms=0)]
        page.route("**/api/activity", lambda r: r.fulfill(json=dict(cameras=statuses)))
        page.reload()
        page.click("#show-activity")
        page.locator('#motion-count:text-is("Waiting for motion")').wait_for()
        page.click("#activity-options")
        self.assertEqual(page.locator("#activity-list input:visible").count(), 1)
        page.uncheck("#activity-list input:visible")
        page.click("#close-activity")
        self.assertEqual(page.inner_text("#motion-count"), "No cameras selected")

    def test_motion_bar_opens_allowed_live_feeds_and_drops_revoked_access(self):
        page = self.page
        self.zones = []
        self.cameras[2]["live"] = False
        statuses = [dict(id=str(i), state="watching", motion_ms=7900)
                    for i in (0, 1, 2, 15, 99)]
        page.route("**/api/activity", lambda r: r.fulfill(json=dict(cameras=statuses)))
        page.clock.install()
        page.set_viewport_size(dict(width=320, height=568))
        page.reload()
        # With wide digits the 8/8 and 10/10 captions wrap differently.
        # The footer must not resize the wall and restart the fifth row.
        page.route("**/wide-digits.css", lambda r: r.fulfill(
            content_type="text/css", body="#overview-health { font-family: monospace; }"))
        page.add_style_tag(url="/wide-digits.css")
        self.assertEqual(page.locator("#overview-health").evaluate(
            "node => getComputedStyle(node).fontFamily"), "monospace")
        page.wait_for_selector("#health.ready")
        self.assertFalse(page.is_visible("#motion-bar"))
        page.click("#show-activity")
        page.wait_for_selector("#motion-links button:nth-child(3)")
        links = page.locator("#motion-links button")
        # Ignore ungranted and events-only IDs, even in a malformed response.
        self.assertEqual(links.all_text_contents(), ["Camera 0", "Camera 1", "Camera 15"])
        self.assertTrue(page.eval_on_selector_all("#motion-bar, #overview", """boxes =>
            boxes.every(b => b.scrollWidth <= b.clientWidth)"""))
        page.click("#activity-options")
        page.uncheck("#activity-list label:first-child input")
        page.click("#close-activity")
        self.assertEqual(links.all_text_contents(), ["Camera 1", "Camera 15"])
        links.last.click()
        self.assertEqual(page.inner_text(".tile:visible .camera-name"), "Camera 15")
        self.assertTrue(page.is_visible("#motion-options"))
        self.assertTrue(page.locator("#focus-events").evaluate("e => e.hidden"))
        self.assertEqual(self.calls["/api/cameras/15/events"], 0)
        page.click("#motion-options")
        page.uncheck("#show-motion-bar")
        page.click("#close-activity")
        self.assertFalse(page.is_visible("#motion-bar"))
        self.assertEqual(links.count(), 0)
        page.click("#back")
        page.click("#activity-options")
        page.check("#show-motion-bar")
        page.click("#close-activity")
        self.assertEqual(links.count(), 2)
        page.route("**/api/activity", lambda r: r.fulfill(status=401))
        page.clock.fast_forward(2200)
        page.wait_for_selector("#account:enabled")
        self.assertEqual(links.count(), 0)
        self.assertEqual(page.text_content("#activity-list"), "")
        self.assertFalse(page.is_visible("#motion-bar"))

    def test_motion_sound_requires_opt_in_a_new_burst_and_a_visible_wall(self):
        page = self.page
        self.zones = []
        self.cameras = self.cameras[:2]
        statuses = [dict(id=str(i), state="watching", motion_ms=0) for i in range(2)]
        page.route("**/api/activity", lambda r: r.fulfill(json=dict(cameras=statuses)))
        page.add_init_script("""{
            window.rings = 0;
            window.AudioContext = class {
                state = "running"; currentTime = 0;
                async resume() {}
                async close() { this.state = "closed"; }
                createOscillator() {
                    return {frequency:{}, connect(){}, start(){window.rings++}, stop(){}};
                }
                createGain() {
                    return {connect(){}, gain:{setValueAtTime(){}, linearRampToValueAtTime(){},
                                             exponentialRampToValueAtTime(){}}};
                }
            };
        }""")
        page.clock.install()
        page.reload()
        page.click("#show-activity")
        page.locator('#motion-count:text-is("Waiting for motion")').wait_for()

        def update(active, ms=2200):
            for index, status in enumerate(statuses):
                status["motion_ms"] = 7600 if index in active else 0
            with page.expect_response("**/api/activity"):
                page.clock.fast_forward(ms)
            page.wait_for_function("n => document.querySelectorAll('#motion-links button').length === n",
                                   arg=len(active))

        update([0])
        self.assertEqual(page.evaluate("rings"), 0)
        page.click("#chime")
        page.wait_for_selector('#chime[aria-pressed="true"]')
        self.assertEqual(page.evaluate("rings"), 0)
        update([0, 1])
        self.assertEqual(page.evaluate("rings"), 1)
        update([])
        update([1])
        self.assertEqual(page.evaluate("rings"), 1)
        update([], 10000)
        update([0, 1])
        self.assertEqual(page.evaluate("rings"), 2)
        page.evaluate("window.dispatchEvent(new PageTransitionEvent('pagehide', {persisted:true}))")
        self.assertEqual(page.locator("#motion-links button").count(), 0)
        self.assertEqual(page.get_attribute("#chime", "aria-pressed"), "false")
        page.evaluate("window.dispatchEvent(new PageTransitionEvent('pageshow', {persisted:true}))")
        page.wait_for_selector("#motion-links button")
        self.assertEqual(page.evaluate("rings"), 2)

    def test_motion_links_expire_even_while_the_recorder_is_slow(self):
        self.zones = []
        page = self.page
        page.clock.install()
        page.reload()
        held = []
        page.route("**/api/activity", held.append)
        with page.expect_request("**/api/activity"):
            page.click("#show-activity")
        page.clock.fast_forward(1300)
        held.pop().fulfill(json=dict(cameras=[
            dict(id="0", state="watching", motion_ms=1000),
            dict(id="1", state="watching", motion_ms=4900),
        ]))
        page.wait_for_selector("#motion-links button")
        self.assertEqual(page.inner_text("#motion-links"), "Camera 1")
        with page.expect_request("**/api/activity"):
            page.clock.fast_forward(2200)
        page.clock.fast_forward(1700)
        self.assertEqual(page.locator("#motion-links button").count(), 0)
        page.click("#show-activity")
        held.pop().fulfill(json=dict(cameras=[dict(id="0", state="watching", motion_ms=8000)]))
        self.assertFalse(page.is_visible("#motion-bar"))
        self.assertEqual(page.locator("#motion-links button").count(), 0)

    def test_data_saver_slows_previews_preserving_detail_for_zoom_and_zones(self):
        page = self.page
        self.cameras = [dict(self.cameras[0], zones=True)]
        self.zones = []
        page.clock.install()
        page.reload()
        path = "/api/cameras/0/preview.jpg"
        page.wait_for_selector(".tile.ready")

        def request(action, compact):
            with page.expect_request(lambda r: r.url.endswith(path) and
                                     (r.headers.get("x-kestrel-preview") == "tile") == compact):
                action()

        request(lambda: page.click("#data-saver"), True)
        page.wait_for_function("() => !tiles[0].request")
        count = self.calls[path]
        page.clock.fast_forward(1600)
        self.assertEqual(self.calls[path], count)
        request(lambda: page.clock.fast_forward(1600), True)
        request(lambda: page.click(".tile"), True)
        request(lambda: page.click("#zoom-in"), False)
        request(lambda: page.click("#zoom-reset"), True)
        request(lambda: page.click("#edit"), False)
        page.wait_for_selector("#include:enabled")
        request(lambda: page.click("#cancel"), True)
        page.click("#back")
        self.assertEqual(page.get_attribute("#data-saver", "aria-pressed"), "true")
        page.reload()
        page.wait_for_selector("#health.ready")
        self.assertEqual(page.get_attribute("#data-saver", "aria-pressed"), "false")

    def test_zone_draft_waits_for_decoded_full_picture_after_data_saver(self):
        page = self.page
        self.cameras = [dict(self.cameras[0], zones=True)]
        self.zones = []
        page.reload()
        page.wait_for_selector(".tile.ready")
        page.click("#data-saver")
        page.click(".tile.ready")
        page.wait_for_function('() => tiles[0].mode === "compact-focus" && !tiles[0].request')
        pending = []
        page.route("**/0/preview.jpg", pending.append)
        with page.expect_request(lambda r: r.url.endswith("/0/preview.jpg") and
                                 "x-kestrel-preview" not in r.headers):
            page.click("#edit")
        page.wait_for_function("() => editor?.ready")
        self.assertTrue(page.is_disabled("#include"))
        self.assertTrue(page.is_disabled("#save"))
        page.focus(".tile")
        page.keyboard.press("Enter")
        box = page.locator(".tile canvas").bounding_box()
        page.mouse.move(box["x"] + box["width"] / 2, box["y"] + box["height"] / 2)
        page.mouse.down()
        self.assertTrue(page.evaluate("!editor.drag && editor.zones.length === 0"))
        page.mouse.up()

        # Only the decoded full-size frame may enable the tools.
        image = page.evaluate("""() => {
            const canvas = document.createElement("canvas");
            canvas.width = 600;
            canvas.height = 300;
            return canvas.toDataURL("image/jpeg");
        }""")
        pending.pop().fulfill(content_type="image/jpeg", body=base64.b64decode(image.split(",")[1]))
        page.wait_for_selector("#include:enabled")
        self.assertEqual(page.evaluate("focusTile.canvas.width"), 600)
        page.focus(".tile")
        page.keyboard.press("Enter")
        self.assertEqual(page.evaluate("editor.zones.length"), 1)
        self.assertTrue(page.is_enabled("#save"))

    def test_live_pan_captures_outside_the_tile_without_reopening_or_fetching(self):
        page = self.page
        page.set_viewport_size(dict(width=1280, height=800))
        canvas = self.patterned_wall()
        canvas.hover()
        pending = []
        page.route("**/0/preview.jpg", pending.append)
        with page.expect_request("**/0/preview.jpg"):
            page.mouse.wheel(0, -90)
        page.wait_for_selector(".tile.magnified")
        box = canvas.bounding_box()
        cx, cy = box["x"] + box["width"] / 2, box["y"] + box["height"] / 2
        page.mouse.down()
        page.mouse.move(cx + box["width"], cy, steps=4)
        self.assert_crop_center(canvas, .4, .5)
        # Reversing at the edge responds even before re-entering the tile.
        page.mouse.move(cx + .95 * box["width"], cy)
        page.mouse.up()
        self.assert_crop_center(canvas, .44, .5)
        self.assertFalse(page.is_visible("#focus-bar"))
        self.assertEqual(len(pending), 1)
        pending.pop().fulfill(content_type="image/jpeg", body=self.preview)
        page.unroute("**/0/preview.jpg")
        page.locator(".tile:first-child").press("Enter")
        page.wait_for_selector("#focus-bar")
        self.assert_crop_center(canvas, .44, .5)
        box = canvas.bounding_box()
        canvas.hover()
        page.mouse.down()
        page.mouse.move(box["x"] + .3 * box["width"], box["y"] + .7 * box["height"])
        page.mouse.up()
        self.assert_crop_center(canvas, .6, .4)
        self.assertTrue(page.is_visible("#focus-bar"))
        page.keyboard.press("0")
        self.assert_crop_center(canvas, .5, .5)
        canvas.click()
        self.assertFalse(page.is_visible("#focus-bar"))

    def test_live_touch_swipe_pinch_cancel_rotate_and_browser_zoom(self):
        page = self.page
        cdp = page.context.new_cdp_session(page)
        cdp.send("Emulation.setTouchEmulationEnabled", dict(enabled=True, maxTouchPoints=5))

        def rotate(w, h):
            cdp.send("Emulation.setDeviceMetricsOverride", dict(
                width=w, height=h, mobile=True, deviceScaleFactor=1))
            page.wait_for_function("w => window.innerWidth === w", arg=w)

        def touch(kind, *points):
            cdp.send("Input.dispatchTouchEvent", dict(type="touch" + kind,
                touchPoints=[dict(x=x, y=y, id=i) for i, (x, y) in enumerate(points)]))

        rotate(390, 680)
        canvas = self.patterned_wall()

        def picture(kind, *points):
            box = canvas.bounding_box()
            touch(kind, *((box["x"] + box["width"] * x, box["y"] + box["height"] * y)
                          for x, y in points))

        touch("Start", (95, 400))
        touch("Move", (95, 350))
        page.wait_for_selector("#wall-up:enabled")
        touch("Cancel")
        page.evaluate("document.getElementById('wall').scrollTop = 0")
        page.wait_for_selector("#wall-up:disabled")
        canvas.wait_for()
        picture("Start", (.5, .5))
        touch("End")
        page.wait_for_selector("#focus-bar")
        # Plant one finger and move the other. The original midpoint
        # should stay under the new midpoint and the next tap should work.
        picture("Start", (.25, .5), (.5, .5))
        picture("Move", (.25, .5), (.75, .5))
        touch("End")
        self.assertEqual(page.inner_text("#zoom-reset"), "2×")
        self.assertEqual(page.evaluate("visualViewport.scale"), 1)
        self.assert_crop_center(canvas, .375, .5)
        picture("Start", (.5, .5))
        touch("End")
        page.wait_for_selector("#wall:not(.focused)")
        picture("Start", (.5, .5))
        touch("End")
        page.wait_for_selector("#focus-bar")
        picture("Start", (.5, .5))
        picture("Move", (.7, .3))
        touch("Cancel")
        self.assert_crop_center(canvas, .275, .6)
        picture("Start", (.5, .5))
        rotate(844, 390)
        picture("Move", (.3, .5))
        touch("End")
        self.assert_crop_center(canvas, .275, .6)
        rotate(390, 680)
        # The bars above and below a landscape camera still allow the
        # browser's own pinch-to-zoom accessibility gesture.
        touch("Start", (145, 150), (245, 150))
        touch("Move", (115, 150), (275, 150))
        touch("Move", (85, 150), (305, 150))
        touch("End")
        page.wait_for_function("() => visualViewport.scale > 1.1")
        self.assertEqual(page.inner_text("#zoom-reset"), "2×")

    def test_only_visible_wall_tiles_poll_and_zoom_or_focus_requests_detail(self):
        page = self.page
        page.click("#events-tab")
        page.set_viewport_size(dict(width=390, height=480))
        self.calls.clear()
        requests = []
        page.on("request", lambda r: requests.append(r) if r.url.endswith("preview.jpg") else None)
        page.click("#live-tab")
        page.wait_for_selector("#health.ready")

        def visible():
            return page.evaluate("""() => {
                const wall = document.getElementById('wall').getBoundingClientRect();
                return Array.from(document.querySelectorAll('.tile')).flatMap((t, i) => {
                    const box = t.getBoundingClientRect();
                    return box.bottom > wall.top && box.top < wall.bottom ? [i] : [];
                });
            }""")

        first = visible()
        self.assertTrue(0 < len(first) < len(self.cameras))
        self.assertEqual({int(r.url.split("/")[-2]) for r in requests}, set(first))
        self.assertTrue(all(r.headers.get("x-kestrel-preview") == "tile" for r in requests))
        self.assertEqual(page.inner_text("#health"), f"{len(first)}/{len(first)} ready · 16 total")
        tile = page.locator(".tile:first-child")
        tile.hover()
        with page.expect_request(lambda r: r.url.endswith("/0/preview.jpg") and
                                 "x-kestrel-preview" not in r.headers):
            page.mouse.wheel(0, -90)
        page.wait_for_selector(".magnification:not(:empty)")
        with page.expect_request(lambda r: r.url.endswith("/0/preview.jpg") and
                                 r.headers.get("x-kestrel-preview") == "tile"):
            page.mouse.wheel(0, 90)
        with page.expect_request(lambda r: r.url.endswith("/0/preview.jpg") and
                                 "x-kestrel-preview" not in r.headers):
            tile.click()
        page.click("#back")
        page.wait_for_selector("#health.ready")
        page.evaluate('document.getElementById("wall").scrollTop = 1e5')
        page.wait_for_selector(".tile.ready:last-child")
        page.wait_for_selector("#health.ready")
        second = visible()
        self.assertNotIn(0, second)
        self.assertEqual(page.locator(".tile.ready").count(), len(second))
        self.assertEqual(tile.locator("canvas").evaluate(
            "c => c.getContext('2d').getImageData(0, 0, 1, 1).data[3]"), 0)
        page.set_viewport_size(dict(width=1366, height=768))
        page.wait_for_function("() => document.querySelectorAll('.tile.ready').length === 16")
        self.assertIn("16 of 16", page.inner_text("#health"))

    def test_unchanged_jpeg_does_not_decode_again_and_loss_forgets_validator(self):
        page = self.page
        self.cameras = [self.cameras[0]]
        page.set_viewport_size(dict(width=390, height=480))
        missing = False
        page.add_init_script("""{
            const create = window.createImageBitmap;
            window.decodes = 0;
            window.createImageBitmap = (...args) => { window.decodes++; return create(...args); };
        }""")

        def preview(route):
            tag = '"tile"' if route.request.headers.get("x-kestrel-preview") == "tile" else '"full"'
            if missing:
                route.fulfill(status=204)
            elif route.request.headers.get("if-none-match") == tag:
                route.fulfill(status=304, headers={"ETag": tag})
            else:
                route.fulfill(body=self.preview, content_type="image/jpeg", headers={"ETag": tag})

        page.route("**/0/preview.jpg", preview)
        page.reload()
        page.wait_for_selector(".tile.ready")
        self.assertEqual(page.evaluate("decodes"), 1)
        with page.expect_response(lambda r: r.status == 200 and r.headers.get("etag") == '"full"'):
            page.click(".tile")
        with page.expect_response(lambda r: r.status == 304 and r.headers.get("etag") == '"full"'):
            page.wait_for_function("() => decodes === 2")
        # This poll is scheduled only after the browser handles the 304.
        with page.expect_request("**/0/preview.jpg") as unchanged:
            pass
        self.assertEqual(unchanged.value.headers.get("if-none-match"), '"full"')
        self.assertEqual(page.evaluate("decodes"), 2)
        self.assertTrue(page.is_visible(".tile.ready"))
        with page.expect_response(lambda r: r.url.endswith("/0/preview.jpg") and r.status == 204):
            missing = True
        page.wait_for_selector(".tile:not(.ready)")
        with page.expect_request("**/0/preview.jpg") as resumed:
            missing = False
        page.wait_for_selector(".tile.ready")
        self.assertNotIn("if-none-match", resumed.value.headers)
        self.assertEqual(page.evaluate("decodes"), 3)

    def test_late_grid_reply_cannot_replace_a_focused_camera(self):
        page = self.page
        page.click("#events-tab")
        page.set_viewport_size(dict(width=390, height=480))
        page.evaluate("""() => {
            const blob = Response.prototype.blob;
            Response.prototype.blob = async function () {
                const data = await blob.call(this);
                if (this.headers.get("ETag") === '"small"') {
                    await new Promise(resolve => window.releaseGrid = resolve);
                }
                return data;
            };
        }""")

        def preview(route):
            if route.request.headers.get("x-kestrel-preview") == "tile":
                route.fulfill(body=b"expired image", content_type="image/jpeg", headers={"ETag": '"small"'})
            else:
                route.fulfill(body=self.preview, content_type="image/jpeg", headers={"ETag": '"full"'})

        page.route("**/0/preview.jpg", preview)
        page.click("#live-tab")
        page.wait_for_function("() => !!window.releaseGrid")
        page.click(".tile:first-child")
        page.wait_for_selector(".tile:visible.ready")
        with page.expect_request("**/0/preview.jpg") as fresh:
            page.evaluate("releaseGrid()")
        self.assertEqual(fresh.value.headers.get("if-none-match"), '"full"')
        self.assertTrue(page.is_visible(".tile:visible.ready"))
        page.evaluate("""() => {
            Object.defineProperty(document, "hidden", {configurable: true, value: true});
            document.dispatchEvent(new Event("visibilitychange"));
        }""")
        self.assertEqual(page.locator(".tile.ready").count(), 0)
        with page.expect_request("**/0/preview.jpg") as restored:
            page.evaluate("""() => {
                delete document.hidden;
                document.dispatchEvent(new Event("visibilitychange"));
            }""")
        self.assertNotIn("if-none-match", restored.value.headers)
        page.wait_for_selector(".tile:visible.ready")

    def test_stale_grid_bitmap_closes_after_focus_without_replacing_the_picture(self):
        page = self.page
        page.click("#events-tab")
        page.set_viewport_size(dict(width=390, height=480))
        # Suspend only the old grid decode, after the request's first
        # ownership check. Other cameras and the focused image decode normally.
        grid = page.evaluate("""() => {
            const canvas = document.createElement("canvas");
            canvas.width = 48;
            canvas.height = 24;
            const create = window.createImageBitmap;
            const draw = CanvasRenderingContext2D.prototype.drawImage;
            window.stalePaint = false;
            CanvasRenderingContext2D.prototype.drawImage = function (...args) {
                if (args[0] === window.oldGrid) window.stalePaint = true;
                return draw.apply(this, args);
            };
            window.createImageBitmap = async (...args) => {
                const bitmap = await create(...args);
                if (bitmap.width === 48) {
                    window.oldGrid = bitmap;
                    await new Promise(resolve => window.releaseGrid = resolve);
                }
                return bitmap;
            };
            return canvas.toDataURL("image/jpeg");
        }""")
        small = base64.b64decode(grid.split(",")[1])

        def preview(route):
            if route.request.headers.get("x-kestrel-preview") == "tile":
                route.fulfill(body=small, content_type="image/jpeg", headers={"ETag": '"small"'})
            elif route.request.headers.get("if-none-match") == '"full"':
                route.fulfill(status=304, headers={"ETag": '"full"'})
            else:
                route.fulfill(body=self.preview, content_type="image/jpeg", headers={"ETag": '"full"'})

        page.route("**/0/preview.jpg", preview)
        page.click("#live-tab")
        page.wait_for_function("() => !!window.releaseGrid")
        page.click(".tile:first-child")
        canvas = page.locator(".tile:visible.ready canvas")
        self.assertEqual(canvas.evaluate("c => c.width"), 300)
        with page.expect_request("**/0/preview.jpg") as poll:
            page.evaluate("releaseGrid()")
        self.assertEqual(poll.value.headers.get("if-none-match"), '"full"')
        self.assertEqual(page.evaluate("oldGrid.width"), 0)
        self.assertFalse(page.evaluate("stalePaint"))
        self.assertEqual(canvas.evaluate("c => c.width"), 300)

    def test_repeated_imported_id_keeps_the_paused_clip_on_refresh(self):
        page = self.page
        self.video = synthetic_clip()
        page.route("**/0/clips/*", self.serve_video)
        self.events = [
            dict(id="repeated", start=t, end=t+8, duration=8,
                 clips=[dict(id=handle, start=t, end=t+8)])
            for t, handle in [(200, "new"), (100, "other"), (100, "selected")]
        ]
        page.click("#events-tab")
        page.locator(".event").nth(2).click()
        page.wait_for_function("() => document.querySelector('video').currentSrc.endsWith('/selected')")
        page.wait_for_selector("#inspect-in:enabled")
        page.eval_on_selector("video", "v => { v.pause(); v.currentTime = 3; }")
        page.wait_for_function("() => !document.querySelector('video').seeking")
        page.click("#refresh")
        page.wait_for_selector("#refresh:enabled")
        self.assertEqual(page.get_attribute("#download-clip", "href"), "/api/cameras/0/clips/selected")
        self.assertTrue(page.eval_on_selector("video", "v => v.paused && v.currentTime >= 2.9"))

    def test_bad_archive_times_do_not_block_playable_events_or_paging(self):
        page = self.page
        self.video = synthetic_clip()
        bad_time = -8640000000001
        bad_clip = dict(id="bad", start=bad_time, end=105)
        good_clip = dict(id="test", start=100, end=108)
        bad_event = dict(id="bad", start=bad_time, end=108, clips=[good_clip])
        valid = dict(id="good", start=100, end=108, clips=[bad_clip, good_clip])
        first = dict(start=100, id="good")
        second = dict(start=5, id="next")
        page.route("**/0/events", lambda r: r.fulfill(json=dict(
            events=[bad_event, valid, dict(id="empty", start=101, end=104, clips=[bad_clip])],
            older=first)), times=1)
        page.click("#events-tab")
        page.wait_for_selector("#inspect-in:enabled")
        self.assertEqual(page.locator(".event").count(), 1)
        self.assertEqual(page.locator("#clips option").count(), 1)
        self.assertEqual(self.calls["/api/cameras/0/clips/bad"], 0)
        page.route("**/0/events", lambda r: r.fulfill(json=dict(events=[bad_event], older=second)),
                   times=1)
        with page.expect_request("**/0/events") as older:
            page.click("#older-events")
        self.assertEqual(older.value.post_data_json, dict(older=first))
        page.wait_for_selector("#older-events:enabled")
        self.assertTrue(page.is_visible(".event[aria-current]"))
        with page.expect_request("**/0/events") as again:
            page.click("#older-events")
        self.assertEqual(again.value.post_data_json, dict(older=second))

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

    def busy_camera(self):
        self.video = synthetic_clip()
        page = self.page
        page.route("**/0/clips/*", self.serve_video)
        starts = [1_797_163_200 - 30 * i for i in range(123)]
        searches = []

        def search(route):
            query = route.request.post_data_json or {}
            searches.append(query)
            candidates = starts
            if "older" in query:
                candidates = [t for t in starts if t + .125 < query["older"]["start"]]
            elif "newer" in query:
                candidates = [t for t in reversed(starts) if t + .125 > query["newer"]["start"]]
            elif "at" in query:
                candidates = sorted(starts, key=lambda t: abs(t - query["at"]))
            times = sorted(candidates[:50], reverse=True)
            events = [dict(id=None, start=t, end=t + 8, duration=8,
                           clips=[dict(id=str(t), start=t + .125, end=t + 8.125)]) for t in times]
            older = dict(start=times[-1] + .125, id=None) if times and times[-1] > starts[-1] else None
            newer = dict(start=times[0] + .125, id=None) if times and times[0] < starts[0] else None
            route.fulfill(json=dict(events=events, older=older, newer=newer))

        page.route("**/0/events", search)
        page.click("#events-tab")
        page.wait_for_selector("#inspect-in:enabled")
        return starts, searches

    def test_busy_camera_pages_with_the_keyboard_and_on_a_small_screen(self):
        page = self.page
        page.set_viewport_size(dict(width=320, height=568))
        starts, searches = self.busy_camera()
        self.assertEqual(searches, [{}])

        def selected(index):
            page.wait_for_selector(f".event[data-start='{starts[index]}'][aria-current]:focus")
            self.assertEqual(page.locator('.event[tabindex="0"]').count(), 1)
            self.assertTrue(page.locator("#event-scroll").evaluate("""scroll => {
                const bounds = scroll.getBoundingClientRect();
                const row = scroll.querySelector("[aria-current]").getBoundingClientRect();
                return row.top >= bounds.top - 1 && row.bottom <= bounds.bottom + 1 &&
                    scroll.scrollWidth <= scroll.clientWidth && bounds.bottom <= innerHeight + 1;
            }"""))

        page.locator(".event").last.click()
        page.keyboard.press("ArrowDown")
        selected(50)
        self.assertEqual(searches[1], {"older": dict(start=starts[49] + .125, id=None)})
        self.assertEqual(page.locator(".event").count(), 50)
        page.keyboard.press("ArrowUp")
        selected(49)
        self.assertEqual(searches[2], {"newer": dict(start=starts[50] + .125, id=None)})
        page.click("#older-events")
        selected(50)
        page.click("#refresh")
        page.wait_for_selector("#refresh:enabled")
        self.assertEqual(searches[3:5], [searches[1]] * 2)
        page.click("#older-events")
        selected(100)
        self.assertEqual(page.locator(".event").count(), 23)
        self.assertFalse(page.is_visible("#older-events"))
        page.click("#newer-events")
        selected(99)
        page.click("#recent-events")
        selected(0)
        self.assertEqual(searches[-1], {})
        page.keyboard.press("Tab")
        self.assertTrue(page.locator("#older-events:focus").count())
        self.assertEqual(len(searches), 8)

    def test_refresh_follows_the_displaced_playhead_and_arrows_continue_after_jump(self):
        page = self.page
        starts, searches = self.busy_camera()
        when = starts[49]
        page.locator(".event").last.click()
        # The previous clip's controls may still be enabled before the new
        # source has loaded and applied its initial seek.
        page.wait_for_function("""suffix => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith(suffix) && v.readyState >= 2 && !v.seeking && v.currentTime > 0;
        }""", arg=f"/{when}")
        page.locator("video").evaluate("v => {v.pause(); v.currentTime = 2.25;}")
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return !v.seeking && v.currentTime === 2.25;
        }""")
        page.click("#inspect-in")
        starts.insert(0, starts[0] + 60)
        page.click("#refresh")
        page.wait_for_selector("#refresh:enabled")
        self.assertEqual(searches, [{}, {}, {"at": when + 2.375}])
        self.assertEqual(page.get_attribute(".event[aria-current]", "data-start"), str(when))
        self.assertEqual(page.inner_text("#inspect-level"), "1.25×")
        self.assertTrue(page.locator("video").evaluate("v => v.paused && v.currentTime === 2.25"))
        self.assertEqual(page.inner_text("#event-note"), "")
        page.click("#event-at")
        page.click("#jump-go")
        page.wait_for_selector(".event[aria-current]:focus")
        page.keyboard.press("ArrowDown")
        self.assertEqual(page.get_attribute(".event[aria-current]", "data-start"), str(when - 30))
        page.click("#older-events")
        page.wait_for_selector("#recent-events")
        self.assertFalse(page.is_visible("#event-range"))

    def test_refresh_keeps_fresh_cursors_when_the_followup_search_fails(self):
        page = self.page
        starts, searches = self.busy_camera()
        calls = []

        def unavailable(route):
            if "at" in (route.request.post_data_json or {}):
                calls.append(route.request.post_data_json)
                return route.fulfill(status=503)
            route.fallback()

        page.route("**/0/events", unavailable)
        starts[:0] = [starts[0] + 30 * i for i in range(51, 0, -1)]
        page.click("#refresh")
        page.wait_for_selector("#refresh:enabled")
        self.assertEqual(len(calls), 1)
        self.assertEqual(page.locator(".event").first.get_attribute("data-start"), str(starts[0]))
        self.assertIn("refresh", page.inner_text("#event-note").lower())
        page.click("#older-events")
        page.wait_for_selector("#refresh:enabled")
        self.assertEqual(searches[-1], {"older": dict(start=starts[49] + .125, id=None)})

    def test_pending_or_empty_page_preserves_recording_and_cannot_cross_sessions(self):
        page = self.page
        starts, searches = self.busy_camera()
        pending = []
        page.route("**/0/events", pending.append)
        previous = page.get_attribute("#download-clip", "href")

        def advance():
            with page.expect_request("**/0/events"):
                page.click("#older-events")
            self.assertTrue(page.is_disabled("#older-events"))
            self.assertEqual(page.get_attribute("#download-clip", "href"), previous)
            return pending.pop()

        boundary = dict(start=starts[99] + .125, id=None)
        advance().fulfill(json=dict(events=[], older=boundary))
        page.wait_for_selector("#older-events:enabled")
        retry = advance()
        self.assertEqual(retry.request.post_data_json, {"older": boundary})
        retry.fulfill(status=503)
        page.wait_for_selector("#older-events:enabled")
        stale = advance()
        with page.expect_request("**/2/events") as switched:
            page.select_option("#camera", "2")
        self.assertEqual(switched.value.method, "GET")
        stale.fulfill(json=dict(events=[], older=boundary))
        page.wait_for_selector("#refresh:enabled")
        self.assertFalse(page.is_visible("#older-events"))
        page.unroute("**/0/events", pending.append)
        page.select_option("#camera", "0")
        page.wait_for_selector("#inspect-in:enabled")
        self.assertEqual(searches, [{}, {}])
        page.route("**/0/events", pending.append)
        stale = advance()
        page.click("#logout")
        page.wait_for_selector("#retry-logout")
        stale.fulfill(json=dict(events=[], older=boundary))
        self.assertIsNone(page.get_attribute("#download-clip", "href"))
        self.assertEqual(page.locator(".event").count(), 0)
        self.assertTrue(page.locator("#older-events").evaluate("e => e.hidden"))

    def test_expired_first_cursor_offers_latest_and_preserves_the_playhead(self):
        page = self.page
        page.set_viewport_size(dict(width=320, height=568))
        self.video = synthetic_clip()
        events = [dict(id=str(t), start=t, end=t + 8,
                       clips=[dict(id="test", start=t, end=t + 8)]) for t in range(500, 0, -10)]
        older = dict(cursor="opaque")
        queries = []

        def search(route):
            queries.append(route.request.post_data_json)
            if route.request.method == "GET":
                route.fulfill(json=dict(events=events, older=older))
            else:
                route.fulfill(status=410)

        page.route("**/0/events", search)
        page.click("#events-tab")
        page.wait_for_selector("#compare:enabled")
        self.seek_comparison_frame(2.25)
        self.assertFalse(page.is_visible("#recent-events"))
        page.click("#older-events")
        page.wait_for_selector("#event-note:has-text('expired')")
        self.assertTrue(page.is_visible("#recent-events"))
        self.assertTrue(page.eval_on_selector("#recent-events", """button => {
            const box = button.getBoundingClientRect();
            const scroll = document.getElementById("event-scroll").getBoundingClientRect();
            return box.top >= scroll.top && box.bottom <= scroll.bottom;
        }"""))
        self.assertTrue(page.locator("video").evaluate("v => v.paused && v.currentTime === 2.25"))
        self.assertEqual(page.locator(".event").count(), 50)
        self.assertEqual(queries, [None, dict(older=older)])
        page.click("#recent-events")
        page.wait_for_selector("#refresh:enabled")
        self.assertIsNone(queries[2])
        self.assertFalse(page.is_visible("#recent-events"))
        self.assertEqual(page.inner_text("#event-note"), "")

    def test_jump_into_a_gap_waits_for_an_explicit_page_request(self):
        page = self.page
        self.video = synthetic_clip()
        requested = []

        def reply(route):
            request = route.request.post_data_json
            requested.append(request)
            if "at" in request:
                anchor = dict(start=request["at"], id=None)
                route.fulfill(json=dict(events=[], older=anchor, newer=anchor))
            else:
                start = request["older"]["start"] - 86400
                event = dict(id=None, start=start, end=start + 8, duration=8,
                             clips=[dict(id="test", start=start, end=start + 8)])
                route.fulfill(json=dict(events=[event], newer=dict(start=start, id=None)))

        page.click("#events-tab")
        page.wait_for_selector("#refresh:enabled")
        page.route("**/0/events", reply)
        page.click("#jump")
        page.click("#jump-go")
        page.wait_for_selector("#older-events:enabled")
        self.assertEqual(len(requested), 1)
        self.assertIn("30 minutes", page.inner_text("#player-message"))
        self.assertFalse(page.locator("video").evaluate("v => v.src"))
        page.click("#older-events")
        page.wait_for_selector(".event[aria-current]:focus")
        self.assertEqual(requested[1], {"older": dict(start=requested[0]["at"], id=None)})
        self.assertFalse(page.is_visible("#event-range"))
        self.assertEqual(page.get_attribute("#download-clip", "href"), "/api/cameras/0/clips/test")

    def test_jump_accepts_the_last_utc_second_in_positive_offsets(self):
        page = self.page
        cdp = page.context.new_cdp_session(page)
        cdp.send("Emulation.setTimezoneOverride", {"timezoneId": "Pacific/Kiritimati"})
        page.reload()
        page.click("#events-tab")
        page.click("#jump")
        page.fill("#jump-date", "10000-01-01")
        page.fill("#jump-time", "14:00:00")
        page.click("#jump-go")
        self.assertIn("UTC", page.inner_text("#jump-zone"))
        page.fill("#jump-time", "13:59:59")
        with page.expect_request("**/0/events") as request:
            page.click("#jump-go")
        self.assertEqual(request.value.post_data_json, {"at": 253402300799})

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
        page.fill("#jump-date", "9999-12-31")
        page.fill("#jump-time", "18:30:00")
        self.assertIn("Device time", page.inner_text("#jump-zone"))
        page.fill("#jump-time", "23:30:00")
        page.click("#jump-go")
        self.assertTrue(page.is_visible("#jump-dialog"))
        self.assertIn("UTC", page.inner_text("#jump-zone"))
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

    def test_device_time_zone_changes_relabel_results_without_reloading_video(self):
        page = self.page
        cdp = page.context.new_cdp_session(page)
        cdp.send("Emulation.setTimezoneOverride", {"timezoneId": "America/Phoenix"})
        page.reload()
        page.click("#events-tab")
        page.click("#jump")
        self.video = synthetic_clip()
        at = page.evaluate("Date.UTC(2026, 3, 10, 7, 39, 5) / 1000")
        clips = [dict(id="test", start=at, end=at + 8), dict(id="late", start=at + 8, end=at + 16)]
        self.events = [dict(id=None, start=at, end=at + 16, duration=16, clips=clips)]
        cdp.send("Emulation.setTimezoneOverride", {"timezoneId": "Asia/Kathmandu"})
        page.fill("#jump-date", "2026-04-10")
        page.fill("#jump-time", "13:24:05")
        with page.expect_request("**/0/events") as search:
            page.click("#jump-go")
        self.assertEqual(search.value.post_data_json, {"at": at})
        page.wait_for_selector("#inspect-in:enabled")
        calls = self.calls.copy()
        for zone in ["Asia/Kathmandu", "America/New_York"]:
            cdp.send("Emulation.setTimezoneOverride", {"timezoneId": zone})
            page.evaluate("window.dispatchEvent(new Event('focus'))")
            local = page.evaluate("""at => new Intl.DateTimeFormat(undefined, {
                hour: "2-digit", minute: "2-digit", second: "2-digit"
            }).format(at * 1000)""", at)
            for selector in ["#event-target", "#event-time", "#track-start", ".event", "#clips option:checked"]:
                self.assertIn(local, page.text_content(selector))
        self.assertEqual(self.calls["/api/cameras/0/events"], calls["/api/cameras/0/events"])
        self.assertEqual(self.calls["/api/cameras/0/clips/test"], calls["/api/cameras/0/clips/test"])

    def start_comparison_fixture(self):
        self.video = synthetic_clip()
        self.events = [dict(id=None, start=100, end=109, duration=8,
                            clips=[dict(id="test", start=100.375, end=108.375)])]
        self.cameras[2]["live"] = False
        page = self.page
        page.reload()
        page.click("#events-tab")
        page.wait_for_selector("#compare:enabled")
        return page

    def seek_comparison_frame(self, seconds):
        self.page.locator("video").evaluate("(v, t) => v.currentTime = t", seconds)
        # Compare can still be enabled for the old frame until the browser
        # delivers the seeking event. A shortcut during the seek is ignored.
        self.page.wait_for_function("""t => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith("/0/clips/test") && v.paused && !v.seeking &&
                v.readyState >= 2 && v.currentTime === t;
        }""", arg=seconds)
        self.page.wait_for_selector("#compare:enabled")

    def test_small_screen_playback_controls_and_jump_dialog_do_not_overlap(self):
        page = self.page
        self.video = synthetic_clip()
        self.events = [dict(id=None, start=0, end=16, duration=16, clips=[
            dict(id="test", start=0, end=8, motion=[[100, 150], [2900, 3000]]),
            dict(id="next", start=8, end=16)])]
        page.click("#events-tab")
        page.wait_for_selector("#compare:enabled")
        for width, height in [(480, 320), (390, 340), (320, 568), (320, 320)]:
            page.set_viewport_size(dict(width=width, height=height))
            self.assertTrue(page.evaluate("""() => {
                const box = id => document.getElementById(id).getBoundingClientRect();
                return box("clip-frame").height >= 100 && box("track").width >= 150 &&
                    box("clips").width >= 70 && box("next-clip").right <= box("speed").left &&
                    document.documentElement.scrollWidth === innerWidth;
            }"""), width)
        page.click("#jump")
        page.wait_for_selector("#jump-dialog[open]")
        self.assertTrue(page.eval_on_selector("#jump-cancel",
            "e => e.getBoundingClientRect().bottom <= innerHeight"))
        page.keyboard.press("Escape")
        self.assertTrue(page.is_visible("#jump:focus"))
        # At 320 × 320 a playback error must push the event filters down,
        # leaving Retry and Jump independently reachable by scrolling.
        page.route("**/0/clips/next", lambda route: route.fulfill(status=503))
        page.click("#next-clip")
        page.wait_for_selector("#retry-playback")
        self.assertTrue(page.evaluate("""() =>
            document.getElementById("retry-playback").getBoundingClientRect().bottom <=
            document.getElementById("jump").getBoundingClientRect().top"""))

    def test_idle_expiry_unloads_paused_playing_and_comparison_pictures(self):
        page = self.page
        page.clock.install()
        target = dict(id="temp", start=99, end=107)
        page.route("**/2/compare", lambda r: r.fulfill(json=dict(username="sample", clip=target)))
        page.route("**/2/clips/temp", self.serve_video)
        for view in ("paused", "playing", "compare"):
            self.start_comparison_fixture()
            if view == "playing":
                page.locator("video").evaluate("v => v.play()")
            if view == "compare":
                page.click("#compare")
                page.wait_for_selector("#compare-open:enabled")
                self.assertGreater(page.locator("#compare-frame").evaluate("c => c.width"), 0)
            calls = self.calls.copy()
            page.clock.fast_forward(15000)
            self.assertEqual(self.calls, calls)
            with page.expect_response("**/api/cameras"):
                page.clock.fast_forward(6000)
            self.assertEqual(self.calls - calls, {"/api/cameras": 1})
            self.assertTrue(page.is_visible("#compare-frame" if view == "compare" else "video"))
            self.assertEqual(page.locator("video").evaluate("v => v.paused"), view != "playing")
            page.route("**/api/cameras", lambda r: r.fulfill(status=401), times=1)
            page.clock.fast_forward(21000)
            page.wait_for_selector("#account:enabled")
            self.assertFalse(page.locator("video").evaluate("v => v.src || v.videoWidth"))
            self.assertEqual(page.locator("#compare-frame, #compare-original").evaluate_all(
                "frames => frames.map(c => c.width)"), [0, 0])
            self.assertEqual(page.locator(".event").count(), 0)

    def test_access_timeout_covers_the_picture_and_retry_preserves_the_paused_event(self):
        page = self.page
        page.clock.install()
        page.set_viewport_size(dict(width=390, height=844))
        self.start_comparison_fixture()
        page.click("#inspect-in")
        self.seek_comparison_frame(3.125)
        held = []
        page.route("**/api/cameras", held.append, times=1)
        calls = self.calls.copy()
        with page.expect_request("**/api/cameras"):
            page.clock.fast_forward(21000)
        page.clock.fast_forward(4500)
        page.wait_for_selector("#retry-access")
        self.assertFalse(page.is_visible("video"))
        self.assertFalse(page.is_visible("#username"))
        self.assertFalse(page.is_visible("#account"))
        page.click("#retry-access")
        page.wait_for_selector("#inspect-in:enabled")
        self.assertEqual(page.inner_text("#inspect-level"), "1.25×")
        self.assertTrue(page.locator("video").evaluate("v => v.currentTime === 3.125 && v.paused"))
        self.assertEqual(self.calls - calls, {"/api/cameras": 1})
        # A late reply from the timed-out request must not reopen anything.
        held.pop().fulfill(status=401)
        self.cameras[2]["events"] = False
        page.clock.fast_forward(21000)
        page.wait_for_selector("#account:enabled")
        self.assertIn("Access changed", page.inner_text("#login-message"))

    def test_exit_full_screen_during_an_outage_keeps_the_access_cover_in_place(self):
        page = self.page
        page.set_viewport_size(dict(width=320, height=568))
        page.click(".tile.ready:first-child")
        for keyboard in (False, True):
            page.click("#fullscreen")
            page.wait_for_selector("#app:fullscreen")
            page.route("**/api/cameras", lambda route: route.fulfill(status=503), times=1)
            page.evaluate("""() => {
                window.dispatchEvent(new PageTransitionEvent("pagehide", {persisted: true}));
                window.dispatchEvent(new PageTransitionEvent("pageshow", {persisted: true}));
            }""")
            page.wait_for_selector("#retry-access")
            self.assertTrue(page.is_visible("#access-exit"))
            if keyboard:
                page.keyboard.press("Escape")
            else:
                page.click("#access-exit")
            page.wait_for_selector("#app:not(:fullscreen) #retry-access")
            self.assertFalse(page.is_visible("#access-exit"))
            self.assertFalse(page.is_visible(".tile"))
            page.click("#retry-access")
            page.wait_for_selector(".tile.ready:first-child")

    def test_history_restore_verifies_identity_before_polling_any_camera(self):
        page = self.page
        page.clock.install()
        self.zones = []
        page.reload()
        page.wait_for_selector("#health.ready")
        with page.expect_request("**/api/activity"):
            page.click("#show-activity")
        page.evaluate("window.dispatchEvent(new PageTransitionEvent('pagehide', {persisted:true}))")
        self.assertFalse(page.locator(".tile canvas").evaluate_all("cs => cs.some(c => c.width)"))
        calls = self.calls.copy()
        page.clock.fast_forward(60000)
        self.assertEqual(self.calls, calls)
        held = []
        page.route("**/api/cameras", held.append)
        with page.expect_request("**/api/cameras"):
            page.evaluate("window.dispatchEvent(new PageTransitionEvent('pageshow', {persisted:true}))")
        self.assertTrue(page.is_visible("#access-status"))
        self.assertFalse(page.is_visible("#wall"))
        page.clock.fast_forward(2500)
        self.assertEqual(self.calls, calls)
        reply, = held
        reply.fulfill(json=dict(username="different", cameras=self.cameras, sample=False, motion_only=True))
        page.wait_for_selector("#account:enabled")
        self.assertEqual(self.calls, calls)
        self.assertEqual(page.locator(".tile").count(), 0)

    def test_compare_two_granted_frames_then_open_the_same_clip_paused(self):
        page = self.start_comparison_fixture()
        target = dict(id="other", start=95.55, end=103.55)
        page.route("**/2/compare", lambda r: r.fulfill(json=dict(username="sample", clip=target)))
        page.route("**/2/clips/other", lambda r: r.fulfill(body=b"unsupported", content_type="video/mp4"))
        page.route("**/2/clips/other/compatible", self.serve_video)
        page.click("#inspect-in")
        page.select_option("#speed", "0.5")
        self.seek_comparison_frame(3.125)
        page.focus("#compare")
        with page.expect_request("**/2/compare") as lookup:
            page.keyboard.press("c")
        self.assertEqual(lookup.value.post_data_json, {"from": "0", "at": 103.5})
        page.wait_for_selector("#compare-open:enabled")
        self.assertEqual(page.locator("#compare-camera option").all_text_contents(),
                         [f"Camera {i}" for i in range(2, 16, 2)])
        self.assertEqual(page.input_value("#camera"), "0")
        # The synthetic centre turns green at 4s. The other recording
        # began earlier, so the very same instant should be green there.
        for selector, green in (("#compare-original", False), ("#compare-frame", True)):
            pixel = page.locator(selector).evaluate(
                "c => c.getContext('2d').getImageData(160, 90, 1, 1).data[1]")
            self.assertEqual(pixel > 200, green)
        for width, height in ((320, 580), (480, 320), (1360, 768)):
            page.set_viewport_size(dict(width=width, height=height))
            self.assertTrue(page.evaluate("""() => {
                const box = id => document.getElementById(id).getBoundingClientRect();
                const a = box("compare-original"), b = box("compare-frame");
                const actions = box("compare-actions");
                return a.width > 100 && b.width > 100 && a.height > 80 && b.height > 80 &&
                    (a.right <= b.left || a.bottom <= b.top) && b.bottom <= actions.top &&
                    actions.bottom <= innerHeight && box("compare-open").right <= innerWidth;
            }"""))
        page.keyboard.press("Escape")
        page.wait_for_selector("#compare-dialog", state="hidden")
        self.assertEqual(page.text_content("#compare-time"), "")
        self.assertTrue(page.locator("video").evaluate("v => v.currentTime === 3.125 && v.paused"))
        self.assertEqual(page.inner_text("#inspect-level"), "1.25×")
        page.click("#compare")
        page.wait_for_selector("#compare-open:enabled")
        # Another overlapping clip must not replace the exact still.
        self.events = [dict(id=None, start=90, end=104, duration=14, clips=[
            dict(id="unrelated", start=90, end=104), dict(target, motion=[[1250, 1250]])])]
        with page.expect_request("**/2/events") as search:
            page.click("#compare-open")
        self.assertEqual(search.value.post_data_json, {"at": 103.5, "target": "other", "keep": "test"})
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith("/2/clips/other/compatible") && v.readyState >= 2 &&
                !v.seeking && v.paused && Math.abs(v.currentTime - 7.95) < 0.01;
        }""")
        self.assertEqual(page.input_value("#camera"), "2")
        self.assertEqual(page.input_value("#speed"), "0.5")
        self.assertEqual(self.calls["/api/cameras/2/clips/unrelated"], 0)
        self.assertEqual(page.get_attribute("#download-clip", "href"), "/api/cameras/2/clips/other")
        self.assertTrue(page.locator(".event[aria-current]:focus").count())
        with page.expect_request("**/2/events") as refresh:
            page.click("#refresh")
        self.assertEqual(refresh.value.post_data_json, {"at": 103.5, "target": "other"})
        page.wait_for_selector("#refresh:enabled")
        self.assertAlmostEqual(page.locator("video").evaluate("v => v.currentTime"), 7.95, delta=.01)
        page.click("#next-motion")
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith("/2/clips/other/compatible") && !v.seeking &&
                v.paused && Math.abs(v.currentTime - 1.25) < 0.01;
        }""")
        self.assertEqual(self.calls["/api/cameras/2/clips/unrelated"], 0)
        self.events = []
        with page.expect_request("**/4/events") as switched:
            page.select_option("#camera", "4")
        self.assertEqual(switched.value.post_data_json, {"at": 103.5})

    def test_imported_comparison_carries_only_the_playhead_outside_the_jump_calendar(self):
        page = self.page
        self.video = synthetic_clip()
        start = 253402300800
        at = start + 1.125

        def event(clip_id):
            return dict(id=None, start=start, end=start + 8,
                        clips=[dict(id=clip_id, start=start, end=start + 8)])

        self.events = [event("test")]
        page.route("**/2/compare", lambda r: r.fulfill(json=dict(username="sample", clip=event("other")["clips"][0])))
        page.route("**/2/clips/other", self.serve_video)
        page.route("**/4/clips/third", self.serve_video)
        page.click("#events-tab")
        page.wait_for_selector("#compare:enabled")
        self.seek_comparison_frame(1.125)
        page.click("#compare")
        page.wait_for_selector("#compare-open:enabled")
        self.events = [event("other")]
        with page.expect_request("**/2/events") as followed:
            page.click("#compare-open")
        self.assertEqual(followed.value.post_data_json, dict(at=at, target="other", keep="test"))
        page.wait_for_function("() => document.querySelector('video').currentSrc.endsWith('/2/clips/other')")
        self.events = [event("third")]
        for action in (lambda: page.select_option("#camera", "4"), lambda: page.click("#refresh")):
            with page.expect_request("**/4/events") as lookup:
                action()
            self.assertEqual(lookup.value.post_data_json, dict(playhead=at))
            page.wait_for_selector("#refresh:enabled")
            page.wait_for_function("""() => {
                const v = document.querySelector("video");
                return v.currentSrc.endsWith("/4/clips/third") && !v.seeking && v.paused && v.currentTime === 1.125;
            }""")

    def test_compare_never_substitutes_an_adjacent_or_replaced_clip(self):
        page = self.start_comparison_fixture()
        pending = []
        page.route("**/2/compare", pending.append)
        clips = {
            4: None,
            6: dict(id="ends", start=92.375, end=100.375),
            8: dict(id="short", start=91, end=101),
            10: dict(id="first", start=100.375, end=108.375),
        }

        def reply(route):
            camera = int(urlsplit(route.request.url).path.split("/")[-2])
            route.fulfill(json=dict(username="sample", clip=clips[camera]))

        for i in clips:
            page.route(f"**/{i}/compare", reply)
        page.route("**/8/clips/short", self.serve_video)
        page.route("**/10/clips/first", self.serve_video)
        with page.expect_request("**/2/compare"):
            page.click("#compare")
        page.click("#compare-next")
        pending[0].fulfill(json=dict(username="sample", clip=dict(id="late", start=99, end=104)))
        for i in (4, 6):
            if i == 6:
                page.click("#compare-next")
            page.wait_for_selector("#compare-status:text('No recording')")
            self.assertEqual(page.input_value("#compare-camera"), str(i))
            self.assertFalse(page.is_visible("#compare-frame"))
            self.assertTrue(page.is_disabled("#compare-open"))
        page.click("#compare-next")
        page.wait_for_selector("#compare-status:text('ends before')")
        self.assertTrue(page.is_disabled("#compare-open"))
        page.click("#compare-next")
        page.wait_for_selector("#compare-open:enabled")
        self.events = [dict(id=None, start=100, end=109, duration=8,
                            clips=[dict(id="replacement", start=100.375, end=108.375)])]
        page.click("#compare-open")
        page.wait_for_selector("#compare-status:text('no longer listed')")
        page.route("**/10/events", lambda r: r.fulfill(status=409))
        page.click("#compare-retry")
        page.wait_for_selector("#compare-open:enabled")
        page.click("#compare-open")
        page.wait_for_selector("#compare-status:text('no longer listed')")
        page.click("#compare-close")
        self.assertEqual(page.input_value("#camera"), "0")
        self.assertEqual(page.get_attribute("#download-clip", "href"), "/api/cameras/0/clips/test")
        self.assertTrue(page.locator("video").evaluate("v => v.currentSrc.endsWith('/0/clips/test')"))
        for path in ("2/clips/late", "6/clips/ends", "10/clips/replacement", "8/clips/short/compatible"):
            self.assertEqual(self.calls["/api/cameras/" + path], 0)

    def test_compare_clears_stills_on_hide_account_change_and_sign_out(self):
        page = self.start_comparison_fixture()
        target = dict(id="temp", start=99, end=107)
        page.route("**/2/compare", lambda r: r.fulfill(json=dict(username="sample", clip=target)))
        pending = []
        page.route("**/2/clips/temp", pending.append)
        with page.expect_request("**/2/clips/temp"):
            page.click("#compare")
        page.evaluate("""() => {
            Object.defineProperty(document, "hidden", {configurable: true, value: true});
            document.dispatchEvent(new Event("visibilitychange"));
        }""")
        pending.pop().fulfill(body=b"bad", content_type="video/mp4")
        page.unroute("**/2/clips/temp")
        self.assertFalse(page.is_visible("#compare-dialog"))
        self.assertEqual(page.locator("#compare-original").evaluate("c => c.width"), 0)
        page.evaluate("""() => {
            delete document.hidden;
            document.dispatchEvent(new Event("visibilitychange"));
        }""")
        page.wait_for_selector("#compare:enabled")
        self.assertEqual(self.calls["/api/cameras/2/clips/temp/compatible"], 0)
        page.route("**/2/clips/temp", self.serve_video)
        page.click("#compare")
        page.wait_for_selector("#compare-open:enabled")
        page.route("**/2/events", pending.append)
        with page.expect_request("**/2/events"):
            page.click("#compare-open")
        page.route("**/api/cameras", lambda r: r.fulfill(status=401), times=1)
        page.evaluate("new BroadcastChannel('kestrel-session').postMessage('reset')")
        page.wait_for_selector("#credentials")
        pending.pop().fulfill(json={"events": self.events})
        for canvas in ("#compare-original", "#compare-frame"):
            self.assertEqual(page.locator(canvas).evaluate("c => c.width"), 0)
        self.assertEqual(page.text_content("#compare-camera"), "")
        self.assertEqual(page.text_content("#compare-from"), "")
        self.assertFalse(page.locator("video").evaluate("v => v.src || v.videoWidth"))
        page.reload()
        page.click("#events-tab")
        page.wait_for_selector("#compare:enabled")
        self.cameras[2]["events"] = False
        page.click("#compare")
        page.wait_for_selector("#credentials")
        self.assertFalse(page.is_visible("#compare-dialog"))
        self.assertEqual(page.locator("#compare-frame").evaluate("c => c.width"), 0)
        self.assertIn("Access changed", page.inner_text("#login-message"))
        for camera in self.cameras[1:]:
            camera["events"] = False
        page.reload()
        page.click("#events-tab")
        page.wait_for_selector("#inspect-in:enabled")
        self.assertFalse(page.is_visible("#compare"))

    def open_zone_editor(self):
        self.zones = [dict(x=.125, y=.125, w=.375, h=.5, exclude=True)]
        self.cameras[0]["zones"] = True
        page = self.page
        page.reload()
        page.click(".tile.ready:first-child")
        page.click("#edit")
        page.wait_for_selector("#zone-edit:enabled")
        return page

    def test_tap_after_fast_picture_pan_and_zone_drag(self):
        self.cameras[0]["zones"] = True
        self.zones = []
        page = self.browser.new_page(
            viewport={"width": 390, "height": 844}, is_mobile=True, has_touch=True, service_workers="block"
        )
        self.addCleanup(page.close)
        page.set_default_timeout(4000)
        page.on("pageerror", self.errors.append)
        page.add_init_script(PAIRED)
        page.route("**/*", self.route)
        page.goto("http://kestrel.invalid/")
        cdp = page.context.new_cdp_session(page)

        def drag():
            box = page.locator(".tile:visible canvas").bounding_box()
            for i in range(7):
                x = box["x"] + box["width"] * (.2 + .1 * i)
                y = box["y"] + box["height"] * (.44 + .02 * i)
                cdp.send("Input.dispatchTouchEvent", dict(type="touchMove" if i else "touchStart",
                    touchPoints=[dict(x=x, y=y)]))
            cdp.send("Input.dispatchTouchEvent", dict(type="touchEnd", touchPoints=[]))

        page.tap(".tile.ready:first-child")
        page.tap("#zoom-in")
        drag()
        page.tap("#edit")
        page.wait_for_selector("#exclude:enabled")
        drag()
        page.wait_for_selector("#zone-edit:enabled")
        page.tap("#exclude")
        page.wait_for_selector("#exclude[aria-pressed=true]")
        self.assertFalse(self.saved_zones)

    def test_zone_touch_cancels_on_image_shift_and_repaints_a_cached_frame(self):
        def cached(route):
            headers = {"ETag": '"quiet"'}
            if route.request.headers.get("if-none-match") == headers["ETag"]:
                return route.fulfill(status=304, headers=headers)
            route.fulfill(content_type="image/jpeg", headers=headers, body=self.preview)

        page = self.page
        page.route("**/0/preview.jpg", cached)
        page.set_viewport_size(dict(width=390, height=844))
        cdp = page.context.new_cdp_session(page)
        cdp.send("Emulation.setTouchEmulationEnabled", {"enabled": True})
        self.open_zone_editor()
        page.click("#zone-edit")
        canvas = page.locator(".tile:visible canvas")
        portrait = canvas.evaluate("c => c.toDataURL()")
        with page.expect_response(lambda r: r.url.endswith("/0/preview.jpg") and r.status == 304):
            page.set_viewport_size(dict(width=844, height=390))
        page.wait_for_function("""portrait =>
            document.querySelector('.tile:not([hidden]) canvas').toDataURL() !== portrait""", arg=portrait)
        page.set_viewport_size(dict(width=768, height=1024))
        box = canvas.bounding_box()
        self.assertGreaterEqual(box["width"], 767)
        self.assertGreaterEqual(box["height"], 384)
        self.assertLessEqual(box["y"] + box["height"], page.locator("#editor").bounding_box()["y"])
        page.set_viewport_size(dict(width=390, height=844))
        page.wait_for_function("""portrait =>
            document.querySelector('.tile:not([hidden]) canvas').toDataURL() === portrait""", arg=portrait)

        def touch(kind, x=None, y=None):
            box = canvas.bounding_box()
            points = [] if x is None else [dict(x=box["x"] + box["width"] * x,
                y=box["y"] + box["height"] / 2 + box["width"] / 2 * (y - .5))]
            cdp.send("Input.dispatchTouchEvent", dict(type="touch" + kind, touchPoints=points))

        # Shrinking the viewport moves the image vertically. Its size stays
        # exactly the same. A release must never commit the displaced zone.
        touch("Start", .25, .25)
        touch("Move", .4, .5)
        self.assertTrue(page.is_disabled("#save"))
        page.set_viewport_size(dict(width=390, height=740))
        page.wait_for_selector("#save:enabled")
        touch("End")
        self.assertTrue(page.is_disabled("#undo-zone"))
        self.assertEqual(canvas.evaluate("c => c.toDataURL()"), portrait)
        touch("Start", .25, .25)
        touch("Move", .4, .5)
        touch("End")
        page.click("#undo-zone")
        self.assertEqual(canvas.evaluate("c => c.toDataURL()"), portrait)
        self.assertFalse(self.saved_zones)

    def test_zone_undo_groups_slider_input_and_keeps_the_preceding_rectangle_change(self):
        page = self.open_zone_editor()
        page.click("#clear-zones")
        slider = page.locator("#sensitivity")
        slider.press("ArrowRight")
        self.assertEqual(slider.input_value(), "51")
        page.keyboard.press("Control+z")
        self.assertEqual(slider.input_value(), "50")
        self.assertTrue(page.is_disabled("#zone-edit"))
        box = slider.bounding_box()
        y = box["y"] + box["height"] / 2
        page.mouse.move(box["x"] + box["width"] / 2, y)
        page.mouse.down()
        page.mouse.move(box["x"] + box["width"] * .85, y, steps=8)
        page.mouse.up()
        self.assertGreater(int(slider.input_value()), 75)
        page.click("#undo-zone")
        self.assertEqual(slider.input_value(), "50")
        self.assertTrue(page.is_disabled("#zone-edit"))
        page.click("#undo-zone")
        self.assertTrue(page.is_enabled("#zone-edit"))
        self.assertTrue(page.is_disabled("#undo-zone"))
        self.assertFalse(self.saved_zones)

    def test_scheduled_camera_explains_the_desktop_editor_and_disables_save(self):
        page = self.open_zone_editor()
        page.route("**/0/zones", lambda route: route.fulfill(status=423))
        for action in ("#save", "#edit"):
            page.click(action)
            page.wait_for_selector("#editor-message:has-text('day and night')")
            self.assertTrue(page.is_disabled("#save"))
            self.assertTrue(page.is_disabled("#sensitivity"))
            page.click("#cancel")
            page.wait_for_selector("#editor", state="hidden")
        self.assertFalse(self.saved_zones)

    def test_oversized_zone_draft_can_be_reduced_and_retried(self):
        page = self.open_zone_editor()
        for status, message in [(413, "Remove some"), (429, "busy")]:
            page.route("**/0/zones", lambda r: r.fulfill(status=status), times=1)
            page.click("#save")
            page.wait_for_selector(f"#editor-message:has-text('{message}')")
            self.assertTrue(page.is_enabled("#save"))
            self.assertTrue(page.is_enabled("#zone-edit"))
        page.click("#clear-zones")
        page.route("**/0/zones", lambda r: r.fulfill(status=204))
        with page.expect_request("**/0/zones") as request:
            page.click("#save")
        self.assertEqual(request.value.headers["if-match"], '"original"')
        self.assertEqual(request.value.post_data_json["zones"], [])
        page.wait_for_selector("#editor", state="hidden")

    def test_zone_conflict_rechecks_the_version_before_offering_retry(self):
        page = self.open_zone_editor()
        page.press("#sensitivity", "ArrowRight")
        requests = []
        version = '"original"'

        def conflict(route):
            requests.append(route.request.method)
            if route.request.method == "PUT":
                self.assertEqual(route.request.headers["if-match"], '"original"')
                self.assertEqual(route.request.post_data_json["sensitivity"], 51)
                return route.fulfill(status=409)
            settings = (dict(zones=self.zones, sensitivity=50) if version == '"original"'
                        else dict(zones=[], sensitivity=13))
            route.fulfill(headers={"ETag": version}, json=settings)

        page.route("**/0/zones", conflict)
        page.click("#save")
        page.wait_for_selector("#save:enabled:text('Save zones')")
        self.assertEqual(requests, ["PUT", "GET"])
        self.assertTrue(page.is_enabled("#zone-edit"))
        self.assertEqual(page.input_value("#sensitivity"), "51")
        version = '"desktop"'
        page.click("#save")
        page.wait_for_selector("#save:enabled:text('Reload zones')")
        self.assertEqual(requests, ["PUT", "GET", "PUT", "GET"])
        self.assertEqual(page.input_value("#sensitivity"), "51")
        self.assertTrue(page.is_disabled("#zone-edit"))
        page.click("#save")
        page.wait_for_selector("#save:enabled:text('Save zones')")
        self.assertEqual(page.input_value("#sensitivity"), "13")

    def test_zone_sync_failure_can_reload_and_retry_with_the_visible_revision(self):
        page = self.open_zone_editor()
        pending = []
        page.route("**/0/zones", pending.append)
        for reply in [dict(json={"durable": False}),
                      dict(headers={"ETag": '"new"'}, json=dict(zones=[], sensitivity=52)),
                      dict(status=204)]:
            with page.expect_request("**/0/zones") as request:
                page.click("#save")
            if "headers" in reply:
                self.assertEqual(request.value.method, "GET")
            elif reply.get("status") == 204:
                self.assertEqual(request.value.headers["if-match"], '"new"')
            pending.pop().fulfill(**reply)
        page.wait_for_selector("#editor", state="hidden")

    def test_unconfirmed_zone_save_requires_reload_and_a_fresh_checked_write(self):
        page = self.open_zone_editor()
        page.press("#sensitivity", "ArrowRight")
        pending = []
        page.route("**/0/zones", pending.append)

        def submit(method):
            with page.expect_request("**/0/zones"):
                page.click("#save")
            request = pending.pop()
            self.assertEqual(request.request.method, method)
            return request

        initial = submit("PUT")
        self.assertEqual(initial.request.headers["if-match"], '"original"')
        initial.fulfill(status=503)
        page.wait_for_selector("#save:enabled:text('Reload zones')")
        self.assertIn("may already be active", page.inner_text("#editor-message"))
        self.assertTrue(page.is_disabled("#sensitivity"))
        submit("GET").fulfill(status=503)
        page.wait_for_selector("#save:enabled:text('Reload zones')")
        self.assertEqual(page.input_value("#sensitivity"), "51")
        self.assertIn("Draft kept", page.inner_text("#editor-message"))
        submit("GET").fulfill(headers={"ETag": '"visible"'}, json=dict(zones=[], sensitivity=52))
        page.wait_for_selector("#save:enabled:text('Save zones')")
        self.assertIn("save again", page.inner_text("#editor-message").lower())
        self.assertEqual(page.input_value("#sensitivity"), "52")
        current = submit("PUT")
        self.assertEqual(current.request.headers["if-match"], '"visible"')
        self.assertEqual(current.request.post_data_json, dict(zones=[], sensitivity=52))
        current.abort("connectionfailed")
        page.wait_for_selector("#save:enabled:text('Reload zones')")
        self.assertIn("may already be active", page.inner_text("#editor-message"))
        submit("GET").fulfill(headers={"ETag": '"after-loss"'}, json=dict(zones=[], sensitivity=52))
        page.wait_for_selector("#save:enabled:text('Save zones')")
        final = submit("PUT")
        self.assertEqual(final.request.headers["if-match"], '"after-loss"')
        final.fulfill(status=204)
        page.wait_for_selector("#editor", state="hidden")

    def test_zone_conflict_keeps_the_draft_until_a_versioned_reload_succeeds(self):
        page = self.open_zone_editor()
        page.click("#zone-edit")
        page.keyboard.press("ArrowRight")
        page.press("#sensitivity", "ArrowRight")
        page.click("#save")
        page.wait_for_selector("#save:text('Reload zones')")
        pending = []
        page.route("**/0/zones", pending.append)
        for response in [dict(status=503), dict(json=dict(zones=[], sensitivity=12))]:
            with page.expect_request("**/0/zones") as request:
                page.click("#save")
            self.assertEqual(request.value.method, "GET")
            self.assertTrue(page.is_disabled("#save"))
            pending.pop().fulfill(**response)
            page.wait_for_selector("#save:enabled")
            self.assertIn("Draft kept", page.inner_text("#editor-message"))
            self.assertEqual(page.inner_text("#zone-number"), "1/1")
            self.assertEqual(page.input_value("#sensitivity"), "51")
            self.assertTrue(page.is_disabled("#undo-zone"))
        with page.expect_request("**/0/zones"):
            page.click("#save")
        pending.pop().fulfill(headers={"ETag": '"updated"'}, json=dict(zones=[], sensitivity=12))
        page.wait_for_selector("#save:enabled:text('Save zones')")
        self.assertEqual(page.input_value("#sensitivity"), "12")
        self.assertTrue(page.is_disabled("#undo-zone"))
        self.assertTrue(page.is_disabled("#zone-edit"))
        with page.expect_request("**/0/zones") as saved:
            page.click("#save")
        self.assertEqual(saved.value.headers["if-match"], '"updated"')
        self.assertEqual(saved.value.post_data_json, dict(zones=[], sensitivity=12))
        pending.pop().fulfill(status=204)
        page.wait_for_selector("#editor", state="hidden")

    def test_edit_live_zone_preview_undo_keyboard_and_conflict(self):
        page = self.page
        page.set_viewport_size({"width": 1080, "height": 720})
        self.open_zone_editor()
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
        self.assertEqual(page.inner_text("#zone-changed"), "0 changed")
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

    def test_escape_keeps_the_selected_zone_draft_when_detail_disappears(self):
        page = self.open_zone_editor()
        page.click("#zone-edit")
        page.keyboard.press("ArrowRight")
        self.assertEqual(page.inner_text("#zone-number"), "1/1")
        page.route("**/0/preview.jpg", lambda r: r.fulfill(status=204))
        page.wait_for_selector(".tile:visible:not(.ready)")
        page.focus(".tile:visible")
        page.keyboard.press("ArrowRight")
        page.keyboard.press("Delete")
        page.keyboard.press("Control+z")
        self.assertTrue(page.is_disabled("#save"))
        page.keyboard.press("Escape")
        self.assertTrue(page.is_visible("#editor"))
        self.assertEqual(page.inner_text("#zone-number"), "")
        with page.expect_request("**/zone-test") as probe:
            page.unroute("**/0/preview.jpg")
        zone, = probe.value.post_data_json["zones"]
        self.assertAlmostEqual(zone["x"], .125 + 1 / 160)
        self.assertTrue(page.is_enabled("#save"))
        page.keyboard.press("Escape")
        self.assertFalse(page.is_visible("#editor"))
        self.assertFalse(self.saved_zones)

    def test_missing_preview_discards_delayed_motion_result_until_recovery(self):
        self.zones = []
        self.cameras[0]["zones"] = True
        page = self.page
        page.reload()
        page.click(".tile.ready:first-child")
        page.click("#edit")
        page.wait_for_selector("#zone-verdict:text('Quiet')")
        page.focus("#sensitivity")
        page.keyboard.press("ArrowRight")
        # Delay the parsed 200 response past the point fetch can be aborted.
        page.evaluate("""() => {
            const json = Response.prototype.json;
            Response.prototype.json = async function () {
                const result = await json.call(this);
                if (this.url.endsWith('/zone-test') && !window.releaseProbe) {
                    await new Promise(resolve => window.releaseProbe = resolve);
                }
                return result;
            };
        }""")
        page.route("**/zone-test", lambda r: r.fulfill(json=dict(
            changed=80, ignored=0, threshold=35, triggered=True)))
        page.wait_for_function("() => !!window.releaseProbe")
        page.route("**/0/preview.jpg", lambda r: r.fulfill(status=204))
        page.wait_for_selector(".tile:visible:not(.ready)")
        self.assertTrue(page.is_disabled("#save"))
        self.assertEqual(page.inner_text("#zone-verdict"), "Waiting for feed")
        page.evaluate("releaseProbe()")
        page.unroute("**/zone-test")
        page.route("**/0/preview.jpg", lambda r: r.fulfill(body=b"bad jpeg", content_type="image/jpeg"))
        page.wait_for_selector(".tile:visible .placeholder:text('Disconnected')")
        self.assertEqual(page.inner_text("#zone-verdict"), "Waiting for feed")
        self.assertEqual(page.inner_text("#zone-changed"), "— changed")
        self.assertTrue(page.is_disabled("#save"))
        with page.expect_request("**/zone-test") as probe:
            page.unroute("**/0/preview.jpg")
        page.wait_for_selector("#zone-verdict:text('Quiet')")
        self.assertEqual(probe.value.post_data_json["sensitivity"], 51)
        self.assertTrue(page.is_enabled("#save"))
        self.assertFalse(self.saved_zones)

    def test_overlapping_zone_labels_follow_selection_and_clear_handles(self):
        self.zones = [dict(x=.125, y=.125, w=.75, h=.75, exclude=ignore)
                      for ignore in [False, True, True, False]]
        self.cameras[0]["zones"] = True
        page = self.page
        page.set_viewport_size({"width": 390, "height": 844})
        page.reload()
        page.click(".tile.ready:first-child")
        page.click("#edit")
        page.wait_for_selector("#zone-edit:enabled")
        canvas = page.locator(".tile:visible canvas")

        def labels():
            # Sample the four solid tag backgrounds on the 300 × 150 preview.
            # The fifth point must clear the top-left handle when editing.
            return canvas.evaluate("""c => {
                const ctx = c.getContext("2d");
                return [[55, 21], [244, 21], [55, 128], [244, 128], [44, 21]].map(([x, y]) => {
                    const [r, g] = ctx.getImageData(x, y, 1, 1).data;
                    return Math.max(r, g) < 240 ? null : r > g ? "Ignore" : "Watch";
                });
            }""")

        self.assertEqual(labels(), ["Watch", "Ignore", "Ignore", "Watch", "Watch"])
        page.keyboard.press("PageDown")
        self.assertEqual(labels(), ["Watch", "Watch", "Ignore", "Ignore", None])
        page.keyboard.press("PageDown")
        self.assertEqual(labels(), ["Ignore", "Watch", "Ignore", "Watch", None])
        self.assertFalse(self.saved_zones)

    def test_selected_zone_drag_takes_priority_under_an_overlap(self):
        self.zones = [dict(x=.25, y=.25, w=.25, h=.25, exclude=False),
                      dict(x=.125, y=.125, w=.75, h=.75, exclude=True)]
        self.cameras[0]["zones"] = True
        page = self.page
        page.set_viewport_size({"width": 1080, "height": 720})
        page.reload()
        page.click(".tile.ready:first-child")
        page.click("#edit")
        page.click("#include")
        page.keyboard.press("PageDown")
        self.assertEqual(page.inner_text("#zone-number"), "1/2")
        box = page.locator(".tile:visible canvas").bounding_box()
        cx = box["x"] + box["width"] / 2
        cy = box["y"] + box["height"] / 2 - box["width"] / 16
        page.mouse.move(cx - box["width"] / 8, cy)
        page.mouse.down()
        page.mouse.move(cx, cy)
        page.mouse.up()
        self.assertEqual(page.inner_text("#zone-number"), "1/2")
        page.mouse.click(cx, cy, button="right")
        page.click("#zone-edit")
        self.assertEqual(page.get_attribute(".tile:visible", "aria-label"), "Watch zone 1 of 1")
        page.keyboard.press("Control+z")
        page.click("#include")
        page.mouse.click(cx, cy)
        self.assertEqual(page.inner_text("#zone-number"), "2/2")
        page.click("#save")
        page.wait_for_selector("#save:text('Reload zones')")
        lower, upper = self.saved_zones[0]
        self.assertAlmostEqual(lower["x"], .375, places=4)
        self.assertEqual(upper, self.zones[1])

    def test_native_pause_survives_decode_recovery_and_retry(self):
        page = self.page
        self.video = synthetic_clip()
        self.events = [dict(id=None, start=0, end=8, duration=8, clips=[dict(id="test", start=0, end=8)])]
        page.route("**/clips/test/compatible", self.serve_video)
        page.click("#events-tab")
        page.wait_for_selector("#inspect-in:enabled")
        page.click(".event")
        video = page.locator("video")
        page.wait_for_function("() => !document.querySelector('video').paused")
        video.evaluate("""v => new Promise(resolve => {
            v.addEventListener("pause", resolve, {once: true});
            v.pause();
        })""")
        # Inject an error after playback starts so the test covers the
        # native controls, not just a format rejected at initial load.
        fail = """v => {
            Object.defineProperty(v, "error", {configurable: true, value: {code: MediaError.MEDIA_ERR_DECODE}});
            v.dispatchEvent(new Event("error"));
            delete v.error;
        }"""
        video.evaluate(fail)
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith("/compatible") && v.readyState >= 2;
        }""")
        self.assertTrue(video.evaluate("v => v.paused"))
        video.evaluate(fail)
        page.click("#retry-playback")
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith("/test") && v.readyState >= 2;
        }""")
        self.assertTrue(video.evaluate("v => v.paused"))
        video.evaluate("v => v.play()")
        video.evaluate(fail)
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith("/compatible") && !v.paused && v.readyState >= 2;
        }""")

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

    def test_motion_marks_follow_the_original_clip_across_overlaps_gaps_and_midnight(self):
        page = self.page
        cdp = page.context.new_cdp_session(page)
        cdp.send("Emulation.setTimezoneOverride", {"timezoneId": "America/Phoenix"})
        self.video = synthetic_clip()
        page.route("**/clips/*", self.serve_video)
        base = 1_797_145_194.375  # Dec 12 at 23:59:54.375 in Phoenix.

        def clip(name, offset, runs):
            return dict(id=name, start=base + offset, end=base + offset + 8, motion=runs)

        clips = [
            clip("first", 0, [[500, 1400], [3900, 4600], [7900, 7900]]),
            clip("second", 2, [[175, 875], [3700, 3800], [7625, 7875]]),
            clip("third", 10.2, [[0, 0], [1500, 2300], [6250, 6500]]),
        ]
        self.events = [dict(id=None, start=int(base), end=int(base) + 19, duration=18.2, clips=clips)]
        page.click("#events-tab")
        page.click("#inspect-in:enabled")
        page.select_option("#speed", "0.5")
        self.assertEqual(page.get_attribute("#motion-marks", "d").count("M"), 8)
        self.assertEqual(page.locator("#track-gaps span").count(), 1)
        for width, height in [(320, 568), (568, 320), (768, 1024), (1366, 768)]:
            page.set_viewport_size(dict(width=width, height=height))
            self.assertTrue(page.locator("#event-track").evaluate("""row => {
                const box = id => document.getElementById(id).getBoundingClientRect();
                const m = box("track-motion"), t = box("track"), nav = box("motion-nav");
                return m.top > t.bottom && m.left === t.left && m.width === t.width &&
                    m.bottom <= row.getBoundingClientRect().bottom && t.width >= 160 &&
                    t.right <= nav.left && nav.right <= innerWidth && nav.bottom <= innerHeight;
            }"""))
        rail = page.locator("#track").bounding_box()

        def hover(when):
            page.mouse.move(rail["x"] + rail["width"] * when / 18.2, rail["y"] + 2)
            return page.inner_text("#track-caption")

        self.assertIn("Dec 12", hover(1))
        self.assertIn("Dec 13", hover(5.7))
        self.assertIn("Motion", hover(5.7))
        self.assertIn("No recording", hover(10.1))
        self.assertNotIn("Motion", hover(10.1))

        def paused(name, when):
            page.wait_for_function("""([name, when]) => {
                const v = document.querySelector("video");
                return v.currentSrc.endsWith("/" + name) && v.readyState >= 2 && !v.seeking &&
                    v.paused && Math.abs(v.currentTime - when) < .01 && v.playbackRate === .5;
            }""", arg=[name, when])
            self.assertEqual(page.inner_text("#inspect-level"), "1.25×")

        page.click("#next-motion")
        paused("first", .5)
        page.click("#previous-motion")  # Wrap backwards.
        paused("third", 6.25)
        page.press("#timeline", "Shift+ArrowRight")
        paused("first", .5)
        page.keyboard.press("Shift+ArrowRight")
        paused("first", 3.9)
        # Manual seeks can intentionally land just before the same mark.
        page.locator("video").evaluate("v => v.currentTime = 3.79")
        paused("first", 3.79)
        # A decoder can land slightly before the requested frame. The next
        # jump still advances to the second clip, despite overlapping video.
        page.locator("video").evaluate("""v => {
            const time = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, "currentTime");
            Object.defineProperty(v, "currentTime", {
                configurable: true, get: time.get,
                set(t) { delete v.currentTime; window.requested = t; time.set.call(this, t - .11); }
            });
        }""")
        page.keyboard.press("Shift+ArrowRight")
        self.assertAlmostEqual(page.evaluate("window.requested"), 3.9)
        paused("first", 3.79)
        page.keyboard.press("Shift+ArrowRight")
        paused("second", 3.7)
        page.keyboard.press("Shift+ArrowRight")
        paused("first", 7.9)
        page.keyboard.press("Shift+ArrowRight")
        paused("second", 7.625)
        page.keyboard.press("Shift+ArrowRight")  # 200 ms gap splits nearby hits.
        paused("third", 0)
        page.keyboard.press("Shift+ArrowLeft")
        paused("second", 7.625)
        page.locator("video").evaluate("v => v.play()")
        page.click("#next-motion")
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith("/third") && !v.paused && v.currentTime > .05;
        }""")

    def test_motion_controls_follow_retention_refresh_and_camera_choice(self):
        self.video = synthetic_clip()
        page = self.page
        page.route("**/2/clips/test", self.serve_video)
        first = dict(id="test", start=0, end=8)
        gone = dict(id="missing", start=8, end=16, motion=[[500, 1250]])
        self.events = [dict(id=None, start=0, end=16, duration=16, clips=[first, gone])]
        page.click("#events-tab")
        page.click("#next-motion")
        page.wait_for_selector("#clips option:disabled", state="attached")
        self.assertFalse(page.is_visible("#motion-nav"))
        self.assertIsNone(page.get_attribute("#motion-marks", "d"))
        self.events = [dict(id=None, start=0, end=8, duration=8,
                            clips=[dict(first, motion=[[375, 375]])])]
        page.click("#refresh")
        page.wait_for_selector("#next-motion")
        self.assertFalse(page.is_visible("#previous-motion"))
        self.assertTrue(page.is_visible("#timeline"))
        page.press("#timeline", "Shift+ArrowLeft")
        page.wait_for_function("() => Math.abs(document.querySelector('video').currentTime - .375) < .01")
        self.events[0]["clips"] = [first]
        page.select_option("#camera", "2")
        page.wait_for_selector("#refresh:enabled")
        self.assertFalse(page.is_visible("#timeline"))
        self.assertFalse(page.is_visible("#motion-nav"))
        self.assertIsNone(page.get_attribute("#motion-marks", "d"))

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
        page.select_option("#speed", "0.5")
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
            self.assertEqual(video.evaluate("v => v.playbackRate"), .5)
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
        self.assertEqual(video.evaluate("v => v.playbackRate"), .5)

    def test_pending_refresh_preserves_pointer_and_keyboard_scrubs(self):
        self.video = synthetic_clip()
        clips = [dict(id="test", start=0, end=8), dict(id="next", start=8, end=16)]
        self.events = [dict(id=None, start=0, end=16, duration=16, clips=clips)]
        page = self.page
        page.route("**/clips/next", self.serve_video)
        page.click("#events-tab")
        page.click("#inspect-in:enabled")
        pending = []
        page.route("**/0/events", pending.append)
        rail = page.locator("#track").bounding_box()
        for keyboard, clip, time in [(False, "next", 4), (True, "test", 0)]:
            with page.expect_request("**/0/events"):
                page.click("#refresh")
            if keyboard:
                page.focus("#timeline")
                page.keyboard.down("Home")
            else:
                page.mouse.move(rail["x"] + rail["width"] * .75, rail["y"])
                page.mouse.down()
            with page.expect_response("**/0/events") as result:
                pending.pop().fulfill(json={"events": self.events})
            result.value.finished()
            page.evaluate("() => new Promise(requestAnimationFrame)")
            self.assertTrue(page.is_disabled("#refresh"))
            self.assertTrue(page.is_visible("#timeline.preview"))
            if keyboard:
                page.keyboard.up("Home")
            else:
                page.mouse.up()
            page.wait_for_selector("#refresh:enabled")
            page.wait_for_function("""([clip, time]) => {
                const v = document.querySelector("video");
                return v.currentSrc.endsWith("/" + clip) && v.paused && v.readyState >= 2 &&
                    !v.seeking && Math.abs(v.currentTime - time) < .05;
            }""", arg=[clip, time])
            self.assertEqual(page.inner_text("#inspect-level"), "1.25×")

    def test_playback_continues_from_nested_clip_into_earlier_tail_then_skips_gap(self):
        page = self.page
        clips = [dict(id="long", start=100, end=108),
                 dict(id="short", start=101, end=106),
                 dict(id="after", start=112, end=120)]
        self.events = [dict(id="a", start=100, end=120, duration=16, clips=clips)]
        long, short = synthetic_clip(), synthetic_clip(5)

        def video(route):
            self.video = short if route.request.url.endswith("/short") else long
            self.serve_video(route)

        page.route("**/clips/*", video)
        page.click("#events-tab")
        page.click("#next-clip:enabled")
        page.wait_for_function("""() => {
            const v = document.querySelector("video");
            return v.currentSrc.endsWith("/short") && !v.paused && v.currentTime > 0;
        }""")
        for target, offset in [("long", 6), ("after", 0)]:
            page.locator("video").evaluate("v => v.currentTime = v.duration - .1")
            page.wait_for_function("""([id, offset]) => {
                const v = document.querySelector("video");
                return v.currentSrc.endsWith("/" + id) && !v.paused && !v.seeking &&
                    v.currentTime >= offset && v.currentTime < offset + 1;
            }""", arg=[target, offset])

    def test_review_speed_preserves_pause_and_zoom_until_sign_out(self):
        self.video = synthetic_clip()
        clips = [dict(id="test", start=8, end=16), dict(id="middle", start=16, end=24)]
        self.events = [dict(id=None, start=8, end=24, duration=16, clips=clips),
                       dict(id=None, start=0, end=8, duration=8, clips=[dict(id="early", start=0, end=8)])]
        page = self.page
        page.route("**/clips/*", self.serve_video)
        requests = []
        page.on("request", lambda r: requests.append(r.url) if "/clips/" in r.url else None)
        page.click("#events-tab")
        page.click("#inspect-in:enabled")
        video = page.locator("video")
        speed = page.get_by_role("combobox", name="Playback speed")

        def rate(value):
            self.assertEqual(float(page.input_value("#speed")), value)
            self.assertEqual(video.evaluate("v => [v.playbackRate, v.defaultPlaybackRate]"), [value, value])

        rate(1)
        count = len(requests)
        for key, value in [("]", 2), ("]", 4), ("]", 4), ("Backspace", 1), ("[", .5), ("[", .25), ("[", .25)]:
            page.keyboard.press(key)
            rate(value)
        page.focus("#camera")
        page.keyboard.press("]")
        page.click("#jump")
        page.focus("#jump-time")
        page.keyboard.press("Backspace")
        page.click("#jump-cancel")
        rate(.25)
        self.assertTrue(video.evaluate("v => v.paused && v.currentTime === 0"))
        self.assertEqual(page.inner_text("#inspect-level"), "1.25×")
        self.assertEqual(len(requests), count)
        # A browser's native speed menu can include additional rates.
        video.evaluate("v => v.playbackRate = 1.25")
        page.wait_for_function("() => document.querySelector('#speed').value === '1.25'")
        rate(1.25)
        video.focus()
        page.keyboard.press("]")
        rate(2)
        self.assertEqual(speed.locator("option").count(), 5)
        speed.select_option("0.5")
        for width, height in [(320, 568), (568, 320), (1280, 720)]:
            page.set_viewport_size({"width": width, "height": height})
            self.assertTrue(speed.is_visible())
            self.assertTrue(page.locator(".media-bar").evaluate("""e => {
                const video = document.querySelector("video").getBoundingClientRect();
                return e.scrollWidth <= e.clientWidth && [...e.children].every(c => {
                    const box = c.getBoundingClientRect();
                    return box.top >= video.bottom && box.right <= innerWidth && box.bottom <= innerHeight;
                });
            }"""))
        for control, suffix in [("#next-clip", "/middle"), (".event:last-child", "/early")]:
            page.click(control)
            page.wait_for_function("""suffix => {
                const v = document.querySelector("video");
                return v.currentSrc.endsWith(suffix) && !v.paused && v.currentTime > 0;
            }""", arg=suffix)
            rate(.5)
        page.click("#live-tab")
        page.click("#events-tab")
        page.wait_for_selector("#inspect-in:enabled")
        rate(.5)
        page.click("#logout")
        page.wait_for_selector("#retry-logout")
        rate(1)

    def test_dense_timeline_keeps_progress_visible_and_captures_release(self):
        self.video = synthetic_clip()
        clips = [dict(id=str(i), start=8 * i, end=8 * i + 7.94, motion=[[0, 700]]) for i in range(512)]
        self.events = [dict(id=None, start=0, end=4096, duration=4096, clips=clips)]
        page = self.page
        page.set_viewport_size({"width": 320, "height": 568})
        page.route("**/clips/*", self.serve_video)
        page.click("#events-tab")
        page.wait_for_selector("#inspect-in:enabled")
        rail = page.locator("#track").bounding_box()
        gaps = page.locator("#track-gaps span")
        self.assertEqual(gaps.count(), 511)
        self.assertEqual(page.get_attribute("#motion-marks", "d").count("M"), 512)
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
        # The playhead can settle before the new clip's first decoded
        # frame enables zoom. A disabled control ignores the shortcut.
        page.wait_for_selector("#inspect-in:enabled")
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
            page.wait_for_function("() => document.querySelector('#inspect-level').textContent === '1.95×'")
            page.wait_for_function("() => document.querySelector('video').currentTime > 0.1")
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
