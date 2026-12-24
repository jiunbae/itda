"""Small, checked transformations against pinned noVNC 1.7.0; fail on source drift."""
from pathlib import Path
import sys
p=Path(sys.argv[1])/'package/core/rfb.js'
s=p.read_text()
# A previous Itda host appended a tag to the reason. Strip it before noVNC
# dispatches the reason or writes it to the browser log.
needle = '            reason = this._sock.rQshiftStr(strlen);'
assert s.count(needle) == 1
s = s.replace(needle, r'            reason = this._sock.rQshiftStr(strlen).replace(/\nitda:screen-recording-denied$/, "");', 1)
a=s.index('        for (let i = 0; i < numberOfScreens; i += 1) {',s.index('    _handleExtendedDesktopSize()'))
b=s.index('\n        /*',a)
s=s[:a]+'''        const screens = [];
        for (let i = 0; i < numberOfScreens; i += 1) {
            const screen = { id: this._sock.rQshift32(), x: this._sock.rQshift16(),
                y: this._sock.rQshift16(), w: this._sock.rQshift16(),
                h: this._sock.rQshift16(), flags: this._sock.rQshift32() };
            screens.push(screen);
            if (i === 0) { this._screenID = screen.id; this._screenFlags = screen.flags; }
        }
        if (!(this._FBU.x === 1 && this._FBU.y !== 0)) this._itdaScreens = screens;
''' +s[b:]
needle='''            this._resize(this._FBU.width, this._FBU.height);
        }

        // Normally'''
assert needle in s
s=s.replace(needle,'''            this._resize(this._FBU.width, this._FBU.height);
            this.dispatchEvent(new CustomEvent("screens", {detail: {screens: this._itdaScreens}}));
        }

        // Normally''',1)
needle='''        this._display.resize(this._fbWidth, this._fbHeight);'''
assert s.count(needle)==1
s=s.replace(needle,needle+'''\n        this.dispatchEvent(new CustomEvent("desktopresize", {detail: {width, height}}));''',1)
# Itda's "nobody is looking" hint (pseudo-encoding 'ITDB', server.rs): every view hidden, so
# the server sends a few frames a second instead of the full rate. Re-sent with SetEncodings.
needle='''        encs.push(encodings.pseudoEncodingExtendedMouseButtons);
'''
assert s.count(needle)==1
s=s.replace(needle,needle+'''        if (this._itdaBackground) {
            encs.push(0x49544442);
        }
''',1)
needle='''    get qualityLevel() {'''
assert s.count(needle)==1
s=s.replace(needle,'''    get itdaBackground() {
        return !!this._itdaBackground;
    }
    set itdaBackground(on) {
        if (!!this._itdaBackground === !!on) {
            return;
        }
        this._itdaBackground = !!on;
        if (this._rfbConnectionState === 'connected') {
            this._sendEncodings();
        }
    }

'''+needle,1)
# The same hint for servers that don't know it (Apple Screen Sharing, other VNC servers): they
# send an update for each request, so while every view is hidden the next request waits until
# a second after the last one. Itda's servers use Continuous Updates and never get here.
needle='''                if (ret && !this._enabledContinuousUpdates) {
                    RFB.messages.fbUpdateRequest(this._sock, true, 0, 0,
                                                 this._fbWidth, this._fbHeight);
                }'''
assert s.count(needle)==1
s=s.replace(needle,'''                if (ret && !this._enabledContinuousUpdates) {
                    this._itdaRequestNext();
                }''',1)
needle='''    get itdaBackground() {'''
assert s.count(needle)==1
s=s.replace(needle,'''    _itdaRequestNext() {
        if (!this._itdaBackground) {
            this._itdaSendRequest();
            return;
        }
        if (this._itdaPacer) {
            return;
        }
        const wait = Math.max(0, (this._itdaLastRequest || 0) + 1000 - Date.now());
        this._itdaPacer = setTimeout(() => {
            this._itdaPacer = null;
            this._itdaSendRequest();
        }, wait);
    }
    _itdaSendRequest() {
        if (this._rfbConnectionState !== 'connected') {
            return;
        }
        this._itdaLastRequest = Date.now();
        RFB.messages.fbUpdateRequest(this._sock, true, 0, 0, this._fbWidth, this._fbHeight);
    }

'''+needle,1)
# Seen again: a held-back request goes out now.
needle='''        this._itdaBackground = !!on;'''
assert s.count(needle)==1
s=s.replace(needle,needle+'''
        if (!on && this._itdaPacer) {
            clearTimeout(this._itdaPacer);
            this._itdaPacer = null;
            this._itdaSendRequest();
        }''',1)
needle='''        clearTimeout(this._resizeTimeout);
        clearTimeout(this._mouseMoveTimer);'''
assert s.count(needle)==1
s=s.replace(needle,needle+'''
        clearTimeout(this._itdaPacer);
        this._itdaPacer = null;''',1)
p.write_text(s)

# A frame can arrive in several slices (Intel Macs' hardware encoder: 4 per frame); noVNC cut
# the frame after the first one, and the decoder failed on the rest ("Decoder failure").
p=Path(sys.argv[1])/'package/core/decoders/h264.js'
s=p.read_text()
needle='''            if (slice) {
                break;
            }'''
assert s.count(needle)==1
s=s.replace(needle,'''            if (slice) {
                // The rest of this frame's slices (first_mb_in_slice > 0) go in the same chunk.
                while (this._index < this._data.length) {
                    const len = this._getStartSequenceLen(this._index);
                    const type = this._data[this._index + len] & 0x1f;
                    if (len == 0 || (type !== 1 && type !== 5) || (this._data[this._index + len + 1] & 0x80)) {
                        break;
                    }
                    if (type === 5) {
                        isKey = true;
                    }
                    const next = this._indexOfNextNalUnit(this._index + len);
                    this._index = next == -1 ? this._data.length : next;
                }
                break;
            }''',1)
# Each H264Context keeps its own SPS fields (its constructor's null), not the global self: a key frame without SPS took another connection's or rectangle's codec, or threw before any SPS.
for f, n in (('_profileIdc', 3), ('_constraintSet', 2), ('_levelIdc', 2)):
    assert s.count('self.'+f)==n and s.count('this.'+f)==1, f
    s=s.replace('self.'+f, 'this.'+f)
# A decoder error (WebKit: "EncodingError: Decoder failure") closes the decoder, and the frames it
# was still decoding never come out. Their pending entries stayed unresolved: the display's render
# queue waited on them for good, and with it the RFB message loop (flush), so even the next key
# frame on the same connection was never read. Let them go (failed: the display skips them), and
# the next key frame configures a new decoder (as for any closed one). That EncodingError (a frame
# the decoder could not decode) is then handled: logged once with its cause, not thrown (it was an
# uncaught page error). Any other decoder error, or one from a decoder no longer current, is thrown
# as before. Callbacks name their decoder: a replaced one's late output or error leaves the current
# one alone. A decode() that throws at once lets its pending entry go the same way.
needle='''        if (this._decoder === null || this._decoder.state === 'closed') {
            this._decoder = new VideoDecoder({
                output: frame => this._handleFrame(frame),
                error: e => this._handleError(e),
            });
        }'''
assert s.count(needle)==1
s=s.replace(needle,'''        if (this._decoder === null || this._decoder.state === 'closed') {
            const decoder = new VideoDecoder({
                output: frame => this._handleFrame(frame, decoder),
                error: e => this._handleError(e, decoder),
            });
            this._decoder = decoder;
        }''',1)
needle='''    _handleFrame(frame) {
        let pending = this._pendingFrames.shift();'''
assert s.count(needle)==1
s=s.replace(needle,'''    _handleFrame(frame, decoder) {
        if (decoder !== this._decoder) {
            frame.close();
            return;
        }
        let pending = this._pendingFrames.shift();''',1)
needle='''    _handleError(e) {
        throw new Error("Failed to decode frame: " + e.message);
    }'''
assert s.count(needle)==1
s=s.replace(needle,'''    _handleError(e, decoder) {
        if (decoder === this._decoder) {
            const pending = this._pendingFrames;
            this._pendingFrames = [];
            for (const p of pending) {
                this._failPending(p);
            }
            if (e?.name === 'EncodingError' && decoder.state === 'closed') {
                Log.Error("Failed to decode frame: " + e.message + " (EncodingError; " +
                          pending.length + " frame(s) dropped, waiting for a key frame)");
                return;
            }
        }
        throw new Error("Failed to decode frame: " + e.message);
    }

    _failPending(pending) {
        pending.failed = true;
        pending.resolve();
    }''',1)
needle='''            try {
                this._decoder.decode(chunk);
            } catch (e) {
                Log.Warn("Failed to decode:", e);
            }'''
assert s.count(needle)==1
s=s.replace(needle,'''            try {
                this._decoder.decode(chunk);
            } catch (e) {
                Log.Warn("Failed to decode:", e);
                const at = this._pendingFrames.indexOf(result);
                if (at !== -1) {
                    this._pendingFrames.splice(at, 1);
                }
                this._failPending(result);
            }''',1)
assert s.count('pending.failed = true;')==1 and s.count('this._failPending(')==2 and s.count('Log.Error("Failed to decode frame: ')==1
# WebKit can hand a frame back with its timestamp a microsecond off (it keeps seconds, not whole
# microseconds). noVNC took that for another frame and threw, and the display waited on the frame
# for good: the picture stood still until a reconnect. Frames come out in order, so a few
# microseconds are no mismatch.
needle='''        if (pending.timestamp != frame.timestamp) {'''
assert s.count(needle)==1
s=s.replace(needle,'''        if (Math.abs(pending.timestamp - frame.timestamp) > 10) {''',1)
# A frame skipped for want of a key frame: say so (needKey), or nobody asks the server for one. It
# sends key frames only when asked, and the skipped frames are acknowledged like any others, so a
# moving picture stood still for good. itdaDecoders counts the decoders made, to tell a decoder
# that failed again from one still waiting for its key frame.
needle='''                if (!encodedFrame.key) {
                    Log.Warn("Missing key frame. Can't decode until one arrives");'''
assert s.count(needle)==1
s=s.replace(needle,'''                if (!encodedFrame.key) {
                    this.needKey = true;
                    Log.Warn("Missing key frame. Can't decode until one arrives");''',1)
needle='''                this._configureDecoder(this._profileIdc, this._constraintSet,
                                       this._levelIdc);'''
assert s.count(needle)==1
s=s.replace(needle,needle+'''
                this.needKey = false;
                this.made++;''',1)
needle='''        this._pendingFrames = [];
    }

    _handleFrame('''
assert s.count(needle)==1
s=s.replace(needle,'''        this._pendingFrames = [];
        this.needKey = false;
        this.made = 0;
    }

    _handleFrame(''',1)
needle='''        this._tick = 0;
        this._contexts = {};
    }'''
assert s.count(needle)==1
s=s.replace(needle,'''        this._tick = 0;
        this._contexts = {};
        this.itdaNeedKey = false;
        this.itdaDecoders = 0;
    }

    _itdaDecode(context, payload) {
        const made = context.made;
        const frame = context.decode(payload);
        this.itdaDecoders += context.made - made;
        this.itdaNeedKey = context.needKey;
        return frame;
    }''',1)
needle='context.decode(payload)'
assert s.count(needle)==2
at=s.rindex(needle)
s=s[:at]+'this._itdaDecode(context, payload)'+s[at+len(needle):]
p.write_text(s)

# Ask for that key frame: a full request, which every H.264 server answers with one. At most one a
# second (frames sent before the answer are skipped too). A decoder that fails four times in half a
# minute won't get better: H.264 leaves the list, and the server goes back to lossless pictures.
p=Path(sys.argv[1])/'package/core/rfb.js'
s=p.read_text()
needle='''            if (supportsWebCodecsH264Decode) {'''
assert s.count(needle)==1
s=s.replace(needle,'''            if (supportsWebCodecsH264Decode && !this._itdaNoH264) {''',1)
needle='''            return decoder.decodeRect(this._FBU.x, this._FBU.y,
                                      this._FBU.width, this._FBU.height,
                                      this._sock, this._display,
                                      this._fbDepth);'''
assert s.count(needle)==1
s=s.replace(needle,'''            const done = decoder.decodeRect(this._FBU.x, this._FBU.y,
                                            this._FBU.width, this._FBU.height,
                                            this._sock, this._display,
                                            this._fbDepth);
            if (done && decoder.itdaNeedKey) {
                decoder.itdaNeedKey = false;
                this._itdaAskKey(decoder.itdaDecoders);
            }
            return done;''',1)
needle='''    _sendEncodings() {'''
assert s.count(needle)==1
s=s.replace(needle,'''    _itdaAskKey(decoders) {
        const now = Date.now();
        const last = this._itdaKeyAsked;
        if (this._itdaNoH264 || (last && now - last.at < 1000)) {
            return;
        }
        if (!last || last.decoders !== decoders) {
            this._itdaFailures = (this._itdaFailures || []).filter(t => now - t < 30000);
            this._itdaFailures.push(now);
        }
        this._itdaKeyAsked = { at: now, decoders };
        if (this._itdaFailures.length >= 4) {
            Log.Warn("The video decoder keeps failing: going on without H.264");
            this._itdaNoH264 = true;
            this._sendEncodings();
        }
        RFB.messages.fbUpdateRequest(this._sock, false, 0, 0, this._fbWidth, this._fbHeight);
    }

'''+needle,1)
p.write_text(s)

# Itda's scaled video (pseudo-encoding 'ITDS' = enc::ENC_ITDA_SCALED_VIDEO, listed with H.264):
# the server may send a picture smaller than its rectangle (same aspect), to be drawn scaled up
# to fill it; every size change comes with a context reset and a key frame, which gives the
# rectangle a new decoder. noVNC cut every frame to the rectangle's size from its top left.
p=Path(sys.argv[1])/'package/core/rfb.js'
s=p.read_text()
needle='''                encs.push(encodings.encodingH264);
'''
assert s.count(needle)==1
s=s.replace(needle,needle+'''                encs.push(0x49544453);
                if (this._itdaViewScale > 0 && this._itdaViewScale < 1000 && this._itdaVideoSeen) {
                    encs.push(0x49560000 + this._itdaViewScale);
                }
''',1)
# How large this window shows the screen (thousandths; 0 = full size), as Itda's 'IV'+n
# pseudo-encoding (enc::ENC_ITDA_VIEW_SCALE): its server then sends no larger a picture. Listed
# only once the server has sent H.264 (only Itda's do), so other servers never see the list
# change; the viewer sets it as its window and scale change.
needle='''    get qualityLevel() {'''
assert s.count(needle)==1
s=s.replace(needle,'''    get itdaViewScale() {
        return this._itdaViewScale || 0;
    }
    set itdaViewScale(n) {
        n = n > 0 && n < 1000 ? Math.ceil(n) : 0;
        if ((this._itdaViewScale || 0) === n) {
            return;
        }
        this._itdaViewScale = n;
        if (this._itdaVideoSeen && this._rfbConnectionState === 'connected') {
            this._sendEncodings();
        }
    }

'''+needle,1)
needle='''    _handleDataRect() {
        let decoder = this._decoders[this._FBU.encoding];'''
assert s.count(needle)==1
s=s.replace(needle,'''    _handleDataRect() {
        if (this._FBU.encoding === encodings.encodingH264 && !this._itdaVideoSeen) {
            this._itdaVideoSeen = true;
            if (this._itdaViewScale) {
                this._sendEncodings();
            }
        }
        let decoder = this._decoders[this._FBU.encoding];''',1)
p.write_text(s)
p=Path(sys.argv[1])/'package/core/display.js'
s=p.read_text()
a=s.index('''                        let frame = a.frame.frame;''')
b=s.index('''                        frame.close();''',a)
s=s[:a]+'''                        let frame = a.frame.frame;
                        const v = frame.visibleRect || { x: 0, y: 0, width: frame.displayWidth, height: frame.displayHeight };
                        if (v.width < a.width || v.height < a.height) {
                            // Smaller than its rectangle: scaled to fill it, smoothly (copyImage
                            // turns smoothing off for this canvas).
                            const smooth = this._drawCtx.imageSmoothingEnabled;
                            this._drawCtx.imageSmoothingEnabled = true;
                            this._drawCtx.imageSmoothingQuality = 'low';
                            this.drawImage(frame, v.x, v.y, v.width, v.height, a.x, a.y, a.width, a.height);
                            this._drawCtx.imageSmoothingEnabled = smooth;
                        } else {
                            // The encoder may pad the picture past the rectangle: cut to it.
                            this.drawImage(frame, 0, 0, a.width, a.height, a.x, a.y, a.width, a.height);
                        }
'''+s[b:]
# What a 9-argument drawImage changed is its destination, which scaling makes larger.
needle='''            const [,, sw, sh, dx, dy] = args;
            this._damage(dx, dy, sw, sh);'''
assert s.count(needle)==1
s=s.replace(needle,'''            const [,,,, dx, dy, dw, dh] = args;
            this._damage(dx, dy, dw, dh);''',1)
# A frame whose decoder failed (h264.js above) has nothing to draw: the queue goes on past it.
needle='''                    } else {
                        let display = this;
                        a.frame.promise.then(() => {'''
assert s.count(needle)==1
s=s.replace(needle,'''                    } else if (a.frame.failed) {
                        // Its decoder failed: nothing to draw.
                    } else {
                        let display = this;
                        a.frame.promise.then(() => {''',1)
p.write_text(s)
# noVNC's H.264 check decodes its 16×16 test frame (level 2.0) with the decoder configured for
# 1920×1080. Chrome on macOS rejects that (EncodingError, a size beyond the stream's level) though
# it decodes real 1080p video, so noVNC never asked for H.264 there. Declare the frame's own size;
# the check, its frame, isConfigSupported and the frame-out condition stay as they are.
p=Path(sys.argv[1])/'package/core/util/browser.js'
s=p.read_text()
needle='''        codec: 'avc1.42401f',
        codedWidth: 1920,
        codedHeight: 1080,'''
assert s.count(needle)==1
s=s.replace(needle,'''        codec: 'avc1.42401f',
        codedWidth: 16,
        codedHeight: 16,''',1)
p.write_text(s)
