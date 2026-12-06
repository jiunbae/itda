# Native iOS browser QA on the test phone

Status: **runs on the physical test phone** (iPhone 12 Pro, iOS 27.2.1, Korean UI) against a
fictional gateway. Six XCUITest cases drive MobileSafari with the phone's own keyboard and
touch. The Simulator stays build-only (`build-only.sh`): its pasteboard may sync with the Mac.

```sh
# On the Mac the phone is cabled to, in its GUI session (the signing keychain), holding
# /tmp/testphone.lock. Phone and Mac on the same Wi-Fi.
bash scripts/mobile-native/device-run.sh <udid> <mac-lan-ipv4> <team-id> \
  CODE_SIGN_STYLE=Manual CODE_SIGN_IDENTITY=<sha1> PROVISIONING_PROFILE_SPECIFIER=<profile> \
  -- [test names]
```

Over plain ssh the login keychain is locked (`errSecInternalComponent`); run the command from
a Terminal in the GUI session (`open -g -a Terminal script.command`). The profile must be a
wildcard development profile that lists the phone.

## What runs

`device-run.sh` builds once, then for each test starts a fresh `device-fixture.mjs` on the
Mac's private-LAN address, runs the test, reads the fixture's receiver log and checks it with
`check-receiver.mjs`. The fixture serves the real `web/viewer` and i18n assets with a
fictional PIN API (`fixture.mjs`, modelled on `src/gateway.rs`) and a magenta 640×480 RFB
receiver (`rfb-fixture.mjs`) that records pointer and key events. It binds only loopback or
one private IPv4 address, never a wildcard.

The test runner never opens a network connection itself (iOS would ask for Local Network
access). Tests act and check what the phone shows; the session-expiry control is a
token-protected link opened in Safari; the receiver is checked on the Mac afterwards.

| Test | Phone action | Checked |
| --- | --- | --- |
| `testSecurityContextObservationOnly` | Open a capability page over LAN HTTP | `isSecureContext` false, no Clipboard API (screenshot) |
| `testPINErrorRecoveryAndExpiredSession` | Wrong PIN, right PIN, session expired, PIN again | Error text with the Share page hint; host list; receiver `[401, 200, 200]` |
| `testPINLockoutWaitAndRecovery` | Five wrong PINs, sixth refused, wait it out, right PIN | Countdown, disabled button, re-enabled; receiver `[401×5, 429, 200]` |
| `testNativeTouchAndSoftwareKey` | Tap a located point on the remote frame; `a` on the software keyboard | Down→up at that framebuffer point (±4 px); one `a` |
| `testKoreanKeyboard` | 2-set Korean keyboard: ㅎ ㅏ ㄴ ㄱ ㅡ ㄹ, space | The remote ends with exactly "한글 " |
| `testReturningFromBackground` | Home screen for 30 s, back to Safari, tap | Toolbar and frame come back; a live connection gets the tap |

## Findings (2026-12-07)

- **Wrong PIN swallowed the next one (fixed).** After a wrong PIN the viewer selected the
  field. On the phone the submit tap had closed the keyboard, so the selection was lost and
  the six old digits filled the 6-digit field: a new PIN typed after tapping the field did
  not appear. The viewer now clears and focuses the field. Before the fix the device PIN
  tests failed 3 of 4 runs; after it they passed in every run.
- **Korean input arrives as replacements.** iOS Safari fires no composition events for the
  Korean keyboard; it replaces the syllable being built. 한글 + space reaches the remote as
  11 key presses: ㅎ ⌫ 하 ⌫ 한 ㄱ ⌫ 그 ⌫ 글 space. The resulting text is correct, but the remote
  sees intermediate jamo and Backspaces.
- **Background return:** after 30 s on the home screen the viewer came back and input
  worked; the receiver saw one or two connections (it may reconnect).
- **Safari AutoFill** shows a site chip over the PIN field and an accessory bar above the
  keyboard while the remote screen's keyboard is open; both cover part of the page.

## Not covered

- QR camera scan, trusted HTTPS (Tailscale Serve), clipboard, dictation, hardware
  keyboards, Android, and the real Rust gateway or a real VNC server.
- Physical finger feel and phone performance.
