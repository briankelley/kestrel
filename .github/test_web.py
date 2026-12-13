"""Offline checks for the markup used by the built-in companion."""
import re
import unittest
from collections import Counter
from html.parser import HTMLParser
from pathlib import Path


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
        web = Path(__file__).resolve().parents[1] / "web"
        cls.markup = Markup()
        cls.markup.feed((web / "index.html").read_text(encoding="utf-8"))
        cls.markup.close()
        cls.script = (web / "kestrel.js").read_text(encoding="utf-8")

    def test_unique_ids_across_icons_and_controls(self):
        self.assertFalse([k for k, n in self.markup.ids.items() if n != 1])

    def test_icons_labels_and_literal_script_lookups_resolve(self):
        lookups = set(re.findall(r'\$\("([^"]+)"\)', self.script))
        self.assertIn("refresh", lookups)
        self.assertFalse((self.markup.links | lookups) - self.markup.ids.keys())

    def test_no_inline_handlers_or_styles_blocked_by_content_policy(self):
        self.assertEqual(self.markup.inline, [])


if __name__ == "__main__":
    unittest.main()
