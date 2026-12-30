// A made-up desktop over plain RFB (no auth) on 127.0.0.1. Modes: ok | silent (accepts, says nothing).
import net from "node:net";
const W = 1280, H = 800, u16 = (n) => { const b = Buffer.alloc(2); b.writeUInt16BE(n); return b; }, u32 = (n) => { const b = Buffer.alloc(4); b.writeUInt32BE(n >>> 0); return b; };
export function fakeVnc(port) {
  const st = { mode: "ok", conns: new Set(), greeted: 0, updates: 0, pointer: 0, keys: 0, tick: 0 };
  const color = (x, y) => y < 24 ? [230, 230, 235] : x > 100 && x < 700 && y > 120 && y < 620 ? (((y >> 4) & 1) && x < 640 && x > 130 ? [60, 60, 70] : [250, 250, 250]) : [40 + (x >> 4), 90 + (y >> 4), 160];
  const px = Buffer.alloc(W * H * 3); for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) px.set(color(x, y), (y * W + x) * 3);
  const srv = net.createServer((s) => {
    st.conns.add(s); s.on("error", () => {}); s.on("close", () => st.conns.delete(s));
    if (st.mode === "silent") return;
    let inp = Buffer.alloc(0), ph = 0, bpp = 4, big = false, sh = [16, 8, 0], max = [255, 255, 255], full = false, timer;
    const rect = (x, y, w, h) => { const o = Buffer.alloc(w * h * bpp); let i = 0;
      for (let r = y; r < y + h; r++) for (let c = x; c < x + w; c++) { const p = (r * W + c) * 3, on = r > 700 && c > 1100 && (st.tick & 1);
        const v = (((on ? 255 : px[p]) * max[0] / 255 | 0) << sh[0] | (px[p + 1] * max[1] / 255 | 0) << sh[1] | (px[p + 2] * max[2] / 255 | 0) << sh[2]) >>> 0;
        if (bpp === 4) big ? o.writeUInt32BE(v, i) : o.writeUInt32LE(v, i); else if (bpp === 2) big ? o.writeUInt16BE(v, i) : o.writeUInt16LE(v, i); else o[i] = v; i += bpp; }
      s.write(Buffer.concat([Buffer.from([0, 0]), u16(1), u16(x), u16(y), u16(w), u16(h), u32(0), o])); st.updates++; };
    st.greeted++; s.write("RFB 003.008\n");
    s.on("data", (d) => { inp = Buffer.concat([inp, d]); for (;;) {
      if (ph === 0) { if (inp.length < 12) return; inp = inp.subarray(12); ph = 1; s.write(Buffer.from([1, 1])); }
      else if (ph === 1) { if (!inp.length) return; inp = inp.subarray(1); ph = 2; s.write(u32(0)); }
      else if (ph === 2) { if (!inp.length) return; inp = inp.subarray(1); ph = 3; const n = Buffer.from("Studio"); s.write(Buffer.concat([u16(W), u16(H), Buffer.from([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]), u32(n.length), n])); }
      else { if (!inp.length) return; const t = inp[0]; let n = { 0: 20, 3: 10, 4: 8, 5: 6 }[t];
        if (t === 2) { if (inp.length < 4) return; n = 4 + inp.readUInt16BE(2) * 4; } if (t === 6) { if (inp.length < 8) return; n = 8 + Math.abs(inp.readInt32BE(4)); }
        if (!n) { console.log("fake vnc: message", t); return s.destroy(); } if (inp.length < n) return; const m = inp.subarray(0, n); inp = inp.subarray(n);
        if (t === 0) { bpp = m[4] / 8; big = !!m[6]; max = [m.readUInt16BE(8), m.readUInt16BE(10), m.readUInt16BE(12)]; sh = [m[14], m[15], m[16]]; }
        if (t === 4) st.keys++; if (t === 5) st.pointer++;
        if (t === 3) { if (!m[1]) { rect(0, 0, W, H); } else { clearTimeout(timer); timer = setTimeout(() => { if (!s.destroyed) { st.tick++; rect(1100, 700, 100, 60); } }, 400); } } } } });
  });
  return new Promise((r, j) => { srv.once("error", j); srv.listen(port, "127.0.0.1", () => r({ st, drop: () => st.conns.forEach((s) => s.destroy()), close: () => { srv.close(); st.conns.forEach((s) => s.destroy()); } })); });
}
