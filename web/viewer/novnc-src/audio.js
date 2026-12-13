// Itda: the remote machine's sound (QEMU Audio: S16LE, 48 kHz, stereo) through Web Audio.
// Scheduled AudioBufferSourceNodes rather than an AudioWorklet, which needs a secure context
// (the web viewer is plain HTTP on a LAN or tailnet). Each chunk starts where the last one
// ends; a short lead absorbs network jitter, and a chunk that would start more than MAX_AHEAD
// from now is dropped, so the sound never drifts behind the picture.
export const RATE = 48000, LEAD = 0.08, MAX_AHEAD = 0.3;

// When to start a chunk, given where the last one ends: null drops it. A stream that ends and
// begins again keeps its place after what is still queued, so the two never overlap.
export function schedule(next, now) {
    if (next < now + 0.005) return now + LEAD; // the first chunk, or ran dry: buffer again
    if (next - now > MAX_AHEAD) return null; // a backlog (a stalled link, a hidden tab)
    return next;
}

// S16LE interleaved stereo into two float channels (`bytes` may start at any offset).
export function decode(bytes, left, right) {
    const v = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    for (let i = 0, o = 0; o + 4 <= bytes.byteLength; i++, o += 4) {
        left[i] = v.getInt16(o, true) / 32768;
        right[i] = v.getInt16(o + 2, true) / 32768;
    }
}

export class Player {
    constructor(Ctx = globalThis.AudioContext || globalThis.webkitAudioContext) {
        this.ctx = new Ctx({ latencyHint: 'interactive' });
        this.next = 0;
        this.sources = new Set();
        this.busy = 0; // suspend() / resume() calls not yet settled
    }
    // Browsers start sound only after a click or key: false while it waits for one.
    get running() { return this.ctx.state === 'running'; }
    // Call it from the click itself (nothing awaited first), so the browser counts the click.
    resume() { this.ask('running'); }
    // Silence what is queued (the connection is gone) and let the context rest until reused.
    stop() {
        for (const src of this.sources) try { src.stop(); } catch (_) {}
        this.sources.clear();
        this.next = 0;
        this.ask('suspended');
    }
    // The last call wins. `state` alone can't tell whether one is needed: Chromium changes it
    // when suspend() is called, WebKit only when it lands, so stop(); resume() in one turn left
    // WebKit suspended and stop(); resume(); stop() left Chromium running. Both carry out the
    // calls in order, so while one is in flight the next goes out too. Never retried: a browser
    // that wants a click first waits for the next resume().
    ask(want) {
        const ctx = this.ctx;
        if (ctx.state === 'closed' || (ctx.state === want && !this.busy)) return;
        let p;
        try { p = want === 'running' ? ctx.resume() : ctx.suspend?.(); } catch (_) {}
        if (!p) return;
        this.busy++;
        const settled = () => { this.busy--; };
        p.then(settled, settled); // (Chromium leaves a resume() overtaken by a suspend() pending)
    }
    push(bytes) {
        const frames = bytes.byteLength >> 2;
        if (!frames || !this.running) return;
        const at = schedule(this.next, this.ctx.currentTime);
        if (at === null) return;
        const buf = this.ctx.createBuffer(2, frames, RATE); // (resampled to the device's rate)
        decode(bytes, buf.getChannelData(0), buf.getChannelData(1));
        const src = this.ctx.createBufferSource();
        src.buffer = buf;
        src.connect(this.ctx.destination);
        src.onended = () => this.sources.delete(src);
        this.sources.add(src);
        src.start(at);
        this.next = at + frames / RATE;
    }
    close() { this.ctx.close().catch(() => {}); }
}
