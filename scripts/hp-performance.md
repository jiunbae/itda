# High-performance mode measurements

Use the same display, workload, server version, receiver and network for both
builds. Run one probe at a time; multiple viewers share capture and add encoders.
Record the exact commit, app signature, resolution and clock/network conditions.
Do not change a user's permissions or inject input to make a probe pass.

## Receive-only protocol probe

The server must already be running. For a diagnostic server, the signed Mac app's
`ITDA_HP_TEST=1` mode suppresses permission/consent prompts, listens on loopback,
and rejects remote input. Use a separate port and stop only the process you own.
The probe does not install, launch or stop the app.

```sh
node scripts/hp-performance-probe.mjs jiun-mbp --port 15910 --seconds 10 --samples
```

The SSH alias must already be trusted. The probe uses strict host checking, a
separate SSH connection and `IPQoS=lowdelay`, like the app's screen tunnel. It
reads the sharing password over SSH into memory, never into arguments or output.
It sends no input events or clipboard writes. Desktop names and pixel payloads
are not recorded. A disconnected/authentication/unsupported-CU run fails with a
nonzero exit code and `fps:null`; do not treat it as a successful zero-fps result.

Copy the script to the serving Mac and bypass SSH for a local baseline:

```sh
node /tmp/hp-performance-probe.mjs --local --port 15910 --seconds 10 --samples
```

`--mode classic` measures request/response behavior separately. The default
continuous mode must negotiate ContinuousUpdates. Use `--scaled-video` to
advertise support for the server's scaled H.264 stream, as the web viewer does.
The `scaled_video` field records that advertisement. The JSON distinguishes
complete framebuffer updates from H.264/ZRLE rectangles: a single lossless
repaint containing many tiles is one update, not many displayed frames.
Empty updates and updates completed after the measurement deadline do not count
toward the reported rate. This is the received update rate, not decoded FPS.
Fence RTT includes server pump scheduling. `first_frame_ms` runs from the
probe's start to the first complete nonempty framebuffer update, including SSH
credential lookup and tunnel setup when used. `first_after_init_ms` starts after
RFB initialization. Compare both to tell whether connection setup or delivery of
the first update changed.

`interval_p50_ms` and `interval_p95_ms` are nearest-rank percentiles of the gaps
between complete nonempty updates. Check `interval_sample_count` when comparing
p95 across runs and `rtt_sample_count` for the Fence summaries. An empty sample
set produces null percentiles. `--samples` includes each update's arrival time and
payload byte count, without image data. Run the two modes separately with the
same duration and workload, and discard failed runs.

`trailing_update_gap_ms` measures the time from the last complete nonempty
framebuffer update to the measurement deadline. `max_update_gap_ms` covers
the wait for the first update after the timed window starts, gaps between
updates, and the trailing gap. Empty updates and Fence replies do not reset it.
This makes a stream that stops painting near the end visible even if its
inter-update percentiles look normal. Both fields are null when a run ends
early or fails protocol checks.

For a known continuously moving workload, pass `--max-update-gap-ms N` to fail
the probe if this gap exceeds your test's bound. The failed run still reports
the gap values. A still desktop can legitimately go without updates for a long
time, so leave the limit unset for passive checks.

## Repeatable motion

Compile and run the temporary workload on the serving Mac:

```sh
swiftc -O scripts/fixtures/hp-motion.swift -o /tmp/itda-hp-motion
/tmp/itda-hp-motion 30
```

It draws a temporary nonactivating, click-through panel and closes itself after
the specified number of seconds. It does not modify documents or request
permissions. It prints the workload geometry and a timestamp barcode's sample
coordinates. The barcode is 24-bit epoch milliseconds modulo 2^24, little-endian,
following white and black sentinel cells, with 20-point cell spacing.

An instrumented viewer can read the barcode after drawing to estimate content
age. First measure sender/receiver clock offset and its uncertainty using
multiple timestamp exchanges on one persistent connection; exclude SSH startup
from the RTT. Reject invalid sentinel/timestamp samples. Canvas readback adds
measurement overhead, so use it identically in both builds. This estimates
source-content age, not physical glass-to-glass latency or input responsiveness.

Compare FPS **and** content age/arrival gaps. A larger in-flight window can raise
FPS while retaining older pictures; a rate increase alone is not acceptance.
Also test two viewers, slow acknowledgements, motion after a pause and the final
lossless repaint. Verify H.264 decoding and reference continuity in the actual
WKWebView; a protocol-only probe does not validate decoded pixels.

## Probe integration checks

```sh
node scripts/hp-performance-probe-test.mjs
```

The local synthetic server checks authentication, fragmented mixed-encoding
updates, update-versus-rectangle counts, continuous/classic negotiation and
failure reporting. It sends an empty update before the first painted update,
paces continuous updates at 80 ms and adds 45 ms of turnaround on classic
requests. A separate fixture stops sending painted updates while continuing
to send empty updates and Fence replies. The test checks the reported timing and
that the optional gap limit rejects this run. It emits
the observed gaps. These are scripted loopback timings. It uses a temporary
credential and no real devices.
