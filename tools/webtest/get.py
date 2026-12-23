"""Save a page and its style sheets for webtest:  python get.py URL DIR"""
import gzip
import html.parser
import os
import sys
import urllib.parse
import urllib.request

UA = "Mozilla/5.0 (compatible; page-saver/1.0)"


def get(url):
    r = urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": UA, "Accept-Encoding": "gzip"}), timeout=20)
    d = r.read()
    return r.geturl(), gzip.decompress(d) if d[:2] == b"\x1f\x8b" else d


class Links(html.parser.HTMLParser):
    def __init__(self):
        super().__init__()
        self.css = []

    def handle_starttag(self, tag, attrs):
        a = dict(attrs)
        if tag == "link" and "stylesheet" in (a.get("rel") or "").lower().split():
            self.css.append(a.get("href") or "")


url, d = sys.argv[1], sys.argv[2]
os.makedirs(d, exist_ok=True)
url, page = get(url)
open(os.path.join(d, "page.html"), "wb").write(page)
p = Links()
p.feed(page.decode("utf-8", "replace"))
for i, h in enumerate(p.css):
    try:
        body = get(urllib.parse.urljoin(url, h))[1]
    except Exception as e:
        print("css", i, e)
        body = b""
    open(os.path.join(d, f"{i}.css"), "wb").write(body)
print(url, len(page), "bytes,", len(p.css), "style sheets")
