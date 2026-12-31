"""Reject vulnerabilities and changes to the reviewed set of RustSec warnings."""
import json
import re
import sys
import unittest
from pathlib import Path

# Exact warnings only. Remove each entry in the change that retires it.
# No vulnerability can be excluded here, even if a warning is reclassified.
KNOWN = set()


def yank_message(package):
    # A local audit may see a different registry index. Only include a bounded
    # crate name and plain numeric release in the CI log, never raw report text.
    if isinstance(package, dict):
        name, version = package.get("name"), package.get("version")
        if (isinstance(name, str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}", name)
                and isinstance(version, str) and re.fullmatch(r"[0-9]{1,20}(?:\.[0-9]{1,20}){2}", version)):
            return f"Yanked package {name} {version} in Cargo.lock. Update the locked version."
    return "Yanked package in Cargo.lock. Run cargo audit to identify it."


def verify(report, known=KNOWN):
    findings = report["vulnerabilities"]
    if findings["count"] != 0 or findings["list"]:
        raise ValueError("A dependency has a known vulnerability")
    if report["settings"]["ignore"] or not report["lockfile"]["dependency-count"]:
        raise ValueError("Expected an unfiltered, nonempty scan")
    warnings = set()
    for kind, entries in report["warnings"].items():
        for entry in entries:
            # A yanked crate can have no associated RustSec advisory.
            if kind == "yanked":
                raise ValueError(yank_message(entry.get("package")))
            advisory = entry.get("advisory")
            identifier = advisory.get("id") if isinstance(advisory, dict) else None
            if not isinstance(identifier, str) or not identifier.strip():
                raise ValueError("Warning without an advisory ID. Run cargo audit to review it.")
            package = entry["package"]
            warnings.add((kind, identifier, package["name"], package["version"]))
    if warnings != known:
        # Never echo arbitrary lockfile strings into workflow commands or Markdown.
        new = sorted({w[1] for w in warnings - known if re.fullmatch(r"RUSTSEC-\d{4}-\d+", w[1])})
        raise ValueError(f"Review changed RustSec warnings. New IDs {new}, retired {len(known - warnings)}. "
                         "Run cargo audit and remove any obsolete entries.")
    return sorted(warnings)


def summary(warnings):
    print("### Dependency review\n")
    if not warnings:
        print("No RustSec vulnerabilities or warnings.")
        return
    print("No RustSec vulnerabilities. Existing warnings remain open.\n")
    for kind, advisory, name, version in warnings:
        print(f"- {name} {version} ({kind}) [{advisory}](https://rustsec.org/advisories/{advisory}.html)")


class PolicyTests(unittest.TestCase):
    example = {("unsound", "RUSTSEC-0000-0001", "example", "1.0.0")}

    def setUp(self):
        self.report = {"warnings": {}, "settings": {"ignore": []}, "lockfile": {"dependency-count": 4},
                       "vulnerabilities": {"count": 0, "list": []}}
        for kind, advisory, name, version in self.example:
            self.report["warnings"].setdefault(kind, []).append(
                {"advisory": {"id": advisory}, "package": {"name": name, "version": version}})

    def test_clean_dependency_tree(self):
        self.report["warnings"] = {}
        self.assertEqual(verify(self.report), [])

    def test_retired_desktop_warnings_are_rejected(self):
        for kind, advisory, name, version in (
            ("unsound", "RUSTSEC-2024-0429", "glib", "0.18.5"),
            ("unmaintained", "RUSTSEC-2024-0370", "proc-macro-error", "1.0.4"),
            ("unmaintained", "RUSTSEC-2024-0436", "paste", "1.0.15"),
        ):
            with self.subTest(package=name):
                self.report["warnings"] = {kind: [
                    {"advisory": {"id": advisory}, "package": {"name": name, "version": version}}
                ]}
                self.assertRaises(ValueError, verify, self.report)

    def test_known(self):
        verify(self.report, self.example)

    def test_reclassified(self):
        self.report["vulnerabilities"] = {"count": 1, "list": [self.report["warnings"]["unsound"][0]]}
        self.assertRaises(ValueError, verify, self.report, self.example)

    def test_other_version(self):
        self.report["warnings"]["unsound"][0]["package"]["version"] = "0.0.0"
        self.assertRaises(ValueError, verify, self.report, self.example)

    def test_new_warning(self):
        self.assertRaises(ValueError, verify, self.report, set())

    def test_stale_exception(self):
        self.report["warnings"].pop("unsound")
        self.assertRaises(ValueError, verify, self.report, self.example)

    def test_filtered(self):
        self.report["settings"]["ignore"] = ["RUSTSEC-0000-0000"]
        self.assertRaises(ValueError, verify, self.report, self.example)

    def test_yanked_package_alongside_known_warnings(self):
        package = {"name": "field-offset", "version": "0.3.6"}
        for advisory in (None, {"id": "RUSTSEC-0000-0002"}):
            with self.subTest(advisory=advisory):
                self.report["warnings"]["yanked"] = [{"advisory": advisory, "package": package}]
                with self.assertRaises(ValueError) as error:
                    verify(self.report, self.example)
                self.assertEqual(str(error.exception),
                                 "Yanked package field-offset 0.3.6 in Cargo.lock. Update the locked version.")

    def test_yank_diagnostic_omits_untrusted_package_text(self):
        for package in (None, {}, {"name": "example"}, {"name": 1, "version": "1.0.0"},
                        {"name": "example", "version": 1},
                        {"name": "x" * 65, "version": "1.0.0"},
                        {"name": "example\n::warning::text", "version": "1.0.0"},
                        {"name": "example", "version": "1.0.0\n"},
                        {"name": "example", "version": "1.0.\uff10"},
                        {"name": "example", "version": "1.0.0::warning::text"},
                        {"name": "example", "version": "1.0." + "9" * 21}):
            with self.subTest(package=package):
                self.report["warnings"]["yanked"] = [{"advisory": None, "package": package}]
                with self.assertRaises(ValueError) as error:
                    verify(self.report, self.example)
                self.assertEqual(str(error.exception), "Yanked package in Cargo.lock. Run cargo audit to identify it.")

    def test_missing_advisory_id(self):
        entry = self.report["warnings"]["unsound"][0]
        for advisory in (None, {}, {"id": ""}, {"id": 1}):
            with self.subTest(advisory=advisory):
                entry["advisory"] = advisory
                with self.assertRaisesRegex(ValueError, "Warning without an advisory ID"):
                    verify(self.report, self.example)


if __name__ == "__main__":
    if sys.argv[1:] == ["--test"]:
        unittest.main(argv=sys.argv[:1])
    else:
        report = json.loads(Path(sys.argv[1]).read_text())
        try:
            summary(verify(report))
        except ValueError as error:
            sys.exit(str(error))
