# Paginated touchscreen controls

- Swipe horizontally to turn pages. Vertical text follows the existing **Reverse
  page navigation in vertical mode** preference; horizontal text uses left-swipe
  for next and right-swipe for previous.
- Tap a word using the existing **Scan on click** setting. A second tap on the
  selected word or a tap on the background dismisses its popup when that option
  is enabled. Touch taps follow the same setting as mouse clicks.
- Tap words inside definitions for nested lookups. Definitions still scroll
  vertically; buttons, dictionary links, kanji actions and book images remain usable.
- Pen tips also support taps/swipes. Mouse/keyboard controls remain unchanged.
- Controls grow to at least 44 CSS pixels on devices reporting a coarse pointer,
  including hybrid mouse/touch laptops.

No reading-mode setting is changed. Swipes are enabled only in paginated mode.
Horizontal swipes are separate from tap/click lookup: the browser's compatibility
mouse events still reach the original handlers. Drags, multitouch and long presses
do not turn pages. Native long-press selection/context handling remains available,
subject to the existing reader's context-menu behavior.

## Memory changes

The library's dictionary pane is created on first use, not invisibly at startup.
Once visited it stays mounted while switching library views, retaining query,
results and navigation history. Opening a book retains the existing lifecycle.

The image gallery mounts no image views or thumbnails while closed. While open,
only the active and immediate neighboring full-resolution views exist; thumbnail
images remain lazy-loaded. Distant images lose their zoom state; reopening the
gallery resets zoom but retains the selected image. Clipboard copies also close
their temporary decoded bitmap after drawing it.

These changes avoid unnecessary work/retention; they are not a RAM cap. WebKit may
retain freed allocations or decoded-image caches. Dictionary data, font caches,
transcription and the browser engine still have memory costs. Compare the same
book and actions across fresh sessions, using process-tree **PSS** rather than
adding RSS (which double-counts shared pages). The earlier ~558 MiB PSS reading
was a whole running session, not a controlled before/after baseline.

## Checks

```sh
node --test tests/touch.test.mjs
pnpm check
# Optional: requires Python GI, GTK 3, WebKit2 4.1 and an X11/Xwayland display.
GDK_BACKEND=x11 python3 tests/webkit-touch.py
# Compile the production gallery/dictionary mount markup with test stubs,
# then check cleanup/state retention in the same ephemeral browser.
node tests/build-memory-test.mjs
GDK_BACKEND=x11 python3 tests/webkit-touch.py /tmp/opencode/hoshi-memory-fixture
```

The browser tests use an ephemeral offscreen profile. Pointer and compatibility
mouse events are synthetic: physical touchscreen, scaling and pen behavior still
need testing on the actual laptop. Existing library/profile data is not used.
