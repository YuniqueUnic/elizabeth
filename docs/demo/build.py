"""Build the bilingual room walkthrough using only the Python standard library."""

import argparse
import json
import os
import shutil
from html import escape
from pathlib import Path
from string import Template
from urllib.parse import urlsplit

SOURCE = Path(__file__).resolve().parent
PUBLIC = SOURCE.parents[1] / "web" / "public"

LABELS = {
    "en": {
        "chapters_label": "Walkthrough",
        "language_label": "Language",
        "skip": "Skip to walkthrough",
        "full_size": "Full-size screenshot",
        "start": "Start walkthrough",
        "next": "Next",
        "restart": "Back to overview",
        "live": "Open live instance",
        "install": "Install Elizabeth",
        "readme": "README.en.md",
    },
    "zh": {
        "chapters_label": "导览章节",
        "language_label": "语言",
        "skip": "跳到导览",
        "full_size": "查看原图",
        "start": "开始导览",
        "next": "下一步",
        "restart": "返回房间概览",
        "live": "打开在线实例",
        "install": "安装 Elizabeth",
        "readme": "README.md",
    },
}


def build(output: Path, live_url: str = "") -> None:
    live_url = live_url.strip()
    if live_url:
        url = urlsplit(live_url)
        if url.scheme != "https" or not url.hostname or url.username is not None:
            raise ValueError(
                "ELIZABETH_DEMO_URL must be an absolute HTTPS URL without credentials"
            )

    pages = json.loads((SOURCE / "guide.json").read_text(encoding="utf-8"))
    template = Template((SOURCE / "page.html").read_text(encoding="utf-8"))
    assets = output / "assets"
    assets.mkdir(parents=True, exist_ok=True)
    for source in (
        SOURCE / "style.css",
        PUBLIC / "elizabeth-logo.png",
        PUBLIC / "favicon.ico",
    ):
        shutil.copyfile(source, assets / source.name)

    for lang, labels in LABELS.items():
        directory = output if lang == "en" else output / lang
        directory.mkdir(exist_ok=True)
        root = "" if lang == "en" else "../"
        for i, page in enumerate(pages):
            filename = page["page"] + ".html"
            screenshot = f"{page['image']}-{lang}.png"
            shutil.copyfile(SOURCE.parent / "images" / screenshot, assets / screenshot)
            chapter_links = []
            for chapter in pages:
                current = ' aria-current="page"' if chapter is page else ""
                chapter_links.append(
                    f'<li><a href="{chapter["page"]}.html"{current}>{escape(chapter[lang]["nav"])}</a></li>'
                )
            en_page = root + filename
            zh_page = root + "zh/" + filename
            languages = []
            for code, label, link in (
                ("en", "English", en_page),
                ("zh", "中文", zh_page),
            ):
                current = ' aria-current="page"' if lang == code else ""
                languages.append(
                    f'<a lang="{code}" hreflang="{code}" href="{link}"{current}>{label}</a>'
                )
            following = pages[(i + 1) % len(pages)]
            next_label = f"{labels['next']} · {following[lang]['nav']}"
            if i == 0:
                next_label = labels["start"]
            elif i == len(pages) - 1:
                next_label = labels["restart"]
            live_link = (
                f'<a class="live" href="{escape(live_url, quote=True)}">{labels["live"]} ↗</a>'
                if live_url
                else ""
            )
            copy = {key: escape(text) for key, text in page[lang].items()}
            html = template.substitute(
                **labels,
                **copy,
                lang=lang,
                root=root,
                en_page=en_page,
                zh_page=zh_page,
                chapter_links="\n".join(chapter_links),
                language_links="\n".join(languages),
                image=root + "assets/" + screenshot,
                open_full=f"{labels['full_size']} — {copy['alt']}",
                next_page=following["page"] + ".html",
                next_label=escape(next_label),
                live_link=live_link,
                manual="https://github.com/YuniqueUnic/elizabeth/blob/main/"
                + labels["readme"],
            )
            (directory / filename).write_text(html, encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "output", type=Path, help="directory to hold the Pages artifact"
    )
    args = parser.parse_args()
    try:
        build(args.output, os.environ.get("ELIZABETH_DEMO_URL", ""))
    except ValueError as error:
        parser.error(str(error))
