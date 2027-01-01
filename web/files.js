/* Native-style file workspace. The Rust host owns credentials, filesystem operations and transfers. */
(() => {
  "use strict";
  const { splitAddress, defaultFilesPort } = window.ItdaSshAddress;
  window.ITDA_FILE_HOST ||= new URLSearchParams(location.search).get("files");
  window.ITDA_FILE_WINDOW ||= new URLSearchParams(location.search).get("fileWindow");
  const fileWindow = () => window.ITDA_FILE_WINDOW || window.ITDA_FILE_HOST;
  // Windows: the app draws this window's title bar (tabs, then minimize, maximize, close).
  const CHROME = !!window.ITDA_WINDOW_CHROME;
  let maximized = false;
  const windowControl = (op) => send("file_window_control", { window: fileWindow(), op });
  window.itdaWindowState = (m) => { maximized = !!m.maximized; tabBar(); };
  const inNewWindow = (e) => MAC ? e.metaKey : e.ctrlKey;
  if (window.ITDA_FILE_HOST) document.body.classList.add("file-window");
  // (crypto.randomUUID needs a secure context; the web viewer can be plain HTTP on a LAN.)
  const randomId = () => Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, "0")).join("");
  const pageToken = randomId();
  // Windows keeps this gesture until its native terminal event, even after the
  // DOM drag is cleared at the edge. A quick Escape must survive queued IPC.
  let nativeGesturePending = null, nativeSequence = 0;
  let tabSwitch = null, pendingDeviceDrop = null;
  let localRsyncAvailable = false;
  let searchTimer;
  let host,
    layer,
    setup,
    setupStarted = false,
    active = "remote",
    split = false,
    view = "list",
    hidden = false,
    search = "",
    clipboard = null,
    drag = null,
    networkMode = false,
    locationsPending = false;
  let previewOn = false, previewSeq = 0, previewTimer, previewKey = "", previewModal = false;
  let previewKind = "preview", explorerHome = false;
  // Windows Explorer: the Home / Network page a local folder was opened from (Back returns).
  let returnPage = null;
  let tabId = 0, currentTab = 0, suppressClick = false;
  const fileTabs = [], folderCache = new Map(), columnRequests = new Map();
  const viewModes = ["grid", "list", "columns", "gallery"];
  // data-i18n-attr for a control named by message `key` (its title and aria-label).
  const labelled = (key) => `title:${key};aria-label:${key}`;
  const viewLabels = () => [T("files.view.grid"), T("files.view.list"), T("files.view.columns"), T("files.view.gallery")];
  const sortKeys = ["name", "modified", "size", "kind"];
  // One order for every view, column, pane and tab. Remember it for the next file window.
  let sorting = { key: "name", desc: false };
  try {
    const saved = JSON.parse(localStorage.getItem("itda.file.sort"));
    if (saved && sortKeys.includes(saved.key)) sorting = { key: saved.key, desc: saved.desc === true };
  } catch {}
  // One collator for every comparison: localeCompare with options builds one per call, which
  // made sorting a large folder take a noticeable moment.
  const collator = new Intl.Collator(undefined, { numeric: true });
  function ordered(entries) {
    const names = (a, b) => collator.compare(a.name, b.name) || (a.name < b.name ? -1 : a.name > b.name ? 1 : 0);
    return [...entries].sort((a, b) => {
      if (a.dir !== b.dir) return a.dir ? -1 : 1;
      const n = sorting.key === "name" ? names(a, b) : sorting.key === "kind" ? collator.compare(kind(a), kind(b)) : sorting.key === "size" ? a.size - b.size : a.modified - b.modified;
      return (sorting.desc ? -1 : 1) * (n || names(a, b));
    });
  }
  // The other columns' folders, sorted once per listing and order (not on every render).
  const columnOrder = new WeakMap();
  function orderedColumn(entries) {
    const key = [hidden, sorting.key, sorting.desc].join("|"), memo = columnOrder.get(entries);
    if (memo?.key === key) return memo.list;
    const list = ordered(entries.filter(e => hidden || !e.name.startsWith(".")));
    columnOrder.set(entries, { key, list });
    return list;
  }
  // `from_other`: the change came from another file window (don't echo it back).
  function setSort(key, desc = sorting.desc, from_other = false) {
    if (sorting.key === key && sorting.desc === desc && from_other) return;
    sorting = { key, desc };
    try { localStorage.setItem("itda.file.sort", JSON.stringify(sorting)); } catch {}
    // Every open file window follows at once, not only the next one opened.
    if (!from_other) send("files_sort", { sort: sorting });
    // Indices and virtual-list offsets belonged to the old order; selections are names.
    const states = [panes, ...fileTabs.map(t => t.panes).filter(Boolean)];
    for (const state of states) for (const p of Object.values(state)) {
      p.start = 0; p.scroll = 0; p.focus = -1; p.anchor = 0; p.cacheEntries = null;
    }
    renderPanes();
  }

  // Remote folders belong to a device; tabs in one window may browse different devices.
  const cacheKey = (side, path, device = host) => `${side === "remote" ? device?.id : ""}:${side}:${path}`;
  function recentFolders() {
    try { return JSON.parse(localStorage.getItem("itda.file.folders") || "[]").filter(x => hostById(x.id)).slice(0, 16); } catch { return []; }
  }
  function rememberFolder() {
    if (!host || host.id === "__network" || active !== "remote" || !panes.remote.path) return;
    const item = { id: host.id, path: panes.remote.path };
    try { localStorage.setItem("itda.file.folders", JSON.stringify([item, ...recentFolders().filter(x => x.id !== item.id || x.path !== item.path)].slice(0, 16))); } catch {}
  }
  function saveTab() {
    const t = fileTabs.find(t => t.id === currentTab);
    if (t) Object.assign(t, { host, panes: structuredClone(panes), active, view, search, hidden, split, returnPage, networkMode, explorerHome });
  }
  function tabBar() {
    if (!layer) return;
    const bar = layer.querySelector(".files-tabs");
    const focused = bar.contains(document.activeElement) && document.activeElement.matches('[role="tab"]');
    bar.hidden = false;
    const mixed = fileTabs.some(t => t.host && t.host.id !== host.id);
    let html = `<div class="files-tab-owner" role="tablist" aria-label="${T("files.tabs")}" aria-owns="${fileTabs.map(t => `file-tab-${t.id}`).join(" ")}"></div>` + fileTabs.map(t => {
      const on = t.id === currentTab, h = on ? host : t.host || host;
      const side = on ? active : t.active, path = (on ? panes : t.panes)[side].path;
      const network = on ? networkMode : t.networkMode, home = on ? explorerHome : t.explorerHome;
      const folder = network ? home ? T("files.home") : T("files.network") : path.split(/[\\/]/).filter(Boolean).pop() || (!MAC && path === "" ? T("files.thisPC") : "/");
      const remote = !network && side === "remote" && h.id !== NETWORK;
      const name = mixed && remote ? `${label(h)} · ${folder}` : folder;
      const title = remote ? `${label(h)} · ${folder}` : folder;
      return `<div class="files-tab ${on ? "on" : ""}" data-id="file-tab-row-${t.id}" data-tab="${t.id}" title="${esc(title)}"><span id="file-tab-${t.id}" role="tab" aria-selected="${on}" tabindex="${on ? 0 : -1}">${network ? I(home ? "E80F" : "E774") : icon(true)}${esc(name)}</span><button data-close-tab="${t.id}" aria-label="${T("files.tab.close")}">×</button></div>`;
    }).join("") + `<button class="files-tab-add" data-action="new-tab" aria-label="${T("files.tab.new")}" title="${T("files.tab.newTitle", { key: MAC ? "⌘T" : "Ctrl+T" })}"><svg viewBox="0 0 16 16" aria-hidden="true"><path d="M8 3v10M3 8h10"/></svg></button>`;
    // Windows file windows have no system title bar: the tab row is it, as in Explorer.
    // (Drawn as SVG: the caption glyph fonts differ between Windows 10 and 11.)
    const glyph = { minimize: '<path d="M1 5.5h9"/>', maximize: '<rect x="1" y="1" width="9" height="9"/>', restore: '<rect x="1" y="3" width="7" height="7"/><path d="M3 3V1h7v7H8"/>', close: '<path d="M1 1l9 9M10 1l-9 9"/>' };
    const svg = (k) => `<svg viewBox="0 0 11 11" aria-hidden="true">${glyph[k]}</svg>`;
    if (CHROME) html += `<div class="files-caption"><button data-window="minimize" aria-label="${T("files.window.minimize")}" title="${T("files.window.minimize")}">${svg("minimize")}</button><button data-window="maximize" aria-label="${maximized ? T("files.window.restore") : T("files.window.maximize")}" title="${maximized ? T("files.window.restore") : T("files.window.maximize")}">${svg(maximized ? "restore" : "maximize")}</button><button data-window="close" class="close" aria-label="${T("common.close")}" title="${T("common.close")}">${svg("close")}</button></div>`;
    // A list response can arrive between Space down/up. Keep the tab controls
    // themselves, so both keyboard focus and the browser's pending click survive.
    morph(bar, html);
    if (focused) bar.querySelector('[role="tab"][aria-selected="true"]')?.focus({preventScroll:true});
  }
  // A filter still being typed belongs to the tab it was typed in: dropped when leaving it.
  function dropPendingSearch() {
    clearTimeout(searchTimer);
    const box = layer?.querySelector("[data-search]");
    if (box) box.value = search;
  }
  function newTab(path, side) {
    dropPendingSearch();
    saveTab();
    currentTab = ++tabId;
    fileTabs.push({ id: currentTab, host });
    for (const side of ["local", "remote"]) panes[side] = structuredClone(panes[side]);
    if (side) active = side;
    if (path || side) networkMode = false;
    saveTab();
    if (path) nav(active, path); else renderPanes();
  }
  function switchTab(id) {
    if (id === currentTab) return;
    dropPendingSearch();
    saveTab();
    const t = fileTabs.find(t => t.id === id);
    if (!t) return;
    currentTab = id;
    Object.assign(panes, structuredClone(t.panes));
    ({ active, view, search, hidden, split, networkMode, explorerHome } = t);
    returnPage = t.returnPage || null;
    if (t.host && t.host.id !== host.id) useHost(t.host);
    layer.querySelector("[data-search]").value = search;
    previewKey = "";
    renderPanes();
    // A tab switched during a list request must not wait for a now-stale response.
    for (const side of ["local", "remote"]) {
      if (networkMode || (side === "remote" && host.id === NETWORK)) continue;
      const p = panes[side];
      if (p.busy) nav(side, p.pendingPath, p.pendingHistory);
      else if (side === active) nav(side, p.path, false);
    }
  }
  function closeTab(id) {
    const focused = layer.querySelector(".files-tabs").contains(document.activeElement);
    if (fileTabs.length === 1) return act("close");
    const index = fileTabs.findIndex(t => t.id === id);
    if (id === currentTab) switchTab(fileTabs[index === 0 ? 1 : index - 1].id);
    const [closed] = fileTabs.splice(index, 1);
    releaseUnused(closed.host);
    tabBar();
    if (focused) layer.querySelector('[role="tab"][aria-selected="true"]')?.focus();
  }
  // Point the window at the device of the current tab; the other tabs keep their connections.
  function useHost(h) {
    cancelPreview();
    host = h;
    document.title = T("files.windowTitle", { name: label(h) });
    if (fileWindow()) send("files_window_context", { window: fileWindow(), id: h.id, page: pageToken });
    if (!layer) return;
    const name = layer.querySelector(".files-title > b");
    if (name) name.textContent = label(h);
    const place = layer.querySelector('.files-current-places [data-side="remote"]');
    if (place) place.innerHTML = `${I("E7F4")}${esc(label(h))}`;
    renderJobs();
  }
  function releaseUnused(h) {
    if (!h || h.id === NETWORK || h.id === host?.id || fileTabs.some(t => t.host?.id === h.id)) return;
    send("files", { id: h.id, window: pageToken, op: "release" });
  }
  function columnHTML(side) {
    const p = panes[side], target = (p.busy && p.pendingPath) || p.path, paths = [target];
    const canRequest = side === "local" || !tabSwitch;
    while (paths.length < 8 && paths[0] !== p.home && parent(paths[0]) !== paths[0]) paths.unshift(parent(paths[0]));
    return `<div class="files-columns">${paths.map((path, n) => {
      const loading = p.busy && path === target;
      const current = path === p.path && !p.busy, k = cacheKey(side, path, tabSwitch?.previous || host);
      const cached = loading || current ? undefined : folderCache.get(k);
      const entries = current ? visible(side) : Array.isArray(cached) ? cached : null;
      const shown = entries && (current ? entries : orderedColumn(entries));
      if (canRequest && !loading && !current && cached === undefined && ![...columnRequests.values()].includes(k)) {
        const seq = ++sequence;
        columnRequests.set(seq, k);
        call("list", { side, path, seq });
      }
      const next = paths[n + 1];
      const note = cached && !entries
        ? `<p class="files-note" role="status">${esc(cached.error || T("files.failed"))}</p><button class="files-column-entry" data-column-retry="${esc(path)}">${T("error.btn.retry")}</button>`
        : `<p class="files-note">${entries ? T("files.empty") : T("files.reading")}</p>`;
      return `<section class="files-column" data-column="${esc(path)}" role="${current ? "listbox" : "group"}" aria-label="${esc(path)}" ${current ? 'aria-multiselectable="true"' : ""}><header>${esc(path.split(/[\\/]/).filter(Boolean).pop() || "/")}</header>${shown?.length ? shown.map((e, i) => current ? `<div role="option" aria-selected="${p.selected.has(e.name)}" class="files-item ${p.selected.has(e.name) ? "selected" : ""}" data-index="${i}">${icon(e.dir,e.name)}<span>${esc(e.name)}</span>${e.dir ? "<b>›</b>" : ""}</div>` : `<button class="files-column-entry ${child(path,e.name) === next ? "on" : ""}" data-column-folder="${esc(e.dir ? child(path,e.name) : path)}">${icon(e.dir,e.name)}<span>${esc(e.name)}</span>${e.dir ? "<b>›</b>" : ""}</button>`).join("") : note}</section>`;
    }).join("")}</div>`;
  }
  function previewTarget() {
    const p = panes[active];
    return visible(active).find(e => p.selected.has(e.name));
  }
  function cancelPreview() {
    const hadPreview = previewKey || previewTimer !== undefined;
    clearTimeout(previewTimer);
    previewTimer = undefined;
    previewKey = "";
    previewSeq = ++sequence;
    if (hadPreview) send("files_preview_release", {page:pageToken});
  }
  // In a narrow window the preview covers the list (a Mac gallery keeps its strip beside it).
  const previewCovers = () => matchMedia("(max-width:600px)").matches && !(MAC && view === "gallery");
  function updatePreview() {
    // The connection dialog has the new host before the panes adopt its folders.
    if (!layer || tabSwitch) return;
    const el = layer.querySelector(".files-preview"), entry = previewTarget();
    const wasHidden = el.hidden, hadFocus = el.contains(document.activeElement);
    const focusOverlay = () => { if (hadFocus || (wasHidden && previewCovers())) el.querySelector('[data-action="close-preview"]')?.focus(); };
    const show = previewOn || view === "gallery" || previewModal;
    el.hidden = !show;
    el.classList.toggle("quick-look", previewModal);
    if (!show) { cancelPreview(); return; }
    const details = !MAC && previewKind === "details" && view !== "gallery" && !previewModal;
    const identity = `${currentTab}:${active}:${panes[active].path}:${entry?.name || ""}:${entry?.size || 0}:${entry?.modified || 0}:${details}`;
    if (previewKey === identity) return;
    cancelPreview();
    previewKey = identity;
    zoom = null;
    if (details) {
      el.innerHTML = `<header><strong>${T("files.details")}</strong><span class="spacer"></span><button class="btn sm" data-action="close-preview" aria-label="${T("files.details.close")}">×</button></header><div class="files-details">${entry ? `${icon(entry.dir, entry.name)}<h3>${esc(entry.name)}</h3><dl><dt>${T("files.col.kind.win")}</dt><dd>${esc(kind(entry))}</dd><dt>${T("files.details.location")}</dt><dd>${esc(panes[active].path)}</dd>${entry.dir ? "" : `<dt>${T("files.col.size")}</dt><dd>${bytes(entry.size)}</dd>`}<dt>${T("files.col.modified")}</dt><dd>${entry.modified ? esc(new Date(entry.modified * 1000).toLocaleString(I18N.locale)) : "—"}</dd></dl>` : `<p>${T("files.details.empty")}</p>`}</div>`;
      focusOverlay();
      return;
    }
    el.innerHTML = `<header><strong>${T("files.preview")}</strong><span class="spacer"></span><button class="btn sm subtle files-zoom" data-action="zoom-fit" title="${T("files.preview.zoomHint", { mod: MAC ? "⌘" : "Ctrl+" })}" hidden></button><button class="btn sm" data-action="close-preview" aria-label="${T("files.preview.close")}">×</button></header><div class="files-preview-content">${entry ? icon(entry.dir,entry.name) : ""}<p>${entry ? esc(entry.name) : T("files.preview.empty")}</p></div>${entry ? `<footer>${esc(kind(entry))} · ${entry.dir ? T("files.kind.folder") : bytes(entry.size)}</footer>` : ""}`;
    focusOverlay();
    if (!entry || entry.dir || entry.link) return;
    const seq = previewSeq, id = host.id, side = active, path = child(panes[active].path, entry.name);
    el.querySelector(".files-preview-content").insertAdjacentHTML("beforeend", `<small>${T("files.preview.loading")}</small>`);
    // Each selection asks at once (after a short pause): the app stops a preview of this
    // device that is still downloading, so moving on never waits for the last one to finish.
    previewTimer = setTimeout(() => {
      if (seq === previewSeq && host?.id === id && layer && !networkMode && !tabSwitch) call("preview", { side, path, seq });
    }, 180);
  }
  function previewResult(m) {
    const release = () => { if (m.data?.url) send("files_preview_release", {page:pageToken,url:m.data.url}); };
    if (m.seq !== previewSeq || !layer) { release(); return; }
    const el = layer.querySelector(".files-preview-content");
    if (!el) { release(); return; }
    const d = m.data || {};
    const entry = previewTarget();
    if (!m.ok || d.unsupported || d.too_large) {
      el.innerHTML = `${entry ? icon(entry.dir,entry.name) : ""}<p>${esc(entry?.name || "")}</p><small>${esc(!m.ok ? m.error : d.too_large ? T("files.preview.tooLarge") : T("files.preview.unsupported"))}</small><button class="btn sm" data-action="open">${T("files.preview.openDefault")}</button>`;
    } else if (d.mime === "text/plain") {
      el.innerHTML = '<pre></pre>';
      el.querySelector("pre").textContent = d.text;
    } else {
      const src = d.url?.startsWith("/preview/") ? d.url : `data:${d.mime};base64,${d.base64}`;
      if (d.first_page) layer.querySelector(".files-preview footer").textContent += ` · ${T("files.preview.firstPage")}`;
      el.innerHTML = d.mime.startsWith("image/") ? `<img alt="${esc(entry?.name || T("files.preview"))}" src="${src}">` : `<${d.mime.startsWith("video/") ? "video" : "audio"} controls src="${src}"></${d.mime.startsWith("video/") ? "video" : "audio"}>`;
    }
    zoom = null;
    const img = el.querySelector("img");
    if (img) {
      const release = () => { if (d.url) send("files_preview_release", {page:pageToken,url:d.url}); };
      img.onload = () => { release(); if (m.seq === previewSeq) applyZoom(); };
      img.onerror = release;
      if (img.complete) release();
    }
    applyZoom();
    if (!zoomWatch) {
      zoomWatch = new ResizeObserver(() => { if (zoom === null) applyZoom(); });
    }
    zoomWatch.disconnect();
    zoomWatch.observe(el);
  }

  // Preview zoom, like Quick Look: images open fitted (never enlarged past actual size);
  // a pinch (ctrl+wheel in the webview), ⌘+/−/0 or a double-click zooms the picture or
  // the text — never the whole window. zoom: null = fitted, else the scale (1 = actual
  // size; for text, 1 = the normal font size).
  let zoom = null, zoomWatch = null;
  function zoomTarget() {
    const c = layer?.querySelector(".files-preview:not([hidden]) .files-preview-content");
    const img = c?.querySelector("img"), pre = c?.querySelector("pre");
    return c && (img?.naturalWidth || pre) ? { c, img, pre } : null;
  }
  function fitScale(t) {
    if (!t.img) return 1;
    const cs = getComputedStyle(t.c), padX = parseFloat(cs.paddingLeft) + parseFloat(cs.paddingRight), padY = parseFloat(cs.paddingTop) + parseFloat(cs.paddingBottom);
    return Math.min(1, (t.c.clientWidth - padX) / t.img.naturalWidth, (t.c.clientHeight - padY) / t.img.naturalHeight);
  }
  function applyZoom() {
    const t = zoomTarget(), label = layer?.querySelector(".files-preview .files-zoom");
    if (label) label.hidden = !t;
    if (!t) return;
    t.c.classList.toggle("zoomed", zoom !== null && !!t.img);
    if (t.img) {
      // Fitted too gets an explicit size: WebKit doesn't always resolve max-height:100% in
      // the flex column, which left tall pictures cut off instead of fitted.
      const scale = zoom ?? fitScale(t);
      t.img.style.width = `${Math.max(1, Math.round(t.img.naturalWidth * scale))}px`;
      t.img.style.height = `${Math.max(1, Math.round(t.img.naturalHeight * scale))}px`;
    } else t.pre.style.fontSize = zoom === null ? "" : `${(12 * zoom).toFixed(1)}px`;
    if (label) label.textContent = zoom === null ? (t.img ? T("files.zoom.fit") : "100%") : `${Math.round(zoom * 100)}%`;
  }
  /** Zoom by `factor` (or to `to`) keeping the point under (x, y) where it is. */
  function zoomBy(factor, x, y, to) {
    const t = zoomTarget();
    if (!t) return false;
    const fit = fitScale(t), cur = zoom ?? fit;
    let next = to ?? cur * factor;
    next = Math.min(t.img ? 8 : 4, Math.max(t.img ? fit : 0.5, next));
    const r = t.c.getBoundingClientRect();
    x ??= r.left + r.width / 2; y ??= r.top + r.height / 2;
    const box = (t.img || t.pre).getBoundingClientRect();
    const fx = box.width ? (x - box.left) / box.width : 0.5, fy = box.height ? (y - box.top) / box.height : 0.5;
    zoom = t.img && next <= fit * 1.001 ? null : (Math.abs(next - 1) < 0.02 && !t.img ? null : next);
    applyZoom();
    if (t.img && zoom !== null) {
      t.c.scrollLeft = t.img.offsetLeft + fx * t.img.offsetWidth - (x - r.left);
      t.c.scrollTop = t.img.offsetTop + fy * t.img.offsetHeight - (y - r.top);
    }
    return true;
  }
  const NETWORK = "__network";
  const nativePending = new Set();
  let sequence = 0,
    typeAhead = "",
    typeAt = 0;
  const undo = [];
  const panes = { local: emptyPane(), remote: emptyPane() };
  const jobs = new Map();
  let showTransferHistory = false;
  // What each transfer asked for, by the request handle the backend echoes in its job: the
  // devices, folders, names and options, never a drag or clipboard token.
  const transferRequests = new Map();
  const announcedJobs = new Set();
  const droppedJobs = new Set();
  const dropJob = (key) => { droppedJobs.add(key); if (droppedJobs.size > 500) droppedJobs.delete(droppedJobs.values().next().value); };
  let jobsHomeView = false;
  const extension = (name = "") => name.includes(".") ? name.split(".").pop().toLowerCase() : "";
  const kinds = { txt: "files.kind.txt", md: "files.kind.md", pdf: "files.kind.pdf", png: "files.kind.png", jpg: "files.kind.jpeg", jpeg: "files.kind.jpeg", heic: "files.kind.heic", zip: "files.kind.zip", mp4: "files.kind.mp4", mp3: "files.kind.mp3" };
  const kind = (e) => e.link ? T("files.kind.link") : e.dir && !MAC && /^[A-Za-z]:$/.test(e.name) ? T("files.kind.disk") : e.dir ? T("files.kind.folder") : kinds[extension(e.name)] ? T(kinds[extension(e.name)]) : extension(e.name) ? T("files.kind.ext", { ext: extension(e.name).toUpperCase() }) : T("files.kind.document");
  const icon = (dir, name = "") => {
    const ext = extension(name), color = /^(png|jpg|jpeg|gif|heic|webp|svg)$/.test(ext) ? "image" : /^(zip|gz|tar|7z)$/.test(ext) ? "archive" : ext === "pdf" ? "pdf" : "text";
    return `<svg class="${dir ? "folder" : `document ${color}`}" viewBox="0 0 24 24" aria-hidden="true">${dir ? !MAC ? '<path fill="#d99c16" d="M2 5a2 2 0 0 1 2-2h5l3 3h8a2 2 0 0 1 2 2v11H2z"/><path fill="#fff4ce" d="M4 7h16v12H4z"/><path fill="#f7c344" d="M2 9h20v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2z"/><path stroke="#ffe08a" d="M3 10h18"/>' : '<path fill="#70c8f1" d="M2 5a2 2 0 0 1 2-2h5l3 3h8a2 2 0 0 1 2 2v11H2z"/><path fill="#40aee8" d="M2 8h20v11a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2z"/><path stroke="#b0e8ff" d="M3 9h18"/>' : `<path fill="#fff" stroke="#9ba5af" stroke-width=".8" d="M5 2h9l5 5v15H5z"/><path fill="#e8edf2" stroke="#9ba5af" stroke-width=".8" d="M14 2v6h5"/><rect x="6" y="12" width="12" height="7" rx="1" fill="currentColor"/><text x="12" y="17.2" text-anchor="middle" fill="white" font-size="4.6" font-family="-apple-system, sans-serif" font-weight="600">${esc(ext.slice(0, 4).toUpperCase() || "DOC")}</text>`}</svg>`;
  };
  const columnWidths = {};
  function emptyPane() {
    return {
      path: "",
      entries: [],
      selected: new Set(),
      anchor: 0,
      focus: -1,
      history: [],
      at: -1,
      start: 0,
      scroll: 0,
      seq: 0,
      busy: false,
      pendingPath: null,
      pendingHistory: false,
      refreshAfterVisit: false,
    };
  }
  const call = (op, data = {}) => send("files", { id: host.id, window: pageToken, op, ...data });
  const nativeFiles = () => MAC && window.itdaNativeFiles === true;
  // Dragging past the window's edge hands the files to the system (Finder, or Explorer).
  const nativeDrag = () => nativeFiles() || (!MAC && window.itdaNativeDrag === true);
  const exportItems = (side, names) => panes[side].entries.filter(e => names.includes(e.name)).map(e => ({name:e.name,dir:e.dir}));
  function clearDrag() { drag=null; document.querySelector(".files-drag")?.remove(); layer?.querySelectorAll(".files-drop-target").forEach(el=>el.classList.remove("files-drop-target")); }
  function importPaths(paths, side, destination) {
    const groups=new Map();
    for(const path of paths||[]) { const i=Math.max(path.lastIndexOf("/"),path.lastIndexOf("\\")); if(i<0)continue; const parent=path.slice(0,i)||"/",name=path.slice(i+1);if(!groups.has(parent))groups.set(parent,[]);groups.get(parent).push(name); }
    for(const [source,names]of groups)transfer("local",source,names,side,destination,false);
  }
  const bytes = (n) =>
    n < 1024
      ? `${n} B`
      : n < 1048576
        ? `${(n / 1024).toFixed(1)} KB`
        : n < 1073741824
          ? `${(n / 1048576).toFixed(1)} MB`
          : `${(n / 1073741824).toFixed(1)} GB`;
  function resumeInfo(job) {
    if (!["running", "failed", "cancelled"].includes(job.state)) return {};
    const mode = job.state === "cancelled" && job.resume_mode === "sftp" ? "restart" : job.resume_mode;
    if (mode === "sftp") return {
      label: job.state === "running" && job.resumed_bytes > 0
        ? T("files.job.resumed", { bytes: bytes(job.resumed_bytes) }) : T("files.job.resumePossible"),
      tooltip: T("files.job.resumeLimit"),
    };
    if (mode === "restart") return { label: T("files.job.resumeRestart") };
    if (mode === "rsync") return { label: T("files.job.resumeRsync"), tooltip: T("files.job.resumeRsyncHint") };
    // Transfers started before these events had a resume mode may still report an offset.
    return job.state === "running" && job.resumed_bytes > 0
      ? { label: T("files.job.resumed", { bytes: bytes(job.resumed_bytes) }), tooltip: T("files.job.resumeLimit") }
      : {};
  }
  // This computer as a place of its own (a label: capitalized, unlike HERE in a sentence).
  const here = () => MAC ? T("files.here.mac") : T("files.here.pc");
  const nativeName = () => MAC ? "Finder" : T("files.explorer");
  function removeMenu() {
    document.querySelectorAll(".files-menu").forEach((e) => e.remove());
  }
  function fail(text, inWorkspace = false) {
    if (setup && !inWorkspace) {
      setup.classList.remove("is-connecting");
      setup.querySelector(".files-dialog-error").textContent = text;
      setup.querySelector("[data-connect]").disabled = false;
    } else if (layer) {
      let el = layer.querySelector(".files-error");
      el.textContent = text || "";
      el.hidden = !text;
    } else toast(text, "E783", true);
  }
  function prompt(title, body, buttons, signal) {
    return new Promise((resolve) => {
      if (signal?.aborted) { resolve({ choice: "cancel" }); return; }
      const returnFocus = document.activeElement;
      const el = document.createElement("div");
      el.style.cssText =
        "position:fixed;inset:0;z-index:3700;background:#0005;display:flex;align-items:center;justify-content:center";
      el.className = "files-prompt";
      el.innerHTML = `<div class="dialog files-setup" role="dialog" aria-modal="true" aria-labelledby="files-prompt-title"><div class="body"><h2 id="files-prompt-title">${esc(title)}</h2>${body}</div><div class="foot">${buttons.map(([id, text, primary]) => `<button class="btn ${primary ? "primary" : ""}" data-choice="${id}">${esc(text)}</button>`).join("")}</div></div>`;
      document.body.append(el);
      const policy = el.querySelector('[name="policy"]'), engine = el.querySelector('[name="engine"]');
      if (policy && engine) {
        const option = engine.querySelector('[value="rsync"]'), supported = !option.disabled;
        const update = () => {
          option.disabled = !supported || !["replace", "compare"].includes(policy.value);
          if (option.disabled && engine.value === "rsync") engine.value = "auto";
        };
        policy.addEventListener("change", update);
        update();
      }
      el.querySelectorAll(".field").forEach((field, index) => {
        const label = field.querySelector("label"), input = field.querySelector("input,select,textarea");
        if (label && input) { input.id = `files-prompt-field-${index}`; label.htmlFor = input.id; }
      });
      const finish = result => {
        signal?.removeEventListener("abort", cancel);
        el.remove();
        (returnFocus?.isConnected && returnFocus !== document.body ? returnFocus : layer?.querySelector(".files-list"))?.focus();
        resolve(result);
      };
      const cancel = () => finish({ choice: "cancel" });
      signal?.addEventListener("abort", cancel, { once: true });
      el.addEventListener("click", (e) => {
        const b = e.target.closest("[data-choice]");
        if (!b) return;
        const fields = Object.fromEntries(
          [...el.querySelectorAll("input,select")].map((i) => [
            i.name,
            i.type === "checkbox" ? i.checked : i.value,
          ]),
        );
        finish({ choice: b.dataset.choice, ...fields });
      });
      el.addEventListener("keydown", (e) => {
        e.stopPropagation();
        if (e.key === "Escape") {
          el.querySelector("[data-choice]").click();
        }
        if (e.key === "Enter" && e.target.tagName === "INPUT") {
          el.querySelector("[data-choice]:last-child").click();
        }
      });
      const first = el.querySelector('input:not([type="checkbox"]),button');
      first?.focus();
      if (first?.tagName === "INPUT") first.select();
      el.addEventListener("keydown", (e) => {
        if (e.key !== "Tab") return;
        const fields = [
          ...el.querySelectorAll("input,select,button,summary"),
        ].filter((i) => !i.disabled && i.offsetParent !== null);
        const first = fields[0],
          last = fields[fields.length - 1];
        if (e.shiftKey && document.activeElement === first) {
          e.preventDefault();
          last.focus();
        } else if (!e.shiftKey && document.activeElement === last) {
          e.preventDefault();
          first.focus();
        }
      });
    });
  }
  function network(page = "network") {
    const entering = !layer || !networkMode || explorerHome;
    if (page === "network" && entering) send("scan");
    explorerHome = !MAC && page === "home";
    if (layer) {
      networkMode = true;
      clearTimeout(searchTimer); search = "";
      layer.querySelector("[data-search]").value = "";
      renderPanes();
      return;
    }
    host = { id: NETWORK, get name() { return T("files.network"); }, files: {} };
    workspace({ path: "", entries: [], local_path: "", local_entries: [] });
  }
  const sortedDevices = () =>
    [...S.hosts].sort(
      (a, b) =>
        Number(b.favorite) - Number(a.favorite) ||
        label(a).localeCompare(label(b)),
    );
  function deviceState(h) {
    const states = [];
    if (S.sessions[h.id]?.state === "connected") states.push(T("files.state.screenConnected"));
    else if (S.sessions[h.id]) states.push(T("files.state.screenConnecting"));
    if ((S.fileWindows || []).includes(h.id)) states.push(T("files.state.fileWindowOpen"));
    return states.join(" · ") || T("files.state.saved");
  }
  function refreshNetwork() {
    if (!layer) return;
    layer.classList.toggle("is-network", networkMode);
    const sidebar = layer.querySelector("[data-network-sidebar]");
    const devices = sortedDevices();
    // While another device is connecting in this tab, the tab still shows its previous device.
    const shown = tabSwitch?.previous || host;
    const deviceLinks = devices.map((h) => `<button class="btn subtle files-device-link ${!networkMode && active === "remote" && shown.id === h.id ? "on" : ""}" data-device="${esc(h.id)}" data-id="file-device-${esc(h.id)}" ${MAC && shown.id === h.id ? 'data-side="remote"' : ""} title="${esc(label(h))} · ${esc(deviceState(h))} · ${T("files.newWindowHint", { mod: MOD })}">${I("E7F4")}<span>${esc(label(h))}</span>${(S.fileWindows || []).includes(h.id) ? `<span class="files-device-dot" aria-label="${T("files.state.fileWindowOpen")}"></span>` : ""}</button>`).join("");
    const localEntry = MAC && networkMode ? `<button class="btn subtle" data-side="local" ${!panes.local.home ? "disabled" : ""}>${I("E7F8")}${here()}</button>` : "";
    morph(sidebar, MAC ? `<h4>${T("files.sidebar.locations")}</h4>${localEntry}<button class="btn subtle ${networkMode ? "on" : ""}" data-action="network">${I("E774")}${T("files.allDevices")}</button>${deviceLinks}` : `<button class="btn subtle ${networkMode && explorerHome ? "on" : ""}" data-action="explorer-home">${I("E80F")}${T("files.home")}</button><div class="files-explorer-pins"><button class="btn subtle" data-bookmark="Desktop" ${!panes.local.home ? "disabled" : ""}>${I("E7F8")}${T("files.place.desktop")}</button><button class="btn subtle" data-bookmark="Downloads" ${!panes.local.home ? "disabled" : ""}>${I("E8B7")}${T("files.place.downloads")}</button><button class="btn subtle" data-bookmark="Documents" ${!panes.local.home ? "disabled" : ""}>${I("E8A5")}${T("files.place.documents")}</button></div><button class="btn subtle ${!networkMode && active === "local" ? "on" : ""}" data-side="local">${I("E7F8")}${T("files.thisPC")}</button><button class="btn subtle ${networkMode && !explorerHome ? "on" : ""}" data-action="network">${I("E774")}${T("files.network")}</button><div class="files-explorer-devices">${deviceLinks}</div><button class="btn subtle" data-bookmark=".itda-trash" ${!panes[active].home ? "disabled" : ""}>${I("E74D")}${T("files.trash")}</button>`);
    if (!MAC) { const nav = layer.querySelector(".files-sidebar"), selected = sidebar.querySelector(".on"); const key = `${networkMode}:${explorerHome}:${active}:${host.id}`; if(nav.dataset.selectedLocation !== key) { nav.dataset.selectedLocation = key; selected?.scrollIntoView({block:"nearest"}); } }
    layer.querySelector(".files-locations").hidden = true;
    if (networkMode) renderNetwork();
  }
  function networkData(query = search) {
    const matches = (text) =>
      !query || text.toLocaleLowerCase().includes(query.toLocaleLowerCase());
    const devices = sortedDevices().filter((h) =>
      matches(`${label(h)} ${h.host}`),
    );
    const found = S.found.filter(
      (f) => (f.itda || f.files_only) && !inBook(f) && matches(`${f.name} ${f.host}`),
    );
    const peers = tailPeers().filter(
      (p) => !peerInBook(p) && matches(`${p.name} ${p.dns} ${p.ip}`),
    );
    const discovered = (items, kind) =>
      items
        .map(
          (f, i) =>
            `<article class="files-network-device"><div class="files-network-machine">${I("E7F4")}</div><strong>${esc(f.name)}</strong><small>${esc(f.dns || f.host || f.ip)}${kind === "peer" && f.files_only ? ` · ${f.ssh_port ? `SSH ${esc(String(f.ssh_port))}` : T("nearby.sshPort.unknown")}` : ""}</small><span class="files-network-state">${kind === "peer" ? T("files.found.tailscale") : T("files.found.nearby")}</span><button class="btn sm" data-found-device="${i}" data-found-kind="${kind}">${T(kind === "peer" && f.files_only && !f.ssh_port ? "nearby.sshPort.add" : "nearby.add")}</button></article>`,
        )
        .join("");
    return { html: `<section class="files-network" aria-label="${T("files.network.aria")}"><header><div><h2>${T("files.network")}</h2><p>${T("files.network.lead")}</p></div><div class="files-network-actions"><button class="btn sm" data-action="scan">${I("E72C")}${T("files.network.scan")}</button><button class="btn sm" data-action="add-device">${I("E710")}${T("top.newDevice")}</button>${MAC ? `<button class="btn sm" data-action="locations">${T("files.network.finderLocations")}</button>` : ""}</div></header><section aria-label="${T("files.recentFolders")}"><h3>${T("files.recentFolders")}</h3>${recentFolderRows(query)}</section><h3>${T("files.savedDevices")} <span>${devices.length}</span></h3><div class="files-network-grid">${devices.map((h) => `<article class="files-network-device" data-device-card="${esc(h.id)}" data-id="network-device-${esc(h.id)}"><button class="files-network-machine" data-device="${esc(h.id)}" aria-label="${T("files.openFilesOf", { name: esc(label(h)) })}">${I("E7F4")}</button><strong>${esc(label(h))}</strong><small>${esc(h.host)}</small><span class="files-network-state">${esc(deviceState(h))}</span><div class="files-network-buttons"><button class="btn sm" data-device="${esc(h.id)}">${T("files.openFiles")}</button>${h.kind === "files" ? "" : `<button class="btn sm" data-screen-device="${esc(h.id)}">${T("files.screen")}</button>`}<button class="btn sm" data-native-device="${esc(h.id)}">${nativeName()}</button></div></article>`).join("") || `<p class="files-note">${query ? T("files.network.noMatch") : T("files.network.noDevices")}</p>`}</div>${found.length ? `<h3>${T("files.network.nearby")}</h3><div class="files-network-grid" data-found-list>${discovered(found, "nearby")}</div>` : ""}${peers.length ? `<h3>${T("files.network.tailscale")}</h3><div class="files-network-grid" data-peer-list>${discovered(peers, "peer")}</div>` : ""}<p class="files-network-hint">${T("files.network.hint")}</p></section>`, devices, found, peers };
  }
  const matchingFolders = query => recentFolders().filter(x => !query || `${x.path} ${label(hostById(x.id))}`.toLowerCase().includes(query.toLowerCase()));
  function recentFolderRows(query) {
    const folders = matchingFolders(query);
    const row = (f, i) => {
      const name = f.path.split(/[\\/]/).filter(Boolean).pop() || "/";
      return `<button class="files-home-recent" data-recent="${i}" title="${esc(f.path)}">${icon(true)}<strong>${esc(name)}</strong><span>${esc(label(hostById(f.id)))}</span><small>${esc(f.path)}</small></button>`;
    };
    return folders.length ? `<div class="files-home-recents">${folders.map(row).join("")}</div>` : `<p class="files-home-empty">${query ? T("files.recent.noMatch") : T("files.recent.none")}</p>`;
  }
  function renderBrowser() {
    // Finder-like start: the devices as tiles, then recent folders as a list.
    const devices = networkData(S.query).devices;
    const status = (h) => S.online[h.id] === true ? `<i class="files-dot on" title="${T("row.online")}"></i>` : S.online[h.id] === false ? `<i class="files-dot" title="${T("row.offline")}"></i>` : "";
    const tile = (h) => `<button class="files-home-device" data-device="${esc(h.id)}" title="${T("files.openFilesOf", { name: esc(label(h)) })} · ${T("files.newWindowHint", { mod: MOD })}"><span class="files-home-os">${osIcon(h)}</span><span class="files-home-name">${status(h)}<span>${esc(label(h))}</span></span><small>${esc(deviceState(h) === T("files.state.saved") ? h.host : deviceState(h))}</small></button>`;
    return `<div class="files-home files-start">
      <section><h3>${T("files.devices")}</h3><div class="files-home-devices">${devices.map(tile).join("")}<button class="files-home-device add" data-action="add-device"><span class="files-home-os">${I("E710")}</span><span class="files-home-name">${T("files.addLocation")}</span><small>Mac · Windows · Linux</small></button></div></section>
      <section><h3>${T("files.recentFolders")}</h3>${recentFolderRows(S.query)}</section>
    </div>`;
  }
  function renderNetwork() {
    cancelPreview();
    previewModal = false;
    layer.querySelector(".files-preview").hidden = true;
    layer.classList.remove("has-preview", "gallery-view");
    const { html, devices, found, peers } = networkData();
    morph(layer.querySelector(".files-panes"), html);
    if (!MAC) {
      const title = explorerHome ? T("files.home") : T("files.network");
      layer.querySelector(".files-network h2").textContent = title;
      if (explorerHome) layer.querySelector(".files-network header p").textContent = T("files.home.lead");
      updateExplorerAddress();
      const tab = layer.querySelector('.files-tab.on > span');
      if (tab) tab.innerHTML = `${I(explorerHome ? "E80F" : "E774")}${title}`;
    }
    layer.querySelector("[data-status]").textContent =
      T("files.status.savedDevices", { count: devices.length });
    layer.querySelector("[data-location]").textContent = T("files.network");
    layer.querySelector("[data-footer-path]").replaceChildren();
    delete layer.querySelector("[data-footer-path]").dataset.footerLocation;
    layer.querySelector(".files-folder-title").textContent = T("files.network");
    for (const a of [
      "copy",
      "cut",
      "paste",
      "rename",
      "trash",
      "undo",
      "mkdir",
      "up",
      "view",
      "split",
      "hidden",
      "settings",
      "more",
      "native",
      "forward",
      "sort",
      "details",
      "new",
    ])
      layer.querySelector(`[data-action="${a}"]`)?.setAttribute("disabled", "");
    layer.querySelector('[data-action="back"]').disabled = host.id === NETWORK;
    // Transfers that need attention stay in view on Home/Network too.
    jobsHomeView = true;
    renderJobs();
    layer.querySelector(".files-panes").ondblclick = (e) => {
      const card = e.target.closest("[data-device-card]");
      if (card && !e.target.closest("button"))
        launch(hostById(card.dataset.deviceCard));
    };
    layer.querySelectorAll("[data-found-device]").forEach(
      (b) =>
        (b.onclick = () => {
          const f = (b.dataset.foundKind === "peer" ? peers : found)[
            Number(b.dataset.foundDevice)
          ];
          if (b.dataset.foundKind === "peer" && f.files_only) return addTailnetFiles(f);
          openEdit({
            host: f.dns || f.host || f.ip,
            name: f.name,
            os: f.files_only ? "linux" : f.os || "mac",
            kind: f.files_only ? "files" : f.os === "windows" && !f.itda ? "rdp" : "",
          });
        }),
    );
  }

  function explorerChrome() {
    const title = layer.querySelector(".files-title"), tools = layer.querySelector(".files-tools");
    const get = action => layer.querySelector(`[data-action="${action}"]`);
    // Labels by message ID: I18N.apply() follows a language change.
    const named = (b, key) => { b.title = T(key); b.setAttribute("aria-label", T(key)); b.dataset.i18nAttr = labelled(key); delete b.dataset.i18n; };
    const button = (action, key, glyph, text = false) => {
      const b = document.createElement("button");
      b.className = "btn sm"; b.dataset.action = action; named(b, key);
      b.innerHTML = `${glyph ? I(glyph) : ""}${text ? `<span data-i18n="${key}">${T(key)}</span><span class="files-chevron" aria-hidden="true">⌄</span>` : ""}`;
      return b;
    };
    const divider = () => Object.assign(document.createElement("span"), {className:"files-command-divider"});
    const nav = title.querySelector(".files-nav"), up = get("up"), refresh = get("refresh"), searchBox = title.querySelector("[data-search]");
    up.innerHTML = '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 20V4M5 11l7-7 7 7"/></svg>';
    nav.append(up, refresh);
    const address = document.createElement("div"); address.className = "files-explorer-address";
    const folderTitle = title.querySelector(".files-folder-title"); folderTitle.hidden = true;
    const cut = get("cut"), copy = get("copy"), paste = get("paste"), rename = get("rename"), trash = get("trash"), more = get("more"), viewButton = get("view");
    title.replaceChildren(button("locations-toggle", "files.chooseLocation", "E774"), nav, address, searchBox, folderTitle);
    const locations = get("locations-toggle");
    locations.setAttribute("aria-controls", "files-locations-sidebar");
    locations.setAttribute("aria-expanded", "false");
    layer.querySelector(".files-sidebar").id = "files-locations-sidebar";
    layer.prepend(layer.querySelector(".files-tabs"));
    [[cut,"files.cut","E8C6"],[copy,"files.copy","E8C8"],[paste,"files.paste","E77F"],[rename,"files.rename","E70F"],[trash,"files.moveToTrash","E74D"]].forEach(([b,key,glyph])=>{named(b,key);b.innerHTML=I(glyph);});
    viewButton.innerHTML = `${I("E8FD")}<span data-i18n="files.view">${T("files.view")}</span><span class="files-chevron" aria-hidden="true">⌄</span>`;
    viewButton.title = T("files.view"); viewButton.setAttribute("aria-haspopup","menu");
    const newButton = button("new","files.new","E710",true), sort = button("sort","files.sort","E8CB",true), details = button("details","files.details","E890");
    details.innerHTML = `<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="4" width="18" height="16" rx="2"/><path d="M14 4v16M17 8h1M17 12h1M17 16h1"/></svg><span data-i18n="files.details">${T("files.details")}</span>`;
    [newButton,sort,more].forEach(b=>b.setAttribute("aria-haspopup","menu"));
    tools.replaceChildren(newButton,divider(),cut,copy,paste,rename,trash,divider(),sort,viewButton,more,Object.assign(document.createElement("span"),{className:"spacer"}),details);
    layer.querySelector(".files-current-places").hidden = true;
    address.addEventListener("click", e=>{if(!networkMode&&!e.target.closest("button,input"))editExplorerAddress();});
    address.addEventListener("focusout", e=>{if(!address.contains(e.relatedTarget))address.classList.remove("editing");});
  }
  function updateExplorerAddress() {
    if (MAC || !layer) return;
    const el = layer.querySelector(".files-explorer-address"), p = panes[active];
    const title = networkMode ? explorerHome ? T("files.home") : T("files.network") : active === "local" ? T("files.thisPC") : label(host);
    const key = `${networkMode}:${title}:${active}:${p.path}`;
    if (el.dataset.explorerLocation === key) return;
    el.dataset.explorerLocation = key; el.classList.remove("editing");
    el.title = networkMode ? title : `${title} › ${p.path}`;
    el.innerHTML = `${I(networkMode ? explorerHome ? "E80F" : "E774" : active === "local" ? "E7F8" : "E7F4")}<span class="files-address-root">${esc(title)}</span>${networkMode ? "" : `<span aria-hidden="true">›</span><nav class="files-breadcrumbs" aria-label="${T("files.folderPath")}">${crumbs(p.path,active)}</nav><input class="input" data-path="${active}" aria-label="${T("files.address")}" value="${esc(p.path)}">`}`;
    layer.querySelector("[data-search]").placeholder = T("files.searchIn", { name: networkMode ? title : p.path.split(/[\\/]/).filter(Boolean).pop() || title });
  }
  function editExplorerAddress() {
    if (MAC || networkMode) return;
    const el=layer.querySelector(".files-explorer-address"); el.classList.add("editing");
    const input=el.querySelector("input"); input.value = panes[active].path; input.focus(); input.select();
  }
  function browserClick(e) {
    if (S.page !== "files" || e.target.closest(".files-layer") || !e.target.closest(".files-home")) return;
    const recent = e.target.closest("[data-recent]");
    if (recent) {
      const f = recentFolders().filter(x => !S.query || `${x.path} ${label(hostById(x.id))}`.toLowerCase().includes(S.query.toLowerCase()))[Number(recent.dataset.recent)];
      if (f) launch(hostById(f.id), inNewWindow(e), f.path);
      return;
    }
    const device = e.target.closest("[data-device]");
    if (device) return launch(hostById(device.dataset.device), inNewWindow(e));
    const native = e.target.closest("[data-native-device]");
    if (native) {
      nativePending.add(native.dataset.nativeDevice);
      send("files", { id: native.dataset.nativeDevice, window: pageToken, op: "finder" });
      return;
    }
    const screen = e.target.closest("[data-screen-device]");
    if (screen) return connect(screen.dataset.screenDevice);
    const action = e.target.closest("[data-action]")?.dataset.action;
    if (action === "scan") return send("scan");
    if (action === "add-device") return openEdit();
    if (action === "locations") {
      locationsPending = true;
      return send("file_locations");
    }
    const found = e.target.closest("[data-found-device]");
    if (found) {
      const data = networkData(S.query);
      const f = (found.dataset.foundKind === "peer" ? data.peers : data.found)[Number(found.dataset.foundDevice)];
      if (found.dataset.foundKind === "peer" && f?.files_only) return addTailnetFiles(f);
      if (f) openEdit({ host: f.dns || f.host || f.ip, name: f.name, os: f.files_only ? "linux" : f.os || "mac", kind: f.files_only ? "files" : f.os === "windows" && !f.itda ? "rdp" : "" });
    }
  }
  function browserSearch() {
    const devices = networkData(S.query).devices;
    if (!devices.length) return toast(T("files.noMatchingDevice"), "E946");
    if (devices.length === 1) launch(devices[0]);
    else document.querySelector('.files-home [data-device]')?.focus();
  }
  function startFileConnect(payload) {
    const attempt = { ...payload, seq: ++sequence };
    setup.connectSeq = attempt.seq;
    call("connect", attempt);
  }

  // `password`: the device's own, typed in its editor but not saved. It goes with this first
  // automatic connection only, and only when the files sign in as the device does (the app
  // checks that again); a failed attempt or a separate file login asks for one in the form.
  function open(h, reuse = false, password = "", folder = null) {
    if (!h) return;
    if (host && host.id !== h.id) {
      if (layer) {
        // Open the device in this tab; other tabs keep their own devices and connections.
        saveTab();
        tabSwitch ||= { previous: host };
      } else {
        if (host.id !== NETWORK) call("release");
        layer?.remove();
        layer = null;
        undo.length = 0;
      }
    }
    useHost(h);
    showSetup(folder);
    const f = h.files || {};
    if (reuse && (h.login_user || f.user || f.account || f.share || f.method === "smb")) {
      setupStarted = true;
      setup.querySelector("[data-connect]").disabled = true;
      setup.classList.add("is-connecting");
      setup.querySelector("[data-close]").focus();
      const own = password && h.kind === "files" && !f.host && !f.port && !f.user && !f.account && !h.account;
      startFileConnect({ options: { ...f, method: f.method || "auto" }, reuse: true, ...(own ? { device_password: password } : {}) });
    }
  }
  function closeSetup() {
    const dialog = setup;
    setup = null;
    dialog?.sshPrompt?.abort();
    dialog?.remove();
  }
  function showSetup(folder = null) {
    const returnFocus = document.activeElement;
    closeSetup();
    setupStarted = false;
    const f = host.files || {};
    const account = f.account || "";
    setup = document.createElement("div");
    setup.initialFolder = folder;
    setup.className = "files-prompt";
    setup.style.cssText =
      "position:fixed;inset:0;z-index:3700;background:#0004;display:flex;align-items:center;justify-content:center";
    // Shown as the device's own address and port until the files get their own.
    const [deviceAddress] = splitAddress(host.host);
    const address = f.host || deviceAddress;
    const shownPort = f.port || defaultFilesPort(host);
    setup.innerHTML = `<form class="dialog files-setup" role="dialog" aria-modal="true" aria-labelledby="files-setup-title" tabindex="-1" novalidate><div class="body"><h2 id="files-setup-title">${icon(true)} ${T("files.setup.title", { name: esc(label(host)) })}</h2><p class="lead">${T("files.setup.lead")}</p>
      <div class="field"><label>${T("files.setup.account")}</label><select class="input" name="account"><option value="">${T("files.setup.deviceAccount")}${host.login_user ? ` · ${esc(host.login_user)}` : ""}</option>${S.accounts.map((a) => `<option value="${esc(a.id)}">${esc(a.name || a.user)} · ${esc(a.user)}</option>`).join("")}<option value="custom">${T("files.setup.custom")}</option></select></div>
      <div class="field files-custom" style="margin-top:12px"><label>${T("files.setup.user")}</label><input class="input" name="user" value="${esc(f.user || "")}" autocomplete="username"></div>
      <details class="files-password"><summary>${T("files.setup.password")}</summary><div class="field"><label>${T("files.setup.passwordLabel")}</label><input class="input" name="password" type="password" autocomplete="current-password" placeholder="${T("files.setup.passwordPh")}"></div><label class="check"><input name="save_password" type="checkbox" checked>${MAC ? T("files.setup.savePassword.mac") : T("files.setup.savePassword.win")}</label></details>
      <details class="files-advanced"><summary>${T("files.connectionSettings")}</summary><div class="field"><label>${T("files.setup.method")}</label><select class="input" name="method"><option value="auto">${T("files.setup.auto")}</option><option value="sftp">SSH / SFTP</option><option value="smb">${T("files.setup.smb", { app: nativeName() })}</option></select></div><div class="row"><div class="field" style="flex:1"><label>${T("files.setup.host")}</label><input class="input" name="host" value="${esc(address)}"></div><div class="field" style="width:90px"><label>${T("share.port")}</label><input class="input" name="port" type="number" min="1" max="65535" value="${shownPort}"></div></div><div class="field"><label>${T("files.setup.path")}</label><input class="input" name="path" value="${esc(f.path || "")}" placeholder="${T("files.setup.pathPh")}"></div><div class="field"><label>${T("files.setup.share")}</label><input class="input" name="share" value="${esc(f.share || "")}" placeholder="${T("files.setup.sharePh")}"></div><p class="hint">${T("files.setup.autoHint", { app: nativeName() })}</p><p class="hint">${T("files.setup.smbRetry", { app: nativeName() })}</p></details>
      <p class="hint">${T("files.setup.hint")}</p><div class="files-dialog-error" role="alert"></div></div><div class="foot"><button type="button" class="btn" data-close>${T("common.cancel")}</button><button type="submit" class="btn primary" data-connect>${T("files.openFiles")}</button></div></form>`;
    document.body.append(setup);
    const form = setup.querySelector("form");
    form.querySelectorAll("summary").forEach(el => { el.tabIndex = 0; });
    form.querySelectorAll(".field").forEach(field => {
      const control = field.querySelector("input,select");
      control.id = `files-setup-${control.name}`;
      field.querySelector("label").htmlFor = control.id;
    });
    const progress = document.createElement("div");
    progress.className = "files-connect-progress";
    progress.setAttribute("role", "status");
    progress.innerHTML = `<span class="files-spinner" aria-hidden="true"></span><strong>${T("files.setup.connecting", { name: esc(label(host)) })}</strong><span>${T("files.setup.connectingSub")}</span>`;
    setup.querySelector(".body").prepend(progress);
    setup.querySelector('[name="account"]').value = account;
    setup.querySelector('[name="method"]').value = f.method || "auto";
    const refresh = () => {
      setup.querySelector(".files-custom").hidden =
        setup.querySelector('[name="account"]').value !== "custom";
    };
    setup.querySelector('[name="account"]').onchange = refresh;
    refresh();
    setup.querySelector("[data-close]").onclick = () => {
      pendingDeviceDrop = null;
      if (tabSwitch) {
        if (setupStarted && !fileTabs.some(t => t.host?.id === host.id)) call("disconnect");
        closeSetup();
        restorePreviousDevice();
        return;
      }
      if (setupStarted) {
        call("disconnect");
        layer?.remove();
        layer = null;
      }
      closeSetup();
      if (!layer && window.ITDA_FILE_HOST) network();
      if (returnFocus?.isConnected && returnFocus !== document.body) returnFocus.focus({ preventScroll: true });
    };
    form.onsubmit = (e) => {
      e.preventDefault();
      if (form.querySelector("[data-connect]").disabled) return;
      const value = (n) => setup.querySelector(`[name="${n}"]`).value.trim();
      const port = Number(value("port"));
      if (
        !value("host") ||
        !Number.isInteger(port) ||
        port < 1 ||
        port > 65535 ||
        (value("account") === "custom" && !value("user"))
      ) {
        fail(T("files.setup.invalid"));
        return;
      }
      host.files = {
        method: value("method"),
        account: value("account"),
        // Left as shown, the address and port keep following the device's (so a port written
        // with its address still counts); only a change becomes the files' own.
        host: !f.host && value("host") === deviceAddress ? "" : value("host"),
        port: !f.port && port === shownPort ? 0 : port,
        user: value("account") === "custom" ? value("user") : "",
        path: value("path"),
        share: value("share"),
        engine: f.engine || "auto",
      };
      setupStarted = true;
      setup.querySelector("[data-connect]").disabled = true;
      setup.classList.add("is-connecting");
      setup.querySelector("[data-close]").focus();
      setup.querySelector(".files-dialog-error").textContent = "";
      startFileConnect({
        options: host.files,
        password: setup.querySelector('[name="password"]').value,
        save_password: setup.querySelector('[name="save_password"]').checked,
      });
    };
    setup.addEventListener("keydown", (e) => {
      e.stopPropagation();
      if (e.key === "Escape" && !e.isComposing) {
        e.preventDefault();
        form.querySelector("[data-close]").click();
      }
      if (e.key !== "Tab" || e.ctrlKey || e.metaKey || e.altKey) return;
      const controls = modalFocusable(form).filter(control => {
        const collapsed = control.closest("details:not([open])");
        return !collapsed || control === collapsed.querySelector("summary");
      });
      e.preventDefault();
      const current = controls.indexOf(document.activeElement);
      const next = current < 0 ? (e.shiftKey ? controls.length - 1 : 0)
        : (current + (e.shiftKey ? -1 : 1) + controls.length) % controls.length;
      (controls[next] || form).focus();
    });
    setup.querySelector('[name="account"]').focus();
  }
  let booted = false;
  function boot() {
    if (!window.ITDA_FILE_HOST || booted) return;
    if (window.ITDA_FILE_HOST === NETWORK) {
      booted = true;
      network();
      return;
    }
    const h = hostById(window.ITDA_FILE_HOST);
    if (!h) return;
    booted = true;
    document.body.classList.add("file-window");
    document.title = T("files.windowTitle", { name: label(h) });
    open(h, true, "", window.ITDA_FILE_PATH || null);
  }
  function launch(h, newWindow = false, path = null, password = "") {
    if (!h) return;
    if (newWindow) return send("files_window", { id: h.id, new: true, path: path || (host?.id === h.id && layer && !networkMode && active === "remote" ? panes.remote.path : null) });
    if (host?.id === h.id && layer) {
      active = "remote"; networkMode = false; if (path) nav("remote", path); else renderPanes(); return;
    }
    open(h, true, password, path);
  }
  function restorePreviousDevice() {
    const { previous, remoteListing } = tabSwitch;
    tabSwitch = null;
    useHost(previous);
    if (remoteListing?.seq === panes.remote.seq) message(remoteListing);
    else renderPanes();
    layer.querySelector(networkMode ? "[data-search]" : ".files-list")?.focus({ preventScroll: true });
  }
  // A connection opened inside an existing window fills the current tab only.
  function adopt(data, folder) {
    const previous = tabSwitch?.previous;
    tabSwitch = null;
    closeSetup();
    networkMode = false;
    returnPage = null;
    Object.assign(panes.remote, emptyPane(), { path: data.path, home: data.path, entries: data.entries, history: [data.path], at: 0 });
    if (!panes.local.home) Object.assign(panes.local, emptyPane(), { path: data.local_path, home: data.local_path, entries: data.local_entries, history: [data.local_path], at: 0 });
    active = "remote";
    clearTimeout(searchTimer); search = "";
    layer.querySelector("[data-search]").value = "";
    previewKey = "";
    saveTab();
    releaseUnused(previous);
    rememberFolder();
    renderPanes();
    renderJobs();
    if (folder) nav("remote", folder);
    layer.querySelector(".files-list")?.focus({ preventScroll: true });
    if (pendingDeviceDrop?.id === host.id) {
      const { drag: d, move } = pendingDeviceDrop;
      pendingDeviceDrop = null;
      transfer(d.side, d.path, d.names, "remote", panes.remote.path, move, host.id, d.side === "remote" ? { id: d.host } : null);
    }
  }
  function workspace(data, folder) {
    if (fileWindow()) send("files_window_context", { window: fileWindow(), id: host.id, page: pageToken });
    networkMode = host.id === NETWORK;
    closeSetup();
    layer?.remove();
    Object.assign(panes.local, emptyPane(), {
      path: data.local_path,
      home: data.local_path,
      entries: data.local_entries,
      history: [data.local_path],
      at: 0,
    });
    Object.assign(panes.remote, emptyPane(), {
      path: data.path,
      home: data.path,
      entries: data.entries,
      history: [data.path],
      at: 0,
    });
    active = "remote";
    split = false;
    clearTimeout(searchTimer); search = "";
    returnPage = null;
    undo.length = 0;
    layer = document.createElement("div");
    previewKey = ""; ++previewSeq;
    fileTabs.length = 0; currentTab = ++tabId; fileTabs.push({ id: currentTab, host }); folderCache.clear(); columnRequests.clear();
    layer.className = `files-layer ${MAC ? "mac" : "windows"}`;
    // Labels by message ID (data-i18n*): I18N.apply() follows a language change.
    const tool = (action, glyph, key) =>
      `<button class="btn sm" data-action="${action}" title="${T(key)}" aria-label="${T(key)}" data-i18n-attr="${labelled(key)}">${I(glyph)}</button>`;
    const textTool = (action, key) => `<button class="btn sm" data-action="${action}" data-i18n="${key}">${T(key)}</button>`;
    const placeButton = (attrs, glyph, key) => `<button class="btn subtle" ${attrs} data-files-label="${key}">${I(glyph)}${T(key)}</button>`;
    layer.innerHTML = `<div class="files-title"><div class="files-nav">${tool("back", "E72B", "files.back")}${tool("forward", "E76C", "files.forward")}</div>${icon(true)}<b>${esc(label(host))}</b><span class="files-folder-title"></span><span class="spacer"></span>${tool("view", "E80A", "files.view")}${tool("mkdir", "E8F4", "files.newFolder")}${tool("refresh", "E72C", "files.refresh")}${tool("more", "E712", "files.actions")}${tool("settings", "E713", "files.connectionSettings")}${tool("native", "E8A7", MAC ? "files.openIn.mac" : "files.openIn.win")}<input class="input files-search" placeholder="${T("files.search")}" aria-label="${T("files.search.aria")}" data-i18n-attr="placeholder:files.search;aria-label:files.search.aria" data-search></div>
      <nav class="files-tabs" aria-label="${T("files.tabs")}" data-i18n-attr="aria-label:files.tabs"></nav><aside class="files-preview" hidden></aside><nav class="files-locations" aria-label="${T("files.locations")}" data-i18n-attr="aria-label:files.locations"></nav><div class="files-tools">${tool("up", "E80F", "files.up")}${tool("copy", "E8C8", "files.copy")}${textTool("cut", "files.cut")}${textTool("paste", "files.paste")}${tool("rename", "E70F", "files.rename")}${tool("trash", "E74D", "files.toTrash")}${tool("undo", "E81C", "files.undo")}<span class="spacer"></span>${textTool("split", "files.split")}${textTool("hidden", "files.hiddenFiles")}${textTool("transfers", "files.transferHistory")}</div>
      <div class="files-error" hidden role="alert"></div><div class="files-body"><aside class="files-sidebar"><div data-network-sidebar></div><div class="files-current-places"><h4 data-i18n="files.favorites">${T("files.favorites")}</h4>${placeButton('data-bookmark="home"', "E80F", "files.homeFolder")}${placeButton('data-bookmark="Downloads"', "E8B7", "files.place.downloads")}${placeButton('data-bookmark="Documents"', "E8A5", "files.place.documents")}${placeButton('data-bookmark="Desktop"', "E7F4", MAC ? "files.place.desktop.mac" : "files.place.desktop")}<h4 data-i18n="files.sidebar.locations">${T("files.sidebar.locations")}</h4><button class="btn subtle" data-side="remote">${I("E7F4")}${esc(label(host))}</button>${placeButton('data-side="local"', "E7F8", MAC ? "files.here.mac" : "files.here.pc")}<h4 data-i18n="files.manage">${T("files.manage")}</h4>${placeButton('data-bookmark=".itda-trash"', "E74D", "files.trash")}</div></aside><div class="files-panes"></div></div><div class="files-jobs" role="region" aria-label="${T("files.transfers.aria")}" data-i18n-attr="aria-label:files.transfers.aria" hidden></div><div class="files-status"><div data-footer-path></div><span data-status></span><span class="files-selection-status" role="status" aria-atomic="true"></span><span data-location></span></div>`;
    document.body.append(layer);
    {
      const title = layer.querySelector(".files-title");
      const views = document.createElement("div");
      views.className = "files-view-switch";
      views.setAttribute("role", "group");
      views.setAttribute("aria-label", T("files.viewAs")); views.dataset.i18nAttr = "aria-label:files.viewAs";
      views.innerHTML = viewModes.map((mode,i) => `<button class="btn sm" data-mode="${mode}" title="${viewLabels()[i]}" aria-label="${viewLabels()[i]}" data-i18n-attr="${labelled(`files.view.${mode}`)}">${["<svg viewBox='0 0 20 20' aria-hidden='true'><path d='M3 3h5v5H3zM12 3h5v5h-5zM3 12h5v5H3zM12 12h5v5h-5z'/></svg>","<svg viewBox='0 0 20 20' aria-hidden='true'><path d='M3 4h2M8 4h9M3 10h2M8 10h9M3 16h2M8 16h9'/></svg>","<svg viewBox='0 0 20 20' aria-hidden='true'><path d='M2 3h16v14H2zM7 3v14M13 3v14'/></svg>","<svg viewBox='0 0 20 20' aria-hidden='true'><path d='M2 3h16v10H2zM2 16h4M8 16h4M14 16h4'/></svg>"][i]}</button>`).join("") + (MAC ? tool("sort", "E8CB", "files.sortFoldersFirst") : "") + tool("preview", "E890", "files.previewPane");
      views.querySelector('[data-action="sort"]')?.setAttribute("aria-haspopup", "menu");
      title.insertBefore(views, title.querySelector('[data-action="view"]'));
      if (MAC) layer.querySelector('[data-side="remote"]').remove();
      if (MAC) {
      const resize = document.createElement("div");
      resize.className = "files-sidebar-resizer";
      resize.dataset.resizeSidebar = "";
      resize.tabIndex = 0;
      resize.setAttribute("role", "separator");
      resize.setAttribute("aria-label", T("files.sidebarWidth")); resize.dataset.i18nAttr = "aria-label:files.sidebarWidth";
      resize.setAttribute("aria-orientation", "vertical");
      resize.setAttribute("aria-valuemin", "150");
      resize.setAttribute("aria-valuemax", "320");
      resize.setAttribute("aria-valuenow", "200");
      layer.append(resize);
      }
    }
    if (!MAC) explorerChrome();
    layer.querySelector(".files-title").addEventListener("pointerdown", (e) => {
      if (MAC && e.button === 0 && !e.target.closest("button,input")) send("files_drag");
    });
    layer.addEventListener("pointerdown", e => {
      if (!e.target.closest('.files-sidebar,[data-action="locations-toggle"]')) {
        layer.classList.remove("locations-open");
        layer.querySelector('[data-action="locations-toggle"]')?.setAttribute("aria-expanded", "false");
      }
    }, true);
    layer.addEventListener("focusin", e => {
      if (layer.classList.contains("locations-open") && !e.target.closest('.files-sidebar,[data-action="locations-toggle"]')) {
        layer.classList.remove("locations-open");
        layer.querySelector('[data-action="locations-toggle"]')?.setAttribute("aria-expanded", "false");
      }
    });
    layer.addEventListener("pointerdown", resizeStart, true);
    layer.addEventListener("click", click);
    layer.addEventListener("dblclick", dblclick);
    if (CHROME) {
      const bar = layer.querySelector(".files-tabs");
      // The tab row's empty space moves the window; double-click maximizes or restores.
      const empty = (e) => e.target === bar;
      bar.addEventListener("mousedown", (e) => { if (e.button === 0 && empty(e) && e.detail === 1) windowControl("drag"); });
      bar.addEventListener("dblclick", (e) => { if (empty(e)) windowControl("maximize"); });
      bar.addEventListener("click", (e) => { const b = e.target.closest("[data-window]"); if (b) { e.stopPropagation(); windowControl(b.dataset.window); } });
    }
    // A pinch arrives as ctrl+wheel: zoom the preview under it, and never the whole window
    // (the home's own ctrl+wheel zoom stays outside the file browser).
    let wheelPinch = 0, gestureScale = 1;
    layer.addEventListener("wheel", e => {
      if (!e.ctrlKey) return;
      e.preventDefault(); e.stopPropagation();
      wheelPinch = performance.now();
      if (e.target.closest(".files-preview-content")) zoomBy(Math.exp(-e.deltaY * (e.deltaMode ? 0.05 : 0.01)), e.clientX, e.clientY);
    }, { passive: false });
    // WebKit may report a pinch as gesture events instead (used only when no ctrl+wheel came).
    layer.addEventListener("gesturestart", e => { e.preventDefault(); gestureScale = 1; });
    layer.addEventListener("gesturechange", e => {
      e.preventDefault();
      if (performance.now() - wheelPinch < 200 || !e.target.closest?.(".files-preview-content")) return;
      zoomBy(e.scale / gestureScale, e.clientX, e.clientY);
      gestureScale = e.scale;
    });
    layer.addEventListener("gestureend", e => e.preventDefault());
    layer.addEventListener("contextmenu", context);
    layer.addEventListener("pointerdown", pointerDown);
    layer.addEventListener("dragstart", e => { if (!e.target.closest("input,textarea")) e.preventDefault(); });
    layer.addEventListener("selectstart", e => { if (!e.target.closest("input,textarea,pre")) e.preventDefault(); });
    // Re-filter after a short pause in typing, not on every key in a large folder. The filter
    // the rows (and clicks on them) follow changes only with the repaint.
    layer.querySelector("[data-search]").oninput = (e) => {
      const typed = e.target.value;
      clearTimeout(searchTimer);
      searchTimer = setTimeout(() => {
        search = typed;
        for (const p of Object.values(panes)) {
          p.start = 0;
          p.scroll = 0;
        }
        renderPanes();
      }, 100);
    };
    saveTab();
    rememberFolder();
    renderPanes();
    renderJobs();
    // No device yet: this computer's own folders still need their home.
    if (host.id === NETWORK) call("local_home");
    if (folder) nav("remote", folder);
    layer.querySelector(networkMode ? "[data-search]" : ".files-list")?.focus({ preventScroll: true });
  }
  function visible(side) {
    const p = panes[side], key = [hidden, search, sorting.key, sorting.desc].join("|");
    if (p.cacheEntries === p.entries && p.cacheKey === key) return p.cache;
    p.cacheEntries = p.entries;
    p.cacheKey = key;
    return (p.cache = ordered(p.entries.filter(e => (hidden || !e.name.startsWith(".")) && e.name.toLocaleLowerCase().includes(search.toLocaleLowerCase()))));
  }
  const rowHeight = MAC ? 22 : 34;
  function resizeBy(handle, delta) {
    if (handle.hasAttribute("data-resize-sidebar")) {
      const width = layer.querySelector(".files-sidebar").getBoundingClientRect().width;
      const next = Math.max(150, Math.min(320, width + delta));
      layer.style.setProperty("--sidebar-width", `${next}px`);
      handle.setAttribute("aria-valuenow", String(Math.round(next)));
      return;
    }
    const table = handle.closest("table"), side = handle.closest("[data-pane]").dataset.pane;
    const widths = [...table.querySelectorAll("th")].map((th) => th.getBoundingClientRect().width);
    const index = Number(handle.dataset.resizeColumn), min = index === 0 ? 140 : 64;
    delta = Math.max(min - widths[index], Math.min(widths[index + 1] - 64, delta));
    widths[index] += delta;
    widths[index + 1] -= delta;
    columnWidths[side] = widths;
    table.querySelectorAll("col").forEach((col, i) => col.style.width = `${widths[i]}px`);
    handle.setAttribute("aria-valuenow", String(Math.round(widths[index])));
  }
  function resizeStart(e) {
    const handle = e.target.closest("[data-resize-column],[data-resize-sidebar]");
    if (!handle || e.button !== 0) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    handle.setPointerCapture(e.pointerId);
    let last = e.clientX;
    const move = (event) => { resizeBy(handle, event.clientX - last); last = event.clientX; };
    const done = () => {
      handle.removeEventListener("pointermove", move);
      handle.removeEventListener("pointerup", done);
      handle.removeEventListener("pointercancel", done);
      handle.removeEventListener("lostpointercapture", done);
    };
    handle.addEventListener("pointermove", move);
    handle.addEventListener("pointerup", done);
    handle.addEventListener("pointercancel", done);
    handle.addEventListener("lostpointercapture", done);
  }
  function rows(side) {
    const p = panes[side],
      items = visible(side),
      start = Math.min(p.start || 0, Math.max(0, items.length - 1)),
      end = Math.min(start + 160, items.length);
    const spacer = (n) =>
      n
        ? `<tr aria-hidden="true"><td colspan="4" style="height:${n * rowHeight}px;padding:0;border:0"></td></tr>`
        : "";
    return (
      spacer(start) +
      items
        .slice(start, end)
        .map((e, i) => {
          const size = `<td>${e.dir ? "—" : bytes(e.size)}</td>`, type = `<td>${esc(kind(e))}</td>`;
          return `<tr data-index="${i + start}" class="files-item ${p.selected.has(e.name) ? "selected" : ""}" aria-selected="${p.selected.has(e.name)}"><td><span class="files-name">${icon(e.dir, e.name)}<span>${esc(e.name)}${e.link ? " ↗" : ""}</span></span></td><td>${e.modified ? esc(new Date(e.modified * 1000).toLocaleString(I18N.locale, { dateStyle: "short", timeStyle: "short" })) : ""}</td>${MAC ? size + type : type + size}</tr>`;
        })
        .join("") +
      spacer(items.length - end)
    );
  }
  function ensureVisible(side, index) {
    if (!layer || index < 0) return;
    const el = layer.querySelector(`[data-pane="${side}"] .files-list`);
    if (!el) return;
    if (
      view === "list" &&
      (index < (panes[side].start || 0) ||
        index >= (panes[side].start || 0) + 160)
    ) {
      panes[side].start = Math.max(0, index - 20);
      el.querySelector("tbody").innerHTML = rows(side);
      el.scrollTop = index * rowHeight;
    }
    el.querySelector(`[data-index="${index}"]`)?.scrollIntoView({
      block: "nearest",
    });
  }
  function crumbs(path, side) {
    const sep = path.includes("\\") ? "\\" : "/";
    let built = path.startsWith(sep + sep)
      ? sep + sep
      : path.startsWith(sep)
        ? sep
        : "";
    return path
      .split(/[\\/]/)
      .filter(Boolean)
      .map((part, i) => {
        built += (built && !built.endsWith(sep) ? sep : "") + part;
        const target = /^[A-Za-z]:$/.test(built) ? built + sep : built;
        return `<button data-crumb="${side}" data-folder="${esc(target)}">${i ? '<span aria-hidden="true">›</span>' : ""}${esc(part)}</button>`;
      })
      .join("");
  }
  function pathHTML(side) {
    const p = panes[side];
    return `<div class="files-path"><strong>${side === "local" ? here() : esc(label(host))}</strong><nav class="files-breadcrumbs" aria-label="${T("files.folderPath")}">${crumbs(p.path, side)}</nav><input aria-label="${T("files.folderPath.input")}" value="${esc(p.path)}" data-path="${side}"></div>`;
  }
  function renderPanes({ keepColumnScroll = false } = {}) {
    if (!layer) return;
    const focusedSide = document.activeElement?.closest(".files-list")?.closest("[data-pane]")?.dataset.pane;
    const columnScroll = keepColumnScroll
      ? [...layer.querySelectorAll(".files-columns")].map(el => el.scrollLeft)
      : [];
    refreshNetwork();
    tabBar();
    if (networkMode) return;
    // Back from Home/Network: the history (if on) shows again. Only then, so a folder
    // listing doesn't rebuild the list under a focused job button.
    if (jobsHomeView) { jobsHomeView = false; renderJobs(); }
    layer.querySelector(".files-panes").ondblclick = null;
    layer
      .querySelectorAll("[data-action]")
      .forEach((b) => b.removeAttribute("disabled"));
    const sides = split ? ["local", "remote"] : [active];
    layer.querySelector(".files-panes").innerHTML = sides
      .map((side) => {
        const p = panes[side];
        const list = visible(side);
        const cell = (e, i) =>
          `data-index="${i}" class="files-item ${p.selected.has(e.name) ? "selected" : ""}" aria-selected="${p.selected.has(e.name)}"`;
        return `<section class="files-pane ${side === active ? "active" : ""}" data-pane="${side}">${!MAC && split ? pathHTML(side) : ""}<div class="files-list" tabindex="0" role="group" aria-label="${side === "local" ? T("files.list.local") : T("files.list.remote")}">${view === "columns" ? columnHTML(side) : p.busy ? `<div class="files-note">${T("files.reading")}</div>` : !list.length ? `<div class="files-note">${T("files.empty")}</div>` : ["grid", "gallery"].includes(view) ? `<div class="files-grid ${view === "gallery" ? "files-gallery-strip" : ""}" role="listbox" aria-label="${T("files.files")}" aria-multiselectable="true">${list.map((e, i) => `<div role="option" ${cell(e, i)}>${icon(e.dir, e.name)}<span>${esc(e.name)}${e.link ? " ↗" : ""}</span></div>`).join("")}</div>` : `<table role="grid" aria-label="${T("files.files")}" aria-multiselectable="true"><colgroup>${(MAC ? [47, 25, 12, 16] : [42, 24, 22, 12]).map((w, i) => `<col style="width:${columnWidths[side]?.[i] ? `${columnWidths[side][i]}px` : `${w}%`}">`).join("")}</colgroup><thead><tr>${(MAC ? [["name", T("files.name")], ["modified", T("files.col.modified")], ["size", T("files.col.size")], ["kind", T("files.col.kind.mac")]] : [["name", T("files.name")], ["modified", T("files.col.modified")], ["kind", T("files.col.kind.win")], ["size", T("files.col.size")]]).map(([key, title], i) => `<th data-sort="${key}">${title}${sorting.key === key ? (sorting.desc ? " ▾" : " ▴") : ""}${i < 3 ? `<span data-resize-column="${i}" role="separator" aria-label="${T("files.col.width", { name: title })}" aria-orientation="vertical" tabindex="0"></span>` : ""}</th>`).join("")}</tr></thead><tbody>${rows(side)}</tbody></table>`}</div></section>`;
      })
      .join("");
    layer
      .querySelectorAll("[data-side]")
      .forEach((b) => b.classList.toggle("on", b.dataset.side === active));
    layer.querySelectorAll("[data-pane]").forEach((section) => {
      const side = section.dataset.pane,
        el = section.querySelector(".files-list");
      section.querySelectorAll("[data-resize-column]").forEach((handle) => {
        handle.setAttribute("aria-valuemin", handle.dataset.resizeColumn === "0" ? "140" : "64");
        handle.setAttribute("aria-valuemax", "5000");
        handle.setAttribute("aria-valuenow", String(Math.round(handle.closest("th").getBoundingClientRect().width)));
      });
      el.scrollTop = panes[side].scroll || 0;
      el.addEventListener("scroll", () => {
        const p = panes[side];
        p.scroll = el.scrollTop;
        if (view !== "list" || !el.querySelector("tbody")) return;
        const start = Math.max(0, Math.floor(el.scrollTop / rowHeight) - 20);
        if (Math.abs(start - (p.start || 0)) > 10) {
          p.start = start;
          el.querySelector("tbody").innerHTML = rows(side);
        }
      });
    });
    layer.querySelectorAll("[data-mode]").forEach((b) => {
      b.classList.toggle("on", b.dataset.mode === view);
      b.setAttribute("aria-pressed", String(b.dataset.mode === view));
    });
    if (focusedSide) layer.querySelector(`[data-pane="${focusedSide}"] .files-list`)?.focus({ preventScroll: true });
    layer.classList.toggle("has-preview", previewOn || view === "gallery");
    layer.classList.toggle("gallery-view", view === "gallery");
    layer.querySelectorAll(".files-columns").forEach((el, i) => { el.scrollLeft = columnScroll[i] ?? el.scrollWidth; });
    status();
    updatePreview();
  }
  function status() {
    if (!layer) return;
    const p = panes[active];
    if (!MAC) updateExplorerAddress();
    if (MAC) {
      const footer = layer.querySelector("[data-footer-path]"), key = `${host.id}:${active}:${p.path}`;
      if (footer.dataset.footerLocation !== key) { footer.innerHTML = pathHTML(active); footer.dataset.footerLocation = key; }
    }
    layer.querySelector("[data-status]").textContent =
      `${T("files.items", { count: visible(active).length })}${p.selected.size ? ` · ${T("files.selected", { count: p.selected.size })}` : ""}`;
    const selectionStatus = layer.querySelector(".files-selection-status");
    const focusedName = visible(active)[p.focus]?.name;
    const announcement = p.selected.size ? `${p.selected.has(focusedName) ? focusedName : [...p.selected][0]} · ${T("files.selected", { count: p.selected.size })}` : "";
    if (selectionStatus.textContent !== announcement) selectionStatus.textContent = announcement;
    layer.querySelector("[data-location]").textContent = p.path;
    layer.querySelector(".files-folder-title").textContent =
      p.path.split(/[\\/]/).filter(Boolean).pop() || p.path;
    layer.querySelector('[data-action="paste"]').disabled = !clipboard && !nativeFiles();
    const splitButton = layer.querySelector('[data-action="split"]');
    if (splitButton) splitButton.disabled = host.id === NETWORK;
    for (const a of ["copy", "cut", "rename", "trash"])
      layer.querySelector(`[data-action="${a}"]`).disabled = thisPC() || (a === "rename" && !MAC ? p.selected.size !== 1 : !p.selected.size);
    if (thisPC()) for (const a of ["paste", "new", "mkdir"]) layer.querySelector(`[data-action="${a}"]`)?.setAttribute("disabled", "");
    if (!MAC) {
      const at = historyIndex(p);
      layer.querySelector('[data-action="back"]').disabled = at <= 0 && !returnPage;
      layer.querySelector('[data-action="forward"]').disabled = at + 1 >= p.history.length;
      layer.querySelector('[data-action="up"]').disabled = p.path === "" || (!driveRoot(active, p.path) && parent(p.path) === p.path);
      const details = layer.querySelector('[data-action="details"]');
      details.setAttribute("aria-pressed", String(previewOn && previewKind === "details"));
    }
  }
  // Repeated Back/Forward can step past a history entry that is still loading.
  const historyIndex = (p) => Number.isInteger(p.pendingHistory) ? p.pendingHistory : p.at;
  // A new visit appends a path; Back and Forward select an existing index.
  function commitHistory(p, path, history) {
    if (history === true) {
      p.history.splice(p.at + 1, p.history.length, path);
      p.at = p.history.length - 1;
    } else if (Number.isInteger(history)) {
      p.at = history;
    }
  }
  function cacheFolder(key, listing) {
    folderCache.set(key, listing);
    if (folderCache.size > 64) folderCache.delete(folderCache.keys().next().value);
  }
  function nav(side, path, history = true) {
    const p = panes[side];
    cacheFolder(cacheKey(side, p.path), p.entries);
    p.seq = ++sequence;
    if (history === true) {
      p.start = 0;
      p.scroll = 0;
      p.focus = -1;
      p.selected.clear();
    }
    // A folder seen before shows at once from its last listing; the fresh one replaces it
    // when it arrives. Only an unseen folder shows "reading".
    const seen = folderCache.get(cacheKey(side, path));
    if (Array.isArray(seen) && path) {
      p.path = path;
      p.entries = seen;
      p.busy = false;
      p.pendingPath = null;
      p.pendingHistory = false;
      commitHistory(p, path, history);
      p.start = Math.min(p.start || 0, Math.max(0, seen.length - 160));
    } else {
      // Keep the current path and history until a new listing succeeds.
      p.busy = true;
      p.pendingPath = path;
      p.pendingHistory = history;
    }
    renderPanes();
    call("list", { side, path, seq: p.seq });
  }
  function refreshAfterFileChange(side) {
    const p = panes[side];
    // The visible remote folder belongs to the previous device during a switch.
    if (side === "remote" && tabSwitch) return;
    // Wait for the pending visit to choose which folder is still on screen.
    if (p.busy) p.refreshAfterVisit = true;
    else nav(side, p.path, false);
  }
  function finishListing(side) {
    const p = panes[side];
    const refresh = p.refreshAfterVisit;
    p.busy = false;
    p.pendingPath = null;
    p.pendingHistory = false;
    p.refreshAfterVisit = false;
    if (refresh && (side === "local" || !tabSwitch)) nav(side, p.path, false);
    else renderPanes();
  }
  function parent(path) {
    if (/^[A-Za-z]:[\\/]?$/.test(path)) return path.slice(0,2) + "\\";
    if (/^\\\\[^\\]+\\[^\\]+[\\]?$/.test(path)) return path.replace(/[\\]+$/, "");
    if (path === "/") return "/";
    const s = path.replace(/[\\/]+$/, "");
    const i = Math.max(s.lastIndexOf("/"), s.lastIndexOf("\\"));
    return i <= 0 ? "/" : s.slice(0, i) + (i === 2 && s[1] === ":" ? "\\" : "");
  }
  // "" is Windows' This PC (the drives); a drive root goes up to it.
  const child = (p, n) =>
    p === "" && /^[A-Za-z]:$/.test(n) ? n + "\\" : p.replace(/[\\/]+$/, "") + (p.includes("\\") ? "\\" : "/") + n;
  const thisPC = () => !MAC && active === "local" && panes.local.path === "" && !networkMode;
  // Only drive navigation happens on This PC: nothing there can be created, moved or pasted.
  const VIRTUAL_BLOCKED = ["mkdir", "new", "rename", "trash", "paste", "paste-internal", "cut", "copy", "undo"];
  const driveRoot = (side, path) => !MAC && side === "local" && /^[A-Za-z]:[\\/]?$/.test(path);
  const up = (side, path) => driveRoot(side, path) ? "" : parent(path);
  function select(side, index, e) {
    const p = panes[side];
    const items = visible(side);
    const item = items[index];
    if (!item) return;
    active = side;
    p.focus = index;
    if (e.shiftKey) {
      const lo = Math.min(p.anchor, index),
        hi = Math.max(p.anchor, index);
      if (!(e.metaKey || e.ctrlKey)) p.selected.clear();
      items.slice(lo, hi + 1).forEach((x) => p.selected.add(x.name));
    } else if (e.metaKey || e.ctrlKey) {
      p.selected.has(item.name)
        ? p.selected.delete(item.name)
        : p.selected.add(item.name);
      p.anchor = index;
    } else {
      p.selected = new Set([item.name]);
      p.anchor = index;
    }
    paintSelection();
    layer.querySelector(`[data-pane="${side}"] .files-list`)?.focus();
  }
  function paintSelection() {
    if (!layer) return;
    layer
      .querySelectorAll("[data-side]")
      .forEach((b) => b.classList.toggle("on", b.dataset.side === active));
    layer.querySelectorAll("[data-pane]").forEach((el) => {
      const side = el.dataset.pane,
        p = panes[side],
        items = visible(side);
      el.classList.toggle("active", side === active);
      el.querySelectorAll("[data-index]").forEach((row) => {
        const selected = p.selected.has(items[Number(row.dataset.index)]?.name);
        row.classList.toggle("selected", selected);
        row.setAttribute("aria-selected", String(selected));
      });
    });
    status();
    updatePreview();
  }
  function click(e) {
    if (e.target.closest(".files-sidebar button") && layer.classList.contains("locations-open")) {
      layer.classList.remove("locations-open");
      const toggle = layer.querySelector('[data-action="locations-toggle"]');
      toggle?.setAttribute("aria-expanded", "false"); toggle?.focus();
    }
    if (suppressClick) { suppressClick = false; e.preventDefault(); e.stopPropagation(); return; }
    const close = e.target.closest("[data-close-tab]");
    if (close) return closeTab(Number(close.dataset.closeTab));
    const recent = e.target.closest("[data-recent]");
    if (recent) {
      const folder = matchingFolders(search)[Number(recent.dataset.recent)];
      if (folder) launch(hostById(folder.id), inNewWindow(e), folder.path);
      return;
    }
    const tab = e.target.closest("[data-tab]");
    if (tab) return switchTab(Number(tab.dataset.tab));
    const retryColumn = e.target.closest("[data-column-retry]");
    if (retryColumn) {
      const side = retryColumn.closest("[data-pane]").dataset.pane;
      folderCache.delete(cacheKey(side, retryColumn.dataset.columnRetry));
      renderPanes({ keepColumnScroll: true });
      return;
    }
    const column = e.target.closest("[data-column-folder]");
    if (column) return nav(column.closest("[data-pane]").dataset.pane, column.dataset.columnFolder);
    const device = e.target.closest("[data-device]");
    if (device) {
      const h = hostById(device.dataset.device);
      if (!inNewWindow(e) && h?.id === host.id && layer && host.id !== NETWORK) {
        active = "remote";
        networkMode = false;
        renderPanes();
      } else launch(h, inNewWindow(e));
      return;
    }
    if (e.target.closest("[data-resize-column],[data-resize-sidebar]")) return;
    const mode = e.target.closest("[data-mode]");
    if (mode) {
      view = mode.dataset.mode;
      renderPanes();
      return;
    }
    const screen = e.target.closest("[data-screen-device]");
    if (screen) {
      const id = screen.dataset.screenDevice;
      if (S.sessions[id]?.state === "connected") send("focus", { id });
      else connect(id);
      return;
    }
    const native = e.target.closest("[data-native-device]");
    if (native) {
      nativePending.add(native.dataset.nativeDevice);
      send("files", { id: native.dataset.nativeDevice, window: pageToken, op: "finder" });
      return;
    }

    const crumb = e.target.closest("[data-crumb]");
    if (crumb) {
      active = crumb.dataset.crumb;
      nav(active, crumb.dataset.folder);
      return;
    }

    removeMenu();
    if (e.target.closest("[data-cancel-job], [data-dismiss-job]")) return;
    const action = e.target.closest("[data-action]");
    if (action) {
      act(action.dataset.action);
      return;
    }
    const s = e.target.closest("[data-side]");
    if (s) {
      // Windows: This PC lists the drives, and needs no connected device.
      const thisPC = !MAC && s.dataset.side === "local";
      if (!thisPC && !panes[s.dataset.side].home) return;
      if (networkMode && !MAC) { returnPage = explorerHome ? "home" : "network"; Object.assign(panes.local, { history: [], at: -1 }); }
      networkMode = false;
      if (thisPC) { active = "local"; clearTimeout(searchTimer); search = ""; layer.querySelector("[data-search]").value = ""; nav("local", ""); return; }
      active = s.dataset.side;
      clearTimeout(searchTimer); search = "";
      layer.querySelector("[data-search]").value = "";
      renderPanes();
      return;
    }
    const b = e.target.closest("[data-bookmark]");
    if (b) {
      if (!MAC && b.dataset.bookmark !== ".itda-trash") active = "local";
      if (!panes[active].home) return;
      if (networkMode && !MAC) { returnPage = explorerHome ? "home" : "network"; Object.assign(panes.local, { history: [], at: -1 }); }
      networkMode = false;
      nav(
        active,
        b.dataset.bookmark === "home"
          ? panes[active].home
          : child(panes[active].home, b.dataset.bookmark),
      );
      return;
    }
    const pane = e.target.closest("[data-pane]");
    if (!pane) return;
    active = pane.dataset.pane;
    const sort = e.target.closest("[data-sort]");
    if (sort) {
      setSort(sort.dataset.sort, sorting.key === sort.dataset.sort ? !sorting.desc : false);
      return;
    }
    const item = e.target.closest("[data-index]");
    if (item) {
      select(active, Number(item.dataset.index), e);
      const entry = visible(active)[Number(item.dataset.index)];
      if (view === "columns" && entry?.dir && !e.metaKey && !e.ctrlKey && !e.shiftKey) nav(active, child(panes[active].path, entry.name));
    }
    else if (!e.target.closest("input")) {
      panes[active].selected.clear();
      paintSelection();
    }
  }
  function dblclick(e) {
    if (e.target.closest(".files-preview-content img")) { zoomBy(1, e.clientX, e.clientY, zoom === null ? 1 : 0); return; }
    const item = e.target.closest("[data-index]");
    const pane = e.target.closest("[data-pane]");
    if (!item || !pane || panes[pane.dataset.pane].busy) return;
    const entry = visible(pane.dataset.pane)[Number(item.dataset.index)];
    if (entry.dir)
      nav(pane.dataset.pane, child(panes[pane.dataset.pane].path, entry.name));
    else if (entry.link)
      fail(T("files.linkOpen"));
    else
      call("open", {
        side: pane.dataset.pane,
        path: child(panes[pane.dataset.pane].path, entry.name),
      });
  }
  async function act(action) {
    if (action === "locations-toggle") {
      const open = layer.classList.toggle("locations-open");
      layer.querySelector('[data-action="locations-toggle"]').setAttribute("aria-expanded", String(open));
      if (open) layer.querySelector(".files-sidebar button:not([disabled])")?.focus();
      return;
    }
    if (action === "new-window") return launch(host, true);
    if (action === "new-tab") return newTab();
    if (action === "zoom-fit") { if (zoom === null) zoomBy(1, undefined, undefined, 1); else { zoom = null; applyZoom(); } return; }
    if (action === "preview" || action === "details") { previewOn = !(previewOn && previewKind === action); previewKind = action; previewKey = ""; renderPanes(); return; }
    if (action === "close-preview") { const restore = layer.querySelector(".files-preview").contains(document.activeElement) || previewCovers(); previewOn = false; previewModal = false; if (view === "gallery") view = "list"; previewKey = ""; renderPanes(); if (restore) layer.querySelector(`[data-pane="${active}"] .files-list`)?.focus(); return; }
    if (action === "network") return network();
    if (action === "explorer-home") return network("home");
    if (action === "scan") {
      send("scan");
      return;
    }
    if (action === "add-device") {
      openEdit();
      return;
    }
    if (action === "locations") {
      locationsPending = true;
      send("file_locations");
      return;
    }
    if (action === "native") {
      if (!networkMode && active === "local") {
        if (thisPC()) return;
        return call("reveal_folder", { side: "local", path: panes.local.path });
      }
      nativePending.add(host.id);
      call("finder");
      return;
    }
    if (networkMode && action === "refresh") {
      send("scan");
      return;
    }
    if (networkMode && action === "back" && host.id !== NETWORK) {
      networkMode = false;
      renderPanes();
      return;
    }
    if (
      networkMode &&
      !["close", "transfers", "back", "forward"].includes(action)
    )
      return;
    const p = panes[active];
    if (thisPC() && VIRTUAL_BLOCKED.includes(action)) { fail(T("files.thisPC.onlyOpen")); return; }
    if (action.startsWith("mode-")) { const mode = action.slice(5); if (viewModes.includes(mode)) {view = mode; renderPanes();} return; }
    if (action.startsWith("sort-")) { const value = action.slice(5); if (sortKeys.includes(value)) setSort(value); else if (["ascending","descending"].includes(value)) setSort(sorting.key, value === "descending"); return; }
    fail("");
    switch (action) {
      case "close":
        pendingDeviceDrop = null;
        cancelPreview();
        previewModal = false;
        if (window.ITDA_FILE_HOST) {
          send("files_window", { id: host.id, window: fileWindow(), close: true });
          return;
        }
        send("files_release_page", {page:pageToken});
        layer.remove();
        layer = null;
        removeMenu();
        document.title = "Itda";
        render();
        return;
      case "transfers":
        showTransferHistory = !showTransferHistory;
        renderJobs();
        return;
      case "new":
      case "sort": {
        const rect = layer.querySelector(`[data-action="${action}"]`).getBoundingClientRect();
        showMenu(action === "new" ? [["mkdir", T("files.folder")]] : [["sort-name", T("files.name"), sorting.key === "name"],["sort-modified", T("files.col.modified"), sorting.key === "modified"],["sort-kind", MAC ? T("files.col.kind.mac") : T("files.col.kind.win"), sorting.key === "kind"],["sort-size", T("files.col.size"), sorting.key === "size"],null,["sort-ascending", T("files.sort.asc"), !sorting.desc],["sort-descending", T("files.sort.desc"), sorting.desc]], rect.left, rect.bottom + 4, action);
        return;
      }
      case "more": {
        const rect = layer.querySelector('[data-action="more"]').getBoundingClientRect();
        showMenu([
          ["open", T("files.open")], ["preview", T("files.previewPane")], ["new-tab", T("files.tab.new")], ["new-window", T("files.newWindow", { key: `${MOD}N` })], ["mkdir", T("files.newFolder")],
          ["copy", T("files.copy")], ["cut", T("files.cut")], ["paste", T("files.paste")],
          ["rename", T("files.rename")], ["trash", T("files.moveToTrash")], ["undo", T("files.undo")],
          null, ["up", T("files.up")], ["goto", T("files.goto")],
          ["split", split ? T("files.split.off") : T("files.split")],
          ["hidden", hidden ? T("files.hidden.hide") : T("files.hidden.show")],
          ["transfers", T("files.transferHistory")], ["refresh", T("files.refresh")],
          null, ...(host.id === NETWORK ? [] : [["settings", T("files.connectionSettings.more")]]), ["native", MAC && active === "local" ? T("files.showInFinder") : MAC ? T("files.openIn.mac") : T("files.openIn.win")],
        ], rect.right - 210, rect.bottom + 4);
        return;
      }
      case "open": {
        const entry = p.entries.find((e) => p.selected.has(e.name));
        if (!entry) return;
        if (entry.link) return fail(T("files.linkOpen"));
        const path = child(p.path, entry.name);
        if (entry.dir) nav(active, path);
        else call("open", { side: active, path });
        return;
      }
      case "goto": {
        if (!MAC) { editExplorerAddress(); return; }
        const r = await prompt(T("files.goto.title"), `<div class="field"><label>${T("files.folderPath")}</label><input class="input" name="path" value="${esc(p.path)}"></div>`, [["cancel", T("common.cancel")], ["ok", T("files.go"), true]]);
        if (r.choice === "ok" && r.path.trim()) nav(active, r.path.trim());
        return;
      }
      case "settings":
        return showSetup();
      case "undo": {
        const i = undo.findLastIndex(u => u.host === host.id);
        if (i >= 0) call("undo", undo.splice(i, 1)[0].op);
        return;
      }
      case "refresh":
        return nav(active, p.path, false);
      case "back": {
        const at = historyIndex(p);
        if (at <= 0 && returnPage) { const page = returnPage; returnPage = null; return network(page); }
        if (at > 0) nav(active, p.history[at - 1], at - 1);
        return;
      }
      case "forward": {
        const at = historyIndex(p);
        if (at + 1 < p.history.length) nav(active, p.history[at + 1], at + 1);
        return;
      }
      case "up":
        return nav(active, up(active, p.path));
      case "hidden":
        hidden = !hidden;
        renderPanes();
        return;
      case "view":
        if (!MAC) {
          const rect = layer.querySelector('[data-action="view"]').getBoundingClientRect();
          showMenu([["mode-grid", T("files.view.large"), view === "grid"],["mode-list", T("files.details"), view === "list"],null,["preview", T("files.view.previewPane"), previewOn && previewKind === "preview", "menuitemcheckbox"],["details", T("files.view.detailsPane"), previewOn && previewKind === "details", "menuitemcheckbox"],["hidden", T("files.view.hiddenItems"), hidden, "menuitemcheckbox"]], rect.left, rect.bottom + 4, "view");
          return;
        }
        view = view === "list" ? "grid" : "list";
        renderPanes();
        return;
      case "split":
        if (host.id === NETWORK) return;
        split = !split;
        renderPanes();
        return;
      case "copy":
      case "cut":
        if (p.selected.size) {
          clipboard = {
            cid: randomId(),
            host: host.id,
            window: pageToken,
            side: active,
            path: p.path,
            names: [...p.selected],
            move: action === "cut",
          };
          send("files_clipboard", { clip: clipboard });
          status();
          if(nativeFiles()) {
            clipboard.seq=randomId();
            send("files_native_copy",{id:host.id,window:pageToken,seq:clipboard.seq,side:active,path:p.path,items:exportItems(active,clipboard.names)});
            toast(T("files.native.preparing"), "E8B7");
          }
        }
        return;
      case "paste":
        if(nativeFiles()) { send("files_native_paste",{id:host.id,window:pageToken,stamp:clipboard?.nativeStamp,side:active,path:p.path}); return; }
      case "paste-internal":
        // A remote selection stays on its device (maybe another tab's or window's): the copy
        // goes device to device. This computer's files paste into any tab.
        if (clipboard) {
          const clip = clipboard;
          const sent = await transfer(clip.side, clip.path, clip.names, active, p.path, clip.move, host.id, clip.side === "remote" ? { id: clip.host, window: clip.window, cid: clip.cid } : null);
          // A cut is used once, in every window (a cancelled paste keeps it).
          if (sent && clip.move) send("files_clipboard", { clip: { clear: clip.cid } });
        }
        return;
      case "mkdir":
      case "rename": {
        if (action === "rename" && p.selected.size !== 1) {
          fail(T("files.rename.pickOne"));
          return;
        }
        const name = action === "mkdir" ? T("files.newFolder") : [...p.selected][0];
        const r = await prompt(
          action === "mkdir" ? T("files.newFolder") : T("files.rename"),
          `<div class="field"><label>${T("files.name")}</label><input class="input" name="name" value="${esc(name)}"></div>`,
          [
            ["cancel", T("common.cancel")],
            ["ok", action === "mkdir" ? T("files.create") : T("files.rename.ok"), true],
          ],
        );
        if (r.choice !== "ok") return;
        call(action, {
          side: active,
          path: p.path,
          name: action === "mkdir" ? r.name : name,
          new_name: r.name,
        });
        return;
      }
      case "trash": {
        if (!p.selected.size) return;
        const r = await prompt(
          T("files.trash.title"),
          `<p>${T("files.trash.body", { count: p.selected.size })}</p>`,
          [
            ["cancel", T("common.cancel")],
            ["ok", T("files.moveToTrash"), true],
          ],
        );
        if (r.choice === "ok")
          for (const name of p.selected)
            call("trash", { side: active, path: p.path, name });
        return;
      }
    }
  }
  // `origin`: where remote source files live when that is another device (a tab or another
  // file window) than the destination `id`; the transfer then runs device to device.
  async function transfer(from, source, names, to, destination, move = false, id = host.id, origin = null, retry = null) {
    if (!names.length) return;
    const cross = from === "remote" && origin && (origin.id !== id || (origin.window && origin.window !== pageToken));
    if (id === NETWORK && to === "remote") {
      fail(T("files.transfer.noDevice"));
      return;
    }
    if (to === "local" && destination === "" && !MAC) {
      fail(T("files.transfer.thisPC"));
      return;
    }
    const dest = panes[to];
    // Names already there can be counted only for the folder on screen (of this device).
    const listed = dest.path === destination && (to === "local" || id === host.id);
    const collisions = listed ? names.filter((n) => dest.entries.some((e) => e.name === n)) : [];
    const deltaEligible = localRsyncAvailable && !move && from !== to;
    const partialFolder = retry?.partial?.dir && names.includes(retry.partial.name) ? retry.partial.name : "";
    const partialFile = retry?.partial && !retry.partial.dir && move && names.includes(retry.partial.name) ? retry.partial.name : "";
    // Merging is proposed only when the cut-off folder is all that is left: for the other
    // names it would replace files the person chose to keep.
    const policy = retry ? (partialFolder && names.length === 1 && retry.policy !== "compare" ? "replace" : retry.policy) : "keep";
    const option = (value, text) => `<option value="${value}" ${value === policy ? "selected" : ""}>${text}</option>`;
    const conflictField = `<div class="field">
      <label>${T("files.transfer.policy")}</label>
      <select class="input" name="policy" aria-describedby="files-prompt-policy-hint">
        ${option("keep", T("files.policy.keep"))}
        ${option("replace", T("files.policy.replace"))}
        ${option("compare", T("files.policy.compare"))}
        ${option("skip", T("files.policy.skip"))}
      </select>
      <p class="hint" id="files-prompt-policy-hint">${T(move ? "files.policy.compareMoveHint" : "files.policy.compareHint")}</p>
    </div>`;
    const cancelled = retry?.state === "cancelled", count = names.length;
    const retryLead = move ? cancelled ? T("files.retry.lead.cancelled.move", { count }) : T("files.retry.lead.failed.move", { count }) : cancelled ? T("files.retry.lead.cancelled.copy", { count }) : T("files.retry.lead.failed.copy", { count });
    const retryNote = retry ? `<div class="files-retry-note"><p>${retryLead}${retry.done ? ` ${T("files.retry.done", { count: retry.done })}` : ""}</p>${partialFolder ? `<p>${move ? T("files.retry.partialFolder.move", { name: esc(partialFolder) }) : T("files.retry.partialFolder.copy", { name: esc(partialFolder) })} ${names.length > 1 ? T("files.retry.mergeOthers") : T("files.retry.merge")} ${move ? T("files.retry.skipKeep.move") : T("files.retry.skipKeep.copy")}</p>` : ""}${partialFile ? `<p>${T("files.retry.partialFile", { name: esc(partialFile) })}</p>` : ""}<p class="hint">${move ? T("files.retry.check.move") : T("files.retry.check.copy")}</p></div>` : "";
    const r = await prompt(
      retry ? move ? T("files.transfer.retryMove") : T("files.transfer.retryCopy") : move ? T("files.transfer.move") : T("files.transfer.copy"),
      `${retryNote}<p><b>${esc(names.length === 1 ? names[0] : T("files.items", { count: names.length }))}</b></p><p class="hint">${esc(where(from, source, cross ? origin.id : id))} → ${esc(where(to, destination, id))}</p>${collisions.length ? `<p>${T("files.transfer.collisions", { count: collisions.length })}</p>` : listed ? "" : `<p class="hint">${T("files.transfer.unlisted")}</p>`}${conflictField}<details><summary>${T("files.transfer.options")}</summary><div class="field"><label>${T("files.transfer.engine")}</label><select class="input" name="engine"><option value="auto">${T("files.engine.auto")}</option><option value="sftp" ${retry?.engine === "sftp" ? "selected" : ""}>${T("files.engine.sftp")}</option><option value="rsync" ${deltaEligible ? "" : "disabled"} ${retry?.engine === "rsync" && deltaEligible ? "selected" : ""}>${T("files.engine.rsync")}</option></select></div><p class="hint">${T("files.engine.hint")}</p></details><p class="hint">${T(from === "remote" && to === "local" && !move ? "files.transfer.resumeDownload" : "files.transfer.resumeOther")}</p>${move ? `<p class="hint">${T("files.transfer.moveHint")}</p>` : ""}`,
      [
        ["cancel", T("common.cancel")],
        ["ok", retry ? move ? T("files.transfer.retryMoveButton") : T("files.transfer.retryCopyButton") : move ? T("transfers.move") : T("transfers.copy"), true],
      ],
    );
    if (r.choice !== "ok") return false;
    if (retry && (!jobs.has(retry.job) || [...transferRequests.values()].some(r => r.retryOf === retry.job))) return false;
    const req = randomId();
    transferRequests.set(req, { id, from, source, names, to, destination, move, policy: r.policy, engine: r.engine,
      fromId: cross ? origin.id : null, fromWindow: cross ? origin.window || pageToken : null, retryOf: retry?.job });
    if (transferRequests.size > 100) transferRequests.delete(transferRequests.keys().next().value);
    if (retry) renderJobs();
    send("files", { id, window: pageToken, op: "transfer", req,
        ...(cross ? { from_id: origin.id, from_window: origin.window || pageToken, ...(origin.cid ? { from_clip: origin.cid } : {}), ...(origin.drag ? { from_drag: origin.drag } : {}) } : {}),
        from,
        source,
        names,
        to,
        destination,
        move,
        policy: r.policy,
        engine: r.engine,
      });
    return true;
  }
  // The device of `id` in one of this window's tabs (its file connection is open here).
  function tabOf(id) { return fileTabs.find(t => (t.id === currentTab ? host : t.host)?.id === id); }
  // A failed or cancelled transfer, again for what is left: confirmed like any transfer, on
  // the devices it named; a closed source or destination is opened first, not retried blind.
  async function retryJob(key) {
    const j = jobs.get(key), r = j?.request;
    if (!r) return;
    const done = new Set(j.completed_names || []);
    const left = r.names.filter(n => !done.has(n));
    if (!left.length) {
      dismissTransfer(key);
      return toast(r.move ? T("files.retry.allDone.move") : T("files.retry.allDone.copy"), "E8B7");
    }
    const reopen = async (id, source) => {
      const h = hostById(id);
      const answer = await prompt(source ? T("files.reopen.title.source") : T("files.reopen.title.destination"), `<p>${h ? T("files.reopen.body", { name: esc(label(h)) }) : T("files.reopen.bodyUnknown")}</p>`, [["cancel", T("common.cancel")], ...(h ? [["open", T("files.reopen.open", { name: label(h) }), true]] : [])]);
      if (answer.choice === "open" && h) { newTab(); launch(h); }
    };
    // The destination device's connection is this window's tab on it.
    if (r.id !== NETWORK && (r.to === "remote" || (r.from === "remote" && !r.fromId)) && !tabOf(r.id)) return reopen(r.id, false);
    let origin = null;
    if (r.fromId) {
      if (tabOf(r.fromId)) origin = { id: r.fromId, window: pageToken };
      else if (r.fromWindow && r.fromWindow !== pageToken && !j.source_closed) origin = { id: r.fromId, window: r.fromWindow };
      else return reopen(r.fromId, true);
    }
    // Keep a failed automatic SFTP download on SFTP so it can find its checkpoint.
    const engine = r.engine === "auto" && j.engine === "sftp" && r.from === "remote" && r.to === "local" && !r.move
      ? "sftp" : r.engine;
    await transfer(r.from, r.source, left, r.to, r.destination, r.move, r.id, origin,
      { job: key, state: j.state, done: r.names.length - left.length, partial: j.partial, policy: r.policy, engine });
  }
  // A page's own transfer is cancelled as its own; one whose window closed is the app's.
  function cancelTransfer(key) {
    const j = jobs.get(key);
    if (!j) return;
    send("files", { id: j.id || host?.id, window: pageToken, op: j.orphan ? "cancel_background" : "cancel", job: key });
  }
  function dismissTransfer(key) {
    const j = jobs.get(key);
    if (j?.orphan || j?.persistent) { send("files", { id: j.id, window: pageToken, op: "dismiss_background", job: key }); dropJob(key); }
    jobs.delete(key); announcedJobs.delete(key);
    renderJobs(); transfersChanged();
  }
  // The main window lists the app's transfers (app.js); it is told when they change.
  function transfersChanged() { window.dispatchEvent(new Event("itda-transfers")); }
  // A transfer whose file window closed (an event with window "app", or the state snapshot
  // a page gets when it opens): shown and cancellable here like this page's own.
  function backgroundJob(m, live) {
    const previous = jobs.get(m.job) || {};
    // Events can cross (a snapshot, another thread's end): only a newer one counts, and
    // nothing brings back a dismissed one.
    if (droppedJobs.has(m.job) || (m.seq && previous.seq && m.seq <= previous.seq)) return;
    if (m.dismissed) {
      dropJob(m.job);
      jobs.delete(m.job); announcedJobs.delete(m.job); renderJobs(); transfersChanged(); return;
    }
    const r = m.request || {};
    const request = previous.request || (Array.isArray(r.names) ? { id: r.id || m.id, from: r.from, source: r.source, names: r.names, to: r.to, destination: r.destination,
      move: !!r.move, policy: r.policy, engine: r.engine, fromId: r.from_id || null, fromWindow: null } : null);
    jobs.set(m.job, { ...previous, ...m, orphan: true, request, count: r.count || request?.names.length || 0 });
    // Said once, by the main window when it is in front (otherwise the system notification
    // says it); file windows show the row; never for a snapshot.
    const ended = ["completed", "failed", "cancelled"].includes(m.state);
    if (live && ended && !window.ITDA_FILE_HOST && document.hasFocus() && !announcedJobs.has(m.job) && !["completed", "failed", "cancelled"].includes(previous.state)) {
      announcedJobs.add(m.job);
      const device = hostById(m.id);
      const what = OUTCOME[m.moving || request?.move ? "move" : "copy"];
      toast(`${device ? `${label(device)} · ` : ""}${T(what[m.state] || what.cancelled)}${m.state === "failed" && m.error ? ` — ${m.error}` : ""}`, m.state === "completed" ? "E8B7" : "E783", m.state === "failed");
    }
    renderJobs(); transfersChanged();
  }
  // A transfer's end, said in a toast: OUTCOME[what][state] is its message.
  const OUTCOME = {
    copy: { completed: "files.toast.copy.completed", failed: "files.toast.copy.failed", cancelled: "files.toast.copy.cancelled" },
    move: { completed: "files.toast.move.completed", failed: "files.toast.move.failed", cancelled: "files.toast.move.cancelled" },
    export: { completed: "files.toast.export.completed", failed: "files.toast.export.failed", cancelled: "files.toast.export.cancelled" },
  };
  // "Device: path" for the transfer dialog ("이 컴퓨터" for this computer's side).
  function where(side, path, id) {
    if (side === "local") return T("files.where.local", { path });
    const h = id === host.id ? host : hostById(id);
    return h ? `${label(h)}: ${path}` : T("files.where.remote", { path });
  }
  function transferName(j) {
    const n = j.request?.names.length || j.count || 0;
    return j.file || (n === 1 && j.request ? j.request.names[0] : n ? T("files.items", { count: n }) : T("files.transfer.name"));
  }
  function renderJobs() {
    if (!layer) return;
    // This device's transfers, and any other tab's that failed or were cancelled (they need
    // the person's attention wherever they are); the history shows every one.
    // Home/Network has no history toggle (it sits in the hidden tool row): attention only.
    const history = showTransferHistory && !networkMode;
    const current = [...jobs.values()]
      .filter((j) => history || (j.id === host.id ? ["queued", "running", "failed", "cancelled"].includes(j.state) || j.orphan : ["failed", "cancelled"].includes(j.state)))
      .slice(-12);
    const box = layer.querySelector(".files-jobs");
    // Preserve live controls across progress updates, including a Space press
    // whose key-up has not arrived yet. Keys also prevent one job's button
    // being reused for another job when a completed row disappears.
    const focused = box.contains(document.activeElement) && [...document.activeElement.attributes].find(a => /^data-(retry|goto|dismiss|cancel)-job$/.test(a.name));
    const retrying = new Set([...transferRequests.values()].map(r => r.retryOf));
    box.hidden = current.length === 0 && !history;
    layer.querySelectorAll('[data-action="transfers"]').forEach(b => b.setAttribute("aria-pressed", String(showTransferHistory)));
    morph(box, current
      .map((j) => {
        const live = ["queued", "running"].includes(j.state);
        const ended = ["failed", "cancelled"].includes(j.state);
        const text = {
          queued: T("transfers.state.queued"),
          running: j.detail || T("transfers.state.running"),
          completed: T("transfers.state.completed"),
          failed: T("transfers.state.failed"),
          cancelled: T("transfers.state.cancelled"),
        }[j.state];
        const device = j.id !== host.id && hostById(j.id);
        const what = transferName(j);
        const progress = ended && j.request && j.completed_names?.length ? ` · ${T("transfers.doneOf", { count: j.request.names.length, done: j.completed_names.length })}` : "";
        const hint = ended && j.kind === "export" ? ` · ${T("files.job.exportHint")}` : "";
        const actions = live
          ? `<progress ${j.total ? `max="${j.total}" value="${j.bytes || 0}"` : ""}></progress><button class="btn sm" data-id="file-job-cancel-${esc(j.job)}" data-cancel-job="${esc(j.job)}">${T("common.cancel")}</button>`
          : `${ended && j.request ? `<button class="btn sm" data-id="file-job-retry-${esc(j.job)}" data-retry-job="${esc(j.job)}"${retrying.has(j.job) ? ' disabled aria-busy="true"' : ""}>${j.source_closed ? T("files.job.openSource") : T("files.job.retry")}</button>` : ""}${device && tabOf(j.id) ? `<button class="btn sm" data-id="file-job-goto-${esc(j.job)}" data-goto-job="${esc(j.job)}">${T("files.job.gotoTab", { name: esc(label(device)) })}</button>` : ""}<button class="btn sm" data-id="file-job-dismiss-${esc(j.job)}" data-dismiss-job="${esc(j.job)}" aria-label="${T("files.job.dismiss")}">${T("common.close")}</button>`;
        const resume = resumeInfo(j);
        const tooltip = [j.error || j.file, resume.tooltip].filter(Boolean).join("\n");
        return `<div class="files-job ${ended ? "ended" : ""}" data-id="file-job-${esc(j.job)}"><span>${j.engine === "rsync" ? T("files.job.delta") : T("files.job.file")}</span><span class="job-label" title="${esc(tooltip)}">${device ? `${esc(label(device))} · ` : ""}${esc(what)} · ${esc(text)}${resume.label ? ` · ${esc(resume.label)}` : ""}${progress}${j.error ? ` · ${esc(j.error)}` : ""}${hint}</span>${actions}</div>`;
      })
      .join(""));
    box.querySelectorAll("[data-cancel-job]").forEach(
      (b) => (b.onclick = () => cancelTransfer(b.dataset.cancelJob)),
    );
    box.querySelectorAll("[data-retry-job]").forEach(b => b.onclick = () => retryJob(b.dataset.retryJob));
    box.querySelectorAll("[data-goto-job]").forEach(b => b.onclick = () => { const t = tabOf(jobs.get(b.dataset.gotoJob)?.id); if (t) switchTab(t.id); });
    box.querySelectorAll("[data-dismiss-job]").forEach(b => b.onclick = () => dismissTransfer(b.dataset.dismissJob));
    if (!current.length && history) box.textContent = T("files.job.none");
    if (focused) {
      const row = box.querySelector(`[data-id="file-job-${CSS.escape(focused.value)}"]`);
      (box.querySelector(`[${focused.name}="${CSS.escape(focused.value)}"]:not(:disabled)`) || row?.querySelector("button:not(:disabled)") || layer.querySelector(`[data-pane="${active}"] .files-list`) || layer.querySelector("[data-search]"))?.focus();
    }
  }
  function context(e) {
    if (!layer) return;
    e.preventDefault();
    const item = e.target.closest("[data-index]");
    const pane = e.target.closest("[data-pane]");
    if (pane) active = pane.dataset.pane;
    if (item) {
      const n = visible(active)[Number(item.dataset.index)]?.name;
      if (n && !panes[active].selected.has(n))
        select(active, Number(item.dataset.index), {});
    }
    removeMenu();
    showMenu([
      ["open", T("files.open")], ["copy", T("files.copy")], ["cut", T("files.cut")], ["paste", T("files.paste")],
      ["rename", T("files.rename")], ["mkdir", T("files.newFolder")], ["trash", T("files.moveToTrash")],
    ], e.clientX, e.clientY);
  }
  function showMenu(items, x, y, origin = "more") {
    removeMenu();
    const menu = document.createElement("div"), p = panes[active];
    menu.className = `files-menu${MAC ? "" : " windows-menu"}`;
    menu.setAttribute("role", "menu");
    const disabled = (a) => ["open", "copy", "cut", "trash"].includes(a) ? !p.selected.size : a === "rename" ? p.selected.size !== 1 : a === "paste" ? !clipboard && !nativeFiles() : a === "undo" ? !undo.some(u => u.host === host.id) : a === "split" ? host.id === NETWORK : a === "native" ? thisPC() : false;
    menu.innerHTML = items.map((item) => item ? `<button class="btn subtle" role="${item.length > 2 ? item[3] || "menuitemradio" : "menuitem"}" ${item.length > 2 ? `aria-checked="${item[2]}"` : ""} data-action="${item[0]}" aria-label="${esc(item[1])}" ${disabled(item[0]) ? "disabled" : ""}>${esc(item[1])}</button>` : "<hr>").join("");
    menu.onclick = (e) => {
      const button = e.target.closest("button:not(:disabled)");
      if (!button) return;
      removeMenu();
      layer.querySelector(".files-list")?.focus();
      act(button.dataset.action);
    };
    menu.onkeydown = (e) => {
      e.stopPropagation();
      if (e.key === "Escape") { removeMenu(); layer.querySelector(`[data-action="${origin}"]`)?.focus(); }
      if (["ArrowUp", "ArrowDown", "Home", "End"].includes(e.key)) {
        e.preventDefault();
        const buttons = [...menu.querySelectorAll("button:not(:disabled)")];
        let i = buttons.indexOf(document.activeElement);
        i = e.key === "Home" ? 0 : e.key === "End" ? buttons.length - 1 : (i + (e.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length;
        buttons[i]?.focus();
      }
      if (e.key === "Tab") removeMenu();
    };
    document.body.append(menu);
    const rect = menu.getBoundingClientRect();
    menu.style.left = `${Math.max(6, Math.min(x, innerWidth - rect.width - 6))}px`;
    menu.style.top = `${Math.max(6, Math.min(y, innerHeight - rect.height - 6))}px`;
    menu.querySelector("button:not(:disabled)")?.focus();
  }

  function key(e) {
    if (!MAC && nativeGesturePending && e.key === "Escape") {
      e.preventDefault(); e.stopImmediatePropagation();
      if (!nativeGesturePending.cancelled) {
        nativeGesturePending.cancelled = true;
        send("files_native_drag_cancel", {source_window:fileWindow(),window:pageToken,gesture:nativeGesturePending.gesture,sequence:nativeGesturePending.sequence});
      }
      clearDrag(); return;
    }
    if ((MAC ? e.metaKey : e.ctrlKey) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === "n" && (layer || S.page === "files") && !document.querySelector(".files-prompt,.files-menu") && !topModal()) {
      e.preventDefault(); e.stopImmediatePropagation();
      const device = layer ? null : e.target.closest("[data-device]");
      launch(device ? hostById(device.dataset.device) : host || {id:NETWORK}, true);
      return;
    }
    // WKWebView does not focus buttons after a click. Route file shortcuts even when
    // focus falls back to the document, while leaving dialogs and popup menus in charge.
    if (!layer || document.querySelector(".files-prompt,.files-menu") || topModal()) return;
    if (e.target.matches("[data-resize-column],[data-resize-sidebar]")) {
      if (["ArrowLeft", "ArrowRight"].includes(e.key)) {
        e.preventDefault();
        e.stopPropagation();
        resizeBy(e.target, e.key === "ArrowRight" ? 10 : -10);
        return;
      }
    }
    if (!MAC && !networkMode && ((e.altKey && (e.code === "KeyD" || e.key.toLowerCase() === "d")) || (e.ctrlKey && (e.code === "KeyL" || e.key.toLowerCase() === "l")) || e.key === "F4")) { e.preventDefault(); e.stopPropagation(); editExplorerAddress(); return; }
    if (!MAC && !networkMode && e.altKey && (e.code === "KeyP" || e.key.toLowerCase() === "p")) { e.preventDefault(); act(e.shiftKey ? "details" : "preview"); return; }
    if (document.querySelector(".files-prompt")) return;
    e.stopPropagation();
    if (e.key === "Escape" && layer.classList.contains("locations-open")) {
      e.preventDefault(); layer.classList.remove("locations-open");
      const toggle = layer.querySelector('[data-action="locations-toggle"]'); toggle.setAttribute("aria-expanded", "false"); toggle.focus(); return;
    }
    const focusedTab = e.target.closest('[role="tab"]')?.closest("[data-tab]");
    if (focusedTab && ["ArrowLeft", "ArrowRight", "Home", "End"].includes(e.key)) {
      e.preventDefault();
      const i = fileTabs.findIndex(t => t.id === currentTab);
      const next = e.key === "Home" ? 0 : e.key === "End" ? fileTabs.length - 1 : (i + (e.key === "ArrowRight" ? 1 : fileTabs.length - 1)) % fileTabs.length;
      switchTab(fileTabs[next].id);
      layer.querySelector(`[data-tab="${currentTab}"] [role="tab"]`)?.focus(); return;
    }
    if (!e.ctrlKey && !e.metaKey && !e.altKey && ((['Enter', ' '].includes(e.key) && e.target.closest('button,select,summary,a[href]')) || (e.target.closest('select,summary') && ['ArrowUp','ArrowDown','ArrowLeft','ArrowRight','Home','End'].includes(e.key)))) return;
    if (focusedTab && ["Enter", " "].includes(e.key)) { e.preventDefault(); switchTab(Number(focusedTab.dataset.tab)); return; }
    const modKey = MAC ? e.metaKey : e.ctrlKey;
    if (modKey && e.key.toLowerCase() === "t") { e.preventDefault(); newTab(); return; }
    if (modKey && e.key.toLowerCase() === "w" && fileTabs.length > 1) { e.preventDefault(); closeTab(currentTab); return; }
    if (e.ctrlKey && e.key === "Tab") { e.preventDefault(); const i = fileTabs.findIndex(t => t.id === currentTab); switchTab(fileTabs[(i + (e.shiftKey ? fileTabs.length - 1 : 1)) % fileTabs.length].id); return; }
    if (networkMode) {
      e.stopPropagation();
      if ((MAC ? e.metaKey : e.ctrlKey) && e.key.toLowerCase() === "f") {
        e.preventDefault();
        layer.querySelector("[data-search]").focus();
      }
      if ((MAC ? e.metaKey : e.ctrlKey) && e.key.toLowerCase() === "w") {
        e.preventDefault();
        act("close");
      }
      return;
    }
    if (e.key === "Escape" && previewModal) {
      e.preventDefault();
      const restore = layer.querySelector(".files-preview").contains(document.activeElement);
      previewModal = false; previewKey = ""; updatePreview();
      if (restore) {
        const pane = layer.querySelector(".files-preview");
        if (previewCovers() && !pane.hidden) pane.querySelector('[data-action="close-preview"]')?.focus();
        else layer.querySelector(`[data-pane="${active}"] .files-list`)?.focus();
      }
      return;
    }
    if (e.key === "Escape" && !e.target.closest("input,textarea") && previewCovers() && !layer.querySelector(".files-preview").hidden) { e.preventDefault(); act("close-preview"); return; }
    const input = e.target.closest("input,textarea");
    if (input) {
      if (!MAC && e.key === "Escape" && input.dataset.path) { e.preventDefault(); layer.querySelector(".files-explorer-address").classList.remove("editing"); const preview = layer.querySelector(".files-preview"); if (matchMedia("(max-width:600px)").matches && !preview.hidden) preview.querySelector('[data-action="close-preview"]')?.focus(); else layer.querySelector(`[data-pane="${active}"] .files-list`)?.focus(); return; }
      if (e.key === "Enter" && !e.isComposing && e.keyCode !== 229 && input.dataset.path) {
        e.preventDefault();
        nav(input.dataset.path, input.value);
      }
      return;
    }
    const zoomKey = (MAC ? e.metaKey : e.ctrlKey) && !e.altKey && ["=", "+", "-", "0"].includes(e.key);
    if (zoomKey && zoomTarget()) {
      e.preventDefault();
      if (e.key === "0") { zoom = null; applyZoom(); } else zoomBy(e.key === "-" ? 1 / 1.25 : 1.25);
      return;
    }
    if (e.code === "Space" || e.key === " ") { e.preventDefault(); previewModal = !previewModal; previewKey = ""; updatePreview(); return; }
    const mod = MAC ? e.metaKey : e.ctrlKey;
    if (mod && ["a", "c", "x", "v"].includes(e.key.toLowerCase())) {
      e.preventDefault();
      if (e.key.toLowerCase() === "a") {
        panes[active].selected = new Set(visible(active).map((x) => x.name));
        paintSelection();
      } else act({ c: "copy", x: "cut", v: "paste" }[e.key.toLowerCase()]);
      return;
    }
    if (mod && e.key.toLowerCase() === "w") {
      e.preventDefault();
      act("close");
      return;
    }
    if (mod && e.key.toLowerCase() === "z") {
      e.preventDefault();
      act("undo");
      return;
    }
    if (mod && e.key.toLowerCase() === "f") {
      e.preventDefault();
      layer.querySelector("[data-search]").focus();
      return;
    }
    if (mod && e.shiftKey && e.key.toLowerCase() === "n") {
      e.preventDefault();
      act("mkdir");
      return;
    }
    if (e.key === "F2" || (MAC && e.key === "Enter" && !mod)) {
      e.preventDefault();
      act("rename");
      return;
    }
    if (
      (e.key === "Delete" && (mod || !MAC)) ||
      (MAC && mod && e.key === "Backspace")
    ) {
      e.preventDefault();
      act("trash");
      return;
    }
    if (e.key === "F5" || (mod && e.key.toLowerCase() === "r")) {
      e.preventDefault();
      act("refresh");
      return;
    }
    if (
      (e.altKey && e.key === "ArrowUp") ||
      (MAC && mod && e.key === "ArrowUp")
    ) {
      e.preventDefault();
      act("up");
      return;
    }
    if (e.altKey && e.key === "ArrowLeft") {
      e.preventDefault();
      act("back");
      return;
    }
    if (MAC && mod && ["[", "]"].includes(e.key)) {
      e.preventDefault();
      act(e.key === "[" ? "back" : "forward");
      return;
    }
    if (mod && ["1", "2", "3", "4"].includes(e.key)) {
      e.preventDefault();
      view = viewModes[Number(e.key) - 1];
      renderPanes();
      return;
    }
    if (MAC && mod && e.shiftKey && e.key === ".") {
      e.preventDefault();
      act("hidden");
      return;
    }
    if (e.altKey && e.key === "ArrowRight") {
      e.preventDefault();
      act("forward");
      return;
    }
    if (
      (mod && e.key.toLowerCase() === "l") ||
      (MAC && mod && e.shiftKey && e.key.toLowerCase() === "g")
    ) {
      e.preventDefault();
      act("goto");
      return;
    }
    if (
      e.key === "Enter" ||
      (MAC && mod && (e.key === "ArrowDown" || e.key.toLowerCase() === "o"))
    ) {
      e.preventDefault();
      act("open");
      return;
    }
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const p = panes[active],
        items = visible(active);
      let i = p.focus;
      i = Math.max(
        0,
        Math.min(items.length - 1, i + (e.key === "ArrowDown" ? 1 : -1)),
      );
      select(active, i, e);
      ensureVisible(active, i);
      return;
    }
    if (!mod && !e.altKey && e.key.length === 1) {
      const now = Date.now();
      typeAhead = (now - typeAt < 900 ? typeAhead : "") + e.key;
      typeAt = now;
      const i = visible(active).findIndex((x) =>
        x.name.toLocaleLowerCase().startsWith(typeAhead.toLocaleLowerCase()),
      );
      if (i >= 0) {
        e.preventDefault();
        select(active, i, {});
        ensureVisible(active, i);
      }
      return;
    }
    if (e.key === "Escape") {
      drag = null;
      document.querySelector(".files-drag")?.remove();
      layer.querySelectorAll(".files-drop-target").forEach(el => el.classList.remove("files-drop-target"));
      removeMenu();
      panes[active].selected.clear();
      paintSelection();
    }
  }
  function pointerDown(e) {
    if (!MAC && nativeGesturePending) return;
    if (networkMode) return;
    if (e.button !== 0) return;
    const item = e.target.closest("[data-index]"),
      pane = e.target.closest("[data-pane]");
    if (!item || !pane) return;
    const side = pane.dataset.pane,
      index = Number(item.dataset.index),
      entry = visible(side)[index];
    if (!entry) return;
    e.preventDefault();
    try { item.setPointerCapture(e.pointerId); } catch {}
    window.getSelection()?.removeAllRanges();
    layer.querySelector(`[data-pane="${side}"] .files-list`)?.focus({ preventScroll: true });
    drag = {
      x: e.clientX,
      y: e.clientY,
      side,
      path: panes[side].path,
      names: panes[side].selected.has(entry.name)
        ? [...panes[side].selected]
        : [entry.name],
      live: false, capture:item, pointer:e.pointerId, host: host.id,
    };
    // Captured now: the drag may end after the window switched to another tab or device.
    drag.items = exportItems(side, drag.names);
  }
  document.addEventListener("pointermove", (e) => {
    if (!drag || !layer) return;
    if (!drag.live && Math.hypot(e.clientX - drag.x, e.clientY - drag.y) > 7) {
      drag.live = true;
      window.getSelection()?.removeAllRanges();
      panes[drag.side].selected = new Set(drag.names);
      paintSelection();
      const tag = document.createElement("div");
      tag.className = "files-drag";
      document.body.append(tag);
    }
    if (drag.live && nativeDrag() && (e.clientX<=1 || e.clientY<=1 || e.clientX>=innerWidth-1 || e.clientY>=innerHeight-1)) {
      const d=drag,items=d.items;
      try{d.capture.releasePointerCapture(d.pointer);}catch{}
      clearDrag(); suppressClick=true; setTimeout(()=>{suppressClick=false;},0);
      const pending = !MAC ? {gesture:randomId(),sequence:++nativeSequence,cancelled:false} : null;
      if (pending) nativeGesturePending = pending;
      send("files_native_drag",{id:d.host,window:pageToken,side:d.side,path:d.path,items,...(pending ? {source_window:fileWindow(),gesture:pending.gesture,sequence:pending.sequence} : {})});
      return;
    }
    if (drag.live) {
      const tag = document.querySelector(".files-drag");
      tag.textContent = e.shiftKey ? T("files.drag.move", { count: drag.names.length }) : T("files.drag.copy", { count: drag.names.length });
      tag.style.left = `${e.clientX + 14}px`;
      tag.style.top = `${e.clientY + 12}px`;
      layer.querySelectorAll(".files-drop-target").forEach(el => el.classList.remove("files-drop-target"));
      const target = document.elementFromPoint(e.clientX,e.clientY);
      const row = target?.closest("[data-index]");
      const side = row?.closest("[data-pane]")?.dataset.pane;
      if (side && visible(side)[Number(row.dataset.index)]?.dir) row.classList.add("files-drop-target");
      else target?.closest("[data-bookmark],[data-tab],[data-device]")?.classList.add("files-drop-target");
      const scroller = target?.closest(".files-list,.files-column");
      if (scroller) {
        const r = scroller.getBoundingClientRect();
        if (e.clientY < r.top + 28) scroller.scrollTop -= 20;
        else if (e.clientY > r.bottom - 28) scroller.scrollTop += 20;
      }
    }
  });
  // A device shortcut is a destination, even when it has not been opened yet. Keep
  // the source tab alive while connecting so a cancelled/failed connection loses no files.
  function dropOnDevice(d, id, move) {
    const h = hostById(id);
    if (!h || setup) return;
    const t = tabOf(id);
    if (t) {
      switchTab(t.id);
      active = "remote"; networkMode = false; renderPanes();
      const to = panes.remote.path;
      if (d.host !== id || d.side !== "remote" || d.path !== to)
        transfer(d.side, d.path, d.names, "remote", to, move, id, d.side === "remote" && d.host !== id ? { id: d.host } : null);
      return;
    }
    pendingDeviceDrop = { id, drag: d, move };
    newTab();
    launch(h);
  }
  function finishDrag(e) {
      if (!drag) return;
      const d = drag;
      drag = null;
      document.querySelector(".files-drag")?.remove();
      layer?.querySelectorAll(".files-drop-target").forEach(el => el.classList.remove("files-drop-target"));
      if (!d.live || !layer) return;
      suppressClick = true;
      setTimeout(() => { suppressClick = false; }, 0);
      const target = document.elementFromPoint(e.clientX, e.clientY),
        pane = target?.closest("[data-pane]");
      const tab = target?.closest("[data-tab]");
      // The tab may have changed device during the drag: remote files come from where they were.
      const origin = d.side === "remote" && d.host !== host.id ? { id: d.host } : null;
      if (!pane) {
        const device = target?.closest("[data-device]");
        if (device) { dropOnDevice(d, device.dataset.device, e.shiftKey); return; }
        const bookmark = target?.closest("[data-bookmark]");
        if (bookmark) {
          const p = panes[active];
          const to = bookmark.dataset.bookmark === "home" ? p.home : child(p.home, bookmark.dataset.bookmark);
          if (origin || d.side !== active || d.path !== to) transfer(d.side, d.path, d.names, active, to, e.shiftKey, host.id, origin);
        } else if (tab) {
          const t = fileTabs.find(t => t.id === Number(tab.dataset.tab));
          const side = t.id === currentTab ? active : t.active;
          const to = t.id === currentTab ? panes[side].path : t.panes[side].path;
          const target = t.id === currentTab ? host : t.host || host;
          if (target.id !== d.host) {
            // Onto another device's tab: device to device (or this computer's files to it).
            transfer(d.side, d.path, d.names, side, to, e.shiftKey, target.id, d.side === "remote" ? { id: d.host } : null);
          } else if (d.side !== side || d.path !== to) transfer(d.side, d.path, d.names, side, to, e.shiftKey, target.id);
        }
        return;
      }
      const side = pane.dataset.pane,
        item = target.closest("[data-index]"),
        entry = item ? visible(side)[Number(item.dataset.index)] : null;
      const to = entry?.dir
        ? child(panes[side].path, entry.name)
        : panes[side].path;
      if (!origin && d.side === side && d.path === to) return;
      transfer(d.side, d.path, d.names, side, to, e.shiftKey, host.id, origin);
  }
  document.addEventListener("pointerup", finishDrag, true);
  // Some native WebKit input paths deliver a mouse-up without a matching pointer-up.
  document.addEventListener("mouseup", finishDrag, true);
  document.addEventListener("pointercancel", clearDrag);
  window.addEventListener("blur", clearDrag);
  function message(m) {
    // The source may have copied before this window existed. Initial state carries the
    // same private in-app clipboard; opening a device must not discard it.
    if (m.type === "state" && m.files_clipboard) message({ type: "files_clipboard", clip: m.files_clipboard });
    if (m.type === "state" && Array.isArray(m.files_jobs)) for (const j of m.files_jobs) backgroundJob(j, false);
    if (m.type === "files_job" && m.window === "app") { backgroundJob(m, m.quiet !== true); return true; }
    if (m.type === "files_background") {
      if (!window.ITDA_FILE_HOST && m.count) toast(T("files.background", { count: m.count }), "E8B7");
      return true;
    }
    if (["files_result", "files_job", "files_native_paste", "files_native_drag_end", "files_ssh_challenge"].includes(m.type) && m.window !== pageToken) return true;
    if (m.type === "files_sort") {
      const s = m.sort || {};
      if (sortKeys.includes(s.key)) setSort(s.key, s.desc === true, true);
      return true;
    }
    if (m.type === "files_clipboard") {
      // Another window copied (or used a cut): the latest Copy/Cut is what Paste uses here too.
      const c = m.clip || {};
      if (c.clear) { if (clipboard?.cid === c.clear) clipboard = null; }
      else if (c.window !== pageToken && c.names?.length) clipboard = c;
      if (layer && !networkMode) status();
      return true;
    }
    if (m.type === "files_native_drag_end") {
      if (!MAC) {
        if (!nativeGesturePending || m.gesture !== nativeGesturePending.gesture) return true;
        nativeGesturePending = null;
      }
      if(m.id===host?.id){clearDrag();if(m.error)fail(m.error);}return true;
    }
    if (m.type === "files_native_paste") {
      if (m.id !== host?.id || (!layer && !setup)) return true;
      if (setup || networkMode) {
        toast(T(setup ? "files.transfer.finishConnection" : "files.drop.openFirst"), "E8B7");
        return true;
      }
      if(m.internal && clipboard)act("paste-internal");
      else if(m.paths?.length)importPaths(m.paths,m.side,m.path);
      else toast(T("files.native.nothingToPaste"), "E8B7");
      return true;
    }
    if(m.type==="files_result" && ["native_copy_started","native_copy"].includes(m.op)) {
      if(m.id!==host?.id || m.seq!==clipboard?.seq)return true;
      if(m.ok){clipboard.nativeStamp=m.data.stamp;send("files_clipboard",{clip:clipboard});if(m.op==="native_copy")toast(clipboard.move ? T("files.native.cutCopies") : T("files.native.copyReady"), "E8B7");}
      else fail(m.error||T("files.native.copyFailed"));
      return true;
    }
    if (m.type === "file_locations_result") {
      if (locationsPending) {
        locationsPending = false;
        if (m.ok) toast(T("files.native.locationsOpened"), "E8B7");
        else fail(m.error);
      }
      return true;
    }
    if (
      m.type === "files_result" &&
      m.op === "finder" &&
      nativePending.has(m.id)
    ) {
      nativePending.delete(m.id);
      if (m.ok) toast(T("files.native.requested", { app: nativeName() }), "E8B7");
      else fail(m.error);
      return true;
    }
    if (m.type === "files_job") {
      if (droppedJobs.has(m.job)) return true;
      const previous = jobs.get(m.job) || {};
      const sent = transferRequests.get(m.req);
      const pending = sent?.id === m.id ? sent : null;
      const request = previous.request || pending || null;
      if (pending) transferRequests.delete(m.req);
      jobs.set(m.job, { ...previous, ...m, request });
      // Keep the original retry record until the backend provides its replacement.
      if (pending?.retryOf && jobs.has(pending.retryOf)) dismissTransfer(pending.retryOf);
      const device = hostById(m.id);
      if (m.state === "completed" && previous.state !== "completed") {
        toast(`${device ? `${label(device)} · ` : ""}${previous.kind === "export" || m.kind === "export" ? T("files.toast.export.completed") : request?.retryOf ? previous.moving || m.moving ? T("files.toast.retry.move") : T("files.toast.retry.copy") : previous.moving || m.moving ? T("files.toast.move.completed") : T("files.toast.copy.completed")}`, "E8B7");
      }
      // A transfer that ends badly is announced once, on whichever tab it belongs to; it
      // stays in the transfer list (with its retry) until dismissed. Only one this window
      // saw start (a repeated or stray end event says nothing).
      if (["failed", "cancelled"].includes(m.state) && !announcedJobs.has(m.job) && (previous.state || request)) {
        announcedJobs.add(m.job);
        const what = OUTCOME[(previous.kind || m.kind) === "export" ? "export" : previous.moving || m.moving || request?.move ? "move" : "copy"];
        toast(`${device ? `${label(device)} · ` : ""}${T(m.state === "failed" ? what.failed : what.cancelled)}${m.error && m.state === "failed" ? ` — ${m.error}` : ""}${request ? ` · ${T("files.toast.canRetry")}` : ""}`, "E783", m.state === "failed");
      }
      if (jobs.size > 200) {
        const old = [...jobs].find(([, j]) =>
          ["completed", "failed", "cancelled"].includes(j.state),
        );
        if (old) { jobs.delete(old[0]); announcedJobs.delete(old[0]); }
      }
      if (
        m.state === "completed" &&
        m.id === host?.id &&
        previous.moving &&
        clipboard?.move
      )
        clipboard = null;
      renderJobs();
      if (
        ["completed", "failed", "cancelled"].includes(m.state) &&
        layer &&
        m.id === host.id
      ) {
        for (const side of ["local", "remote"]) refreshAfterFileChange(side);
      }
      return true;
    }
    if (m.type === "files_drop") {
      const addressedHere = "window" in m ? m.window === (fileWindow() || null)
        : layer && (m.id ? m.id === host?.id : !window.ITDA_FILE_HOST);
      if (!addressedHere) return true;
      // Native drop notifications bypass the connection overlay's pointer handling.
      if (!layer || setup || networkMode) {
        if (m.origin?.drag) send("files_drag_release", { drag: m.origin.drag });
        if (setup || layer) toast(T(setup ? "files.transfer.finishConnection" : "files.drop.openFirst"), "E8B7");
        return true;
      }
      let side=active,destination=panes[active].path;
      // (The native position is in window points; the page counts in its own, zoomed pixels.)
      if(m.position){const pageZoom=(S.settings.zoom||100)/100,target=document.elementFromPoint(...m.position.map(v=>v/pageZoom)),pane=target?.closest("[data-pane]");if(pane){side=pane.dataset.pane;const item=target.closest("[data-index]"),entry=item?visible(side)[Number(item.dataset.index)]:null;destination=entry?.dir?child(panes[side].path,entry.name):panes[side].path;}}
      if (m.origin?.drag) {
        const origin = m.origin;
        // Only the native receiver supplies origin, after verifying its live OS token.
        void transfer(origin.side, origin.path, origin.names, side, destination, false, host.id, origin)
          .catch(e => fail(e.message || String(e)))
          .finally(() => send("files_drag_release", { drag: origin.drag }));
      } else importPaths(m.paths,side,destination);
      return true;
    }
    if (m.type === "files_ssh_challenge") {
      const dialog = setup;
      const answer = approved => send("files", {
        id: m.id, window: pageToken, op: "ssh_answer", token: m.challenge.token, approved,
      });
      if (m.id !== host?.id || dialog?.connectSeq == null || dialog.connectSeq !== m.seq) {
        answer(false);
        return true;
      }
      dialog.sshPrompt?.abort();
      const verification = new AbortController();
      dialog.sshPrompt = verification;
      prompt(T("ssh.verify.title"), sshFingerprint(m.challenge.key), [
        ["cancel", T("common.cancel")], ["trust-ssh", T("ssh.verify.confirm"), true],
      ], verification.signal).then(({ choice }) => {
        const current = setup === dialog && dialog.connectSeq === m.seq && dialog.sshPrompt === verification;
        const approved = current && choice === "trust-ssh";
        if (current) {
          delete dialog.sshPrompt;
          if (!approved) dialog.querySelector('[name="password"]').value = "";
        }
        answer(approved);
      });
      return true;
    }
    if (m.type !== "files_result") return false;
    if (m.op === "transfer" && !m.ok) {
      const pending = transferRequests.get(m.req);
      if (pending && pending.id === m.id) {
        transferRequests.delete(m.req);
        renderJobs();
        fail(m.error || T("files.failed"));
      }
      return true;
    }
    if (m.op === "local_home" && m.ok) {
      if (!layer) return true;
      // This computer's home is shared by every tab, even if the active tab
      // adopted a device while discovery was pending. Do not replace a folder
      // or This PC that the user already opened in any of those tabs.
      for (const state of [panes, ...fileTabs.map(t => t.panes).filter(Boolean)]) {
        const p = state.local;
        const fresh = !p.path && !(p.entries || []).length && !p.busy;
        if (fresh) Object.assign(p, emptyPane(), { path: m.data.path, home: m.data.path, entries: m.data.entries, history: [m.data.path], at: 0 });
        else p.home ||= m.data.path;
      }
      saveTab();
      renderPanes();
      return true;
    }
    // Local listings use the window and request sequence. Their device ID is the
    // remote context at dispatch, which can change while the local folder loads.
    const localListing = layer && m.op === "list" && m.side === "local";
    if (!host || (m.id !== host.id && !localListing)) {
      if (m.op === "list") {
        columnRequests.delete(m.seq);
        // If the switch is cancelled or handed off to Finder/Explorer, the old tab
        // still owns its pending visit. Apply the reply only after restoring that tab.
        if (m.side === "remote" && tabSwitch?.previous.id === m.id && panes.remote.busy && m.seq === panes.remote.seq) {
          tabSwitch.remoteListing = m;
        }
      }
      if (m.op === "preview" && m.data?.url) send("files_preview_release", {page:pageToken,url:m.data.url});
      return true;
    }
    if (m.op === "preview") {
      previewResult(m);
      return true;
    }
    if (m.op === "list" && columnRequests.has(m.seq)) {
      const key = columnRequests.get(m.seq); columnRequests.delete(m.seq);
      // Navigation may have already supplied a newer listing for this column.
      if (!folderCache.has(key)) cacheFolder(key, m.ok ? m.data.entries : { error: m.error });
      if (view === "columns") renderPanes({ keepColumnScroll: true });
      return true;
    }
    if (m.op === "connect" || m.op === "native") {
      if (setup?.connectSeq == null || m.seq !== setup.connectSeq) return true;
      delete setup.connectSeq;
      setup.sshPrompt?.abort();
      delete setup.sshPrompt;
    }
    if (!m.ok) {
      if (m.op === "list") {
        const p = panes[m.side];
        if (m.seq !== p.seq) return true;
        finishListing(m.side);
      }
      // A folder error must not unlock or replace a pending device connection.
      fail(m.error || T("files.failed"), m.op === "list");
      return true;
    }
    if (m.op === "connect") {
      localRsyncAvailable = m.data.rsync === true;
      (layer ? adopt : workspace)(m.data, setup.initialFolder);
      return true;
    }
    if (m.op === "native") {
      if (pendingDeviceDrop) { pendingDeviceDrop = null; toast(T("files.drop.needSftp"), "E8B7"); }
      closeSetup();
      if (tabSwitch) {
        // A native SMB handoff opens Explorer/Finder; it must not close this
        // workspace or replace the tab with an unconnected device's context.
        restorePreviousDevice();
      } else if (window.ITDA_FILE_HOST && fileTabs.length === 1) {
        send("files_window", { id: host.id, window: fileWindow(), close: true });
      }
      toast(T("files.native.filesRequested", { app: nativeName() }), "E8B7");
      return true;
    }
    if (m.op === "list") {
      const p = panes[m.side];
      if (m.seq !== p.seq) return true;
      // A folder shown from its last listing that hasn't changed stays as it is (no repaint
      // under a pointer that's about to drag or click).
      const same = (a, b) => a.length === b.length && a.every((e, i) => e.name === b[i].name && e.dir === b[i].dir && e.size === b[i].size && e.modified === b[i].modified && e.link === b[i].link && e.mode === b[i].mode);
      if (!p.busy && p.path === m.data.path && p.entries && same(p.entries, m.data.entries)) {
        if (m.side === "remote") rememberFolder();
        if (p.refreshAfterVisit) finishListing(m.side);
        return true;
      }
      commitHistory(p, m.data.path, p.pendingHistory);
      p.path = m.data.path;
      p.entries = m.data.entries;
      cacheFolder(cacheKey(m.side, p.path), p.entries);
      if (m.side === "remote") rememberFolder();
      p.start = Math.min(p.start || 0, Math.max(0, p.entries.length - 160));
      p.scroll = Math.min(
        p.scroll || 0,
        Math.max(0, (p.entries.length - 1) * rowHeight),
      );
      finishListing(m.side);
      return true;
    }
    if (m.op === "open" && m.data?.preview)
      toast(
        T("files.readOnlyCopy"),
        "E8B7",
      );
    if (m.data?.undo) {
      undo.push({ host: m.id, op: m.data.undo });
      if (undo.length > 50) undo.shift();
    }
    if (["mkdir", "rename", "trash", "undo"].includes(m.op) && layer)
      refreshAfterFileChange(m.side);
    return true;
  }
  function nativeEdit(action) {
    const selection=window.getSelection();
    const text=document.activeElement?.closest("input,textarea") || (!selection?.isCollapsed && selection?.anchorNode?.parentElement?.closest(".files-preview pre"));
    if(!layer || networkMode || text || document.querySelector(".files-prompt") || topModal())send("files_system_edit",{action});
    else act(action);
  }
  function nativeNew(force = false) {
    if (document.querySelector(".files-prompt,.files-menu") || topModal()) return;
    if (force || layer || S.page === "files") launch(host || {id: NETWORK}, true);
    else openEdit();
  }
  window.ItdaFiles = {
    windowToken: pageToken,
    nativeNew,
    nativeEdit,
    renderBrowser,
    browserSearch,
    open,
    launch,
    boot,
    message,
    network,
    refreshNetwork,
    // The app's transfers (their file window closed), for the main window's list.
    transfers: () => [...jobs.values()].filter(j => j.orphan).map(j => ({ ...j, resume: resumeInfo(j), name: transferName(j), device: hostById(j.id) ? label(hostById(j.id)) : T("files.thisComputer") })),
    cancelTransfer,
    dismissTransfer,
  };
  // Settings → Language. I18N.apply() has relabeled the data-i18n* chrome; redraw the rest
  // (an open menu closes; a dialog already open keeps its language).
  I18N.onChange(() => {
    removeMenu();
    if (!layer) return;
    if (host && host.id !== NETWORK) document.title = T("files.windowTitle", { name: label(host) });
    layer.querySelectorAll("[data-files-label]").forEach(b => { b.lastChild.nodeValue = T(b.dataset.filesLabel); });
    // Kind names sort differently; the address and footer redraw only on a new location.
    for (const state of [panes, ...fileTabs.map(t => t.panes).filter(Boolean)]) for (const p of Object.values(state)) p.cacheEntries = null;
    delete layer.querySelector("[data-footer-path]")?.dataset.footerLocation;
    delete layer.querySelector(".files-explorer-address")?.dataset.explorerLocation;
    previewKey = "";
    renderPanes();
    renderJobs();
  });
  for(const type of ["copy","cut","paste"])document.addEventListener(type,e=>{
    if(!layer || networkMode || document.querySelector(".files-prompt,.files-menu") || topModal())return;
    const selected=window.getSelection();
    if(e.target.closest?.("input,textarea") || document.activeElement?.closest("input,textarea") || (!selected?.isCollapsed && selected?.anchorNode?.parentElement?.closest(".files-preview pre")))return;
    e.preventDefault();e.stopPropagation();act(type);
  },true);
  matchMedia('(max-width:600px)').addEventListener('change', e => {
    if (e.matches && layer && previewCovers() && !layer.querySelector('.files-preview').hidden && document.activeElement?.closest('.files-list')) layer.querySelector('[data-action="close-preview"]')?.focus();
    if (!e.matches && layer) {
      layer.classList.remove("locations-open");
      layer.querySelector('[data-action="locations-toggle"]')?.setAttribute("aria-expanded", "false");
    }
  });
  document.addEventListener("keydown", key, true);
  document.addEventListener("click", browserClick);
  document.addEventListener("dblclick", (e) => {
    if (S.page !== "files" || !e.target.closest(".files-home") || e.target.closest("button")) return;
    const card = e.target.closest("[data-device-card]");
    if (card) launch(hostById(card.dataset.deviceCard));
  });
  if (S.page === "files") render();
  boot();
})();
