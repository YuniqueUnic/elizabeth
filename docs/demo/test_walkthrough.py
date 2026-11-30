import tempfile
import unittest
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import urlsplit

from build import build


class Page(HTMLParser):
    def __init__(self, path):
        super().__init__()
        self.elements = []
        self.feed(path.read_text(encoding="utf-8"))

    def handle_starttag(self, tag, attrs):
        self.elements.append((tag, dict(attrs)))

    def attributes(self, tag, **matches):
        return [
            attrs
            for name, attrs in self.elements
            if name == tag
            and all(attrs.get(key) == value for key, value in matches.items())
        ]


class Walkthrough(unittest.TestCase):
    def test_a_visitor_can_follow_every_chapter_change_language_and_open_the_real_image(
        self,
    ):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve() / "elizabeth"
            build(root)
            for locale in ("en", "zh"):
                directory = root if locale == "en" else root / "zh"
                path = directory / "index.html"
                for name in ("index", "create", "share", "invite", "permissions"):
                    self.assertEqual(path, directory / f"{name}.html")
                    page = Page(path)
                    self.assertTrue(page.attributes("html", lang=locale))
                    self.assertFalse(page.attributes("a", **{"class": "live"}))
                    for tag, attr in (("a", "href"), ("link", "href"), ("img", "src")):
                        for node in page.attributes(tag):
                            link = urlsplit(node[attr])
                            if link.scheme or not link.path:
                                continue
                            self.assertFalse(link.path.startswith("/"), node[attr])
                            target = (directory / link.path).resolve()
                            self.assertTrue(
                                target.is_relative_to(root) and target.is_file(), target
                            )
                    other = "zh" if locale == "en" else "en"
                    alternate = (
                        directory / page.attributes("a", hreflang=other)[0]["href"]
                    ).resolve()
                    self.assertEqual(alternate.name, path.name)
                    self.assertTrue(Page(alternate).attributes("html", lang=other))
                    image = page.attributes("a", **{"class": "screen"})[0]["href"]
                    self.assertTrue(image.endswith(f"-{locale}.png"))
                    self.assertTrue(page.attributes("img", src=image)[0]["alt"])
                    asset = directory / image
                    self.assertEqual(
                        asset.read_bytes(),
                        (
                            Path(__file__).resolve().parents[1] / "images" / asset.name
                        ).read_bytes(),
                    )
                    path = (
                        directory / page.attributes("a", **{"class": "next"})[0]["href"]
                    )
                self.assertEqual(path, directory / "index.html")

    def test_an_operator_can_publish_and_remove_the_optional_live_link_on_a_rebuild(
        self,
    ):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "elizabeth"
            instance = "https://example.org/rooms/live?group=a&view=editor"
            build(root, instance)
            pages = list(root.rglob("*.html"))
            self.assertEqual(len(pages), 10)
            for path in pages:
                self.assertEqual(
                    Page(path).attributes("a", **{"class": "live"})[0]["href"], instance
                )
            for invalid in (
                "http://example.org",
                "/relative",
                "https://operator@example.org",
            ):
                with self.assertRaisesRegex(ValueError, "absolute HTTPS URL"):
                    build(root, invalid)
            self.assertEqual(
                Page(root / "index.html").attributes("a", **{"class": "live"})[0][
                    "href"
                ],
                instance,
            )
            build(root)
            for path in pages:
                self.assertFalse(Page(path).attributes("a", **{"class": "live"}))
