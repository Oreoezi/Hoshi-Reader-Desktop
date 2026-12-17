#!/usr/bin/env python3
"""Optional real-WebKit DOM regression tests (python3-gobject, WebKit2 4.1, a display).

Uses an ephemeral offscreen webview, never Hoshi's installed profile. Pointer and
compatibility mouse events are synthetic; physical touchscreen testing is still needed.
"""
import functools
import http.server
import json
from pathlib import Path
import sys
import threading

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("WebKit2", "4.1")
from gi.repository import GLib, Gtk, WebKit2

ROOT = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else Path(__file__).resolve().parent.parent
result = None

READER = """<!doctype html><meta charset="utf-8">
<style>body { margin: 30px; font: 28px sans-serif; } #word { display: inline-block; }</style>
<p><span id="word">日本語の辞書</span></p><a id="link" href="#next">次</a>
<img id="picture" class="block-img" width="300" height="300"
src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='300' height='300'%3E%3C/svg%3E">
<script>window.webkit = {messageHandlers: {
 textSelected: {postMessage: data => parent.postMessage({hoshi: 'selected', ...data}, '*')},
 selectionState: {postMessage() {}}
}};</script>
<script src="/src/reader/selection.js"></script>
<script src="/public/popup/touch.js"></script><script src="/src/reader/input.js"></script>
<script>hoshiInput.paginated = true; hoshiInput.setupImages();</script>
"""


class Handler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        if self.path.startswith("/reader-test.html"):
            self.reply(READER)
        elif self.path == "/public/popup/popup.html":
            # The production Linux custom protocol is not registered in this test browser.
            html = (ROOT / "public/popup/popup.html").read_text().replace(
                'const selectionUrl = hoshiSchemeUrl("book", "__hoshi/selection.js");',
                'const selectionUrl = "/src/reader/selection.js";',
            )
            self.reply(html)
        else:
            super().do_GET()

    def reply(self, text):
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(text.encode())

    def do_POST(self):
        global result
        result = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.reply("ok")
        GLib.idle_add(Gtk.main_quit)


server = http.server.ThreadingHTTPServer(
    ("127.0.0.1", 0), functools.partial(Handler, directory=str(ROOT))
)
threading.Thread(target=server.serve_forever, daemon=True).start()
view = WebKit2.WebView.new_with_context(WebKit2.WebContext.new_ephemeral())
view.get_settings().set_hardware_acceleration_policy(WebKit2.HardwareAccelerationPolicy.NEVER)
view.get_settings().set_enable_webgl(False)
window = Gtk.OffscreenWindow()
window.set_default_size(1100, 850)
window.add(view)
window.show_all()
page = "/index.html" if len(sys.argv) > 1 else "/tests/webkit-touch.html"
view.load_uri(f"http://127.0.0.1:{server.server_port}{page}")


def timeout():
    global result
    result = {"error": "WebKit test timed out"}
    Gtk.main_quit()
    return False


GLib.timeout_add_seconds(45, timeout)
Gtk.main()
window.destroy()
server.shutdown()
print(json.dumps(result, ensure_ascii=False, indent=2))
raise SystemExit(0 if result and not result.get("error") else 1)
