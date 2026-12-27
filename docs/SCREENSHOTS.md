# Public screenshots and documentation

README.md, README.ko.md, the landing page (`docs/index.html`) and getting-started guide (`docs/start.html`) share images in `docs/img/`. Update both languages when changing a feature or prerequisite. The app's help center lives in `web/help.js`, with images in `web/help/`.

## Recreate the images

The captures use the current product frontend, fictional device names, reserved example addresses and in-memory file responses. They do not connect to devices, use saved accounts, grant permissions or invoke native file transfers. A Mac/Windows user agent selects the product's actual platform layout; this is not a photograph of a running Windows native window. On a non-Windows capture host, the Windows icon font is replaced by the app's SVG fallback.

Install the Playwright dependencies described in [CONTRIBUTING.md](../CONTRIBUTING.md), then run from the repository root:

```sh
node scripts/site-capture.mjs
# Also refresh the shared app-help images (requires cwebp):
node scripts/site-capture.mjs --help-images
# The same in English: help images into web/help/en/ (site captures go to a scratch folder):
CAPTURE_LANG=en node scripts/site-capture.mjs --help-images
```

The help center shows `web/help/en/` images when the app is in English. `phone-view.webp` has no words and serves both languages; it is also the remote screen behind the captured key sheet (`phone-keys`).

After replacing a landing or guide screenshot, refresh its responsive previews with `cwebp`. Keep the PNGs for enlargement. Run from the repository root.

```sh
for theme in light dark; do
  for width in 720 1440; do
    cwebp -q 90 -m 6 -sharp_yuv -resize "$width" 0 "docs/img/home-$theme.png" -o "docs/img/home-$theme-$width.webp"
  done
done
for width in 770 1100; do
  cwebp -q 90 -m 6 -sharp_yuv -resize "$width" 0 docs/img/editor.png -o "docs/img/editor-$width.webp"
done
for width in 260 520 780; do
  cwebp -q 90 -m 6 -sharp_yuv -resize "$width" 0 docs/img/phone-list.png -o "docs/img/phone-list-$width.webp"
done
```

`PLAYWRIGHT` can point to an existing Playwright `index.mjs`, `CHROMIUM` to a browser executable, and `CAPTURE_DIR` to an alternative output directory. The script checks that nearby devices are present, columns retain ancestors, gallery preview loads and the Windows toolbar icon is sized correctly. It generates light/dark images, whole-window overviews at 2× density, readable file details, mobile variants and the social preview. Keep overview images uncropped; use the existing responsive detail crops where the landing page needs readable controls on a small screen.

The baseline capture set was refreshed on 2026-10-24 from the product frontend at `03d832b7` on `main`, including the accessibility contrast and file-navigation updates. Re-running the capture on 2026-11-10 at v1.0.22 produced identical images. The help-center images use the same capture set, plus the account editor, the phone sign-in and the key sheet (2026-11-12, Korean and English). The 2026-12-02 refresh captures the updated Nearby screen from the frontend at `b2fee68` for the website, READMEs and Korean and English in-app help. These captures identify the frontend source used to generate them. Screenshots omit the app version so a docs-only or release version bump does not make otherwise current UI images obsolete. Recreate them after changes to tabs, commands, navigation, device cards, account editing or sharing. Do not label fictional data as a live connection or use captures as proof of native transfer/permission behavior.

## The connection scene

`live-mac-*` and `live-phone-*` (landing hero) and `live-ko.png` / `live-en.png` (README) are real captures, not renders. On 2026-12-27 a macOS 27.3 test machine with a made-up document open was viewed through Itda's web viewer (1.0.44) in a phone-size Chromium window, using **Actual size**. The laptop picture is a screenshot of that machine cropped below its menu bar and above the Dock. The device frames, the menu bar text, the clock and the browser address (a reserved example address) are drawn by the page. To retake them, use a test account and a document you wrote, and keep names, addresses and other windows out of view.

## Recreate the film

The landing film (`docs/media/itda-film.mp4`, `.webm`, `itda-film-poster.jpg`; README poster) is rendered, not recorded. `scripts/film/plates.mjs` captures the real frontend with the same fictional devices, a made-up remote desktop (`scripts/film/desktop.html`) streamed by a synthetic RFB server, and records where controls are; `scripts/film/stage.html` lays the plates out on a timeline (camera, sticker captions, transitions) where every frame is a function of its time; ffmpeg encodes. It touches no device, account or user data. Render on macOS (the captions use the system font) with ffmpeg installed:

```sh
node scripts/film/render-film.mjs                    # plates + film → docs/media/ (about 3 minutes)
node scripts/film/render-film.mjs --preview 4,9.5    # stills + contact sheet in $TMPDIR/itda-film
node scripts/film/render-film.mjs --reuse-plates     # re-cut without recapturing
```

The current film was rendered on 2026-12-02 from the Nearby changes at `b2fee68`. Re-render after UI changes to the home, nearby devices, viewer toolbar, files window or phone viewer, then check the contact sheet and a 1-second grid of the encoded MP4 before committing. Captions are English. Targets: 34 s, 1920×1080, 30 fps, MP4 under 6 MB.

Refresh the web poster after regenerating the film. The README uses the JPEG.

```sh
cwebp -q 90 -m 6 -sharp_yuv -resize 1440 0 docs/media/itda-film-poster.jpg -o docs/media/itda-film-poster.webp
```

## Check the result

Run the layout check against the checkout:

```sh
node scripts/site-check.mjs
```

This checks 40 landing/guide combinations across five widths, light/dark themes and Korean/English, including image loading, overflow, platform tabs, enlargement and keyboard focus on the file-browser and troubleshooting shortcuts. QA images go to the temporary directory `itda-landing-qa`; use `SCREENSHOT_DIR` to override it. `SITE_URL` can target the published site for the same checks.

Visually review desktop/mobile layouts and both file-browser platforms. Confirm that the product controls remain legible, whole-window views preserve context, device frames do not distort images and enlargement opens the matching platform. Bump an image URL's existing cache revision when replacing its content.

## Maintain descriptions

Check current source and release behavior before describing an option as supported. In particular, distinguish built-in Screen Sharing from Itda's optional Mac high-performance server; remote permissions from local permissions; saved Retina preference from active shared capture; and SFTP copies from optional rsync deltas. Keep dated measurement reports as historical evidence, with their limits, rather than rewriting them as current universal performance claims.
