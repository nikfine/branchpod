"""Offline checks for the inline Markdown links and skill format used here."""

import os
from pathlib import Path
import posixpath
import re
import subprocess
from urllib.parse import unquote, urlsplit

from ci import is_doc, SKILL


def check_skill(text):
    start, metadata, body = text.split('---\n', 2)
    if (start or not re.search(r'^name: branchpod$', metadata, re.M)
            or not re.search(r'^description: +\S', metadata, re.M) or not body.strip()):
        raise ValueError('Expected branchpod skill name, description and instructions')


def check_links(files, pages):
    anchors = {}
    for path, text in pages.items():
        headings = re.findall(r'^#{1,6} +(.+)$', text, re.M)
        anchors[path] = {re.sub(r'[^\w -]', '', h.lower()).replace(' ', '-') for h in headings}

    for path, text in pages.items():
        for link in re.findall(r'\]\(\s*([^\s)]+)', text):
            url = urlsplit(link)
            if url.scheme or url.netloc:
                continue
            target = path
            if url.path:
                target = posixpath.normpath(posixpath.join(posixpath.dirname(path), unquote(url.path)))
                target = target.lstrip('/')
            if target not in files or (url.fragment and target in anchors
                                       and unquote(url.fragment) not in anchors[target]):
                raise ValueError(f'{path!r}: broken local link {link!r}')


if __name__ == '__main__':
    tracked = subprocess.check_output(['git', 'ls-files', '-z'])
    files = set(os.fsdecode(tracked).removesuffix('\0').split('\0'))
    pages = {}
    for path in filter(is_doc, files):
        if Path(path).is_symlink():
            raise ValueError(f'Expected a regular Markdown file: {path!r}')
        pages[path] = Path(path).read_text(encoding='utf-8')
    check_links(files, pages)
    if os.environ.get('CHECK_SKILL', 'true') == 'true':
        check_skill(pages[SKILL + 'branchpod/SKILL.md'])
