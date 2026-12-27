# noVNC in Itda

`novnc.min.js` is [noVNC](https://github.com/novnc/noVNC) 1.7.0 (MPL-2.0), bundled with
esbuild by `scripts/build-novnc.sh`, with `core/decoders/zrle.js` and `core/decoders/raw.js` replaced by
the versions in `novnc-src/`. The checked `scripts/patch-novnc.py` transformation preserves all ExtendedDesktopSize screen records and emits geometry events. It also declares noVNC's 16×16 H.264 test frame at its own size in the browser's H.264 check (upstream configures 1920×1080, which Chrome on macOS rejects for that frame though it decodes real 1080p video, so noVNC never asked for H.264 there); the check itself is unchanged. `novnc-src/itda.js` exposes the pinned viewport/absolute-pointer adapter, a frame version and Keyboard for sibling views; the viewer imports the bundle explicitly before it boots. It also adds the QEMU Audio extension (pseudo-encoding -259, listed only while the viewer turns sound on) and plays the PCM with `novnc-src/audio.js` (Web Audio buffers on a short jitter lead; no AudioWorklet, which plain HTTP doesn't allow); `scripts/audio-e2e.mjs` checks it, `scripts/audio-player-test.mjs` checks that the last of the player's stop and resume wins in both Chromium's and WebKit's order, and `scripts/audio-reconnect-e2e.mjs` renders a split, paused and reconnected stream offline and compares it with what was sent. It also notes a Mac's own Screen Sharing by its RFB 003.889 version (`itdaApple`), to which the viewer sends no copied text; `scripts/viewer-mac-clipboard-e2e.mjs` checks it. One audio context serves the page's connections in turn, so the viewer's own reconnect (no click) keeps the sound.

After a decoder error the viewer asks the server for a key frame (a full update request, at most one a second), and after four failures in half a minute lists no H.264 any more; `scripts/h264-decode-error-e2e.mjs` checks both.

## Why

noVNC's ZRLE decoder asks pako for one byte at a time for every palette index and run length
(`inflate(1)`), which never reaches pako's fast path, and draws every 64×64 tile with its own
`putImageData`. Itda's servers send ZRLE with palette tiles, so text and UI screens decoded
slowly: a full 1080p text frame took about 73 ms in WKWebView (the Mac app's windows).

The replacement inflates a rectangle's data in one call (it ends with a sync flush), decodes
it flat into one RGBA buffer and draws the rectangle once. On recorded 1080p streams it gives
pixel-identical output; per 10 frames in node: text 851 → 75 ms, UI 553 → 32 ms, RLE text
671 → 165 ms. It also has the palette index bound check of noVNC PR #2099 (`>=`).

## Updating noVNC

Change `VERSION` in `scripts/build-novnc.sh`, compare upstream's `core/decoders/zrle.js`
with the one this replaced (1.7.0) for changes worth carrying over, review the checked patch and adapter against the new RFB/Display internals, and run the script. Then run `node scripts/monitors-e2e.mjs` and `node scripts/cu-e2e.mjs` before shipping.

## Scroll and burst responsiveness

`interaction.js` shares wheel delta accumulation between the owner and monitor windows.
The adapter sends each event's complete press/release pairs in one WebSocket packet,
without a timer or a queued scroll tail. Excess whole clicks above the per-event cap are
discarded; fractional deltas expire after an idle gesture. Ordinary mouse moves and keys
still use noVNC's original path.

Raw decoding draws up to 128 available scanlines at once instead of one canvas operation
per row, preserving partial-line buffering, 8-bit conversion and opaque alpha. The RFB
receive loop yields between protocol messages after an 8 ms work budget; one large
rectangle can still take longer. Updates, CopyRect and fence ordering are preserved.

Run `node scripts/raw-decoder-test.mjs`, `node scripts/cu-e2e.mjs`, and
`MAC_FIXTURE=1 node scripts/monitors-e2e.mjs` (Playwright) after changes. The latter checks
wheel packet counts/coordinates, remote Mac shortcut key pairs, view-only suppression,
fragmented Raw pixels and a 12-frame burst under CPU throttling. Synthetic checks do not
measure the frame rate or latency of a user's real Mac server/network.
