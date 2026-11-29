(() => {
  "use strict";
  // `host[:port]` → [host, port], as `split_host` in src/tunnel.rs: brackets keep an IPv6
  // address whole, and an unbracketed one (more than one colon) carries no port.
  // A port that isn't one (out of range, not a number) counts as none, as it does there.
  function splitAddress(address) {
    const s = (address || "").trim();
    const port = (p) => (p != null && /^\+?\d+$/.test(p) && +p < 65536 ? +p : 0);
    const bracketed = s.match(/^\[([^\]]*)\](.*)$/);
    if (bracketed) return [bracketed[1], bracketed[2].startsWith(":") ? port(bracketed[2].slice(1)) : 0];
    const i = s.lastIndexOf(":");
    if (i < 0 || s.slice(0, i).includes(":")) return [s, 0];
    return [s.slice(0, i), port(s.slice(i + 1))];
  }
  // The SSH port a device's files use when none is set for them (src/store.rs files_port and
  // src/files/mod.rs cfg): a files-only device's address port, else its SSH one, else 22.
  function defaultFilesPort(h) {
    const written = h.kind === "files" ? splitAddress(h.host)[1] : 0;
    return written || h.ssh?.port || 22;
  }
  window.ItdaSshAddress = { splitAddress, defaultFilesPort };
})();
