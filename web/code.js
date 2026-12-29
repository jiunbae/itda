// Connect by code: show a one-time code on this computer, or type the one another computer
// shows. Off until the person has read what it sends to whom (`consent`). The work is in
// src/code.rs; the page only shows how it goes. (Loaded before app.js; uses its helpers.)
(() => {
  'use strict';
  let shown = { state: 'idle' }; // the code of this computer
  let opened = null;             // { id, name, os }: the computer opened with a code
  let shareBox = null, openBox = null, tick = 0;

  const enabled = () => S.settings?.code_connect === true;

  function consent(then) {
    const list = (key, n) => `<ul>${Array.from({ length: n }, (_, i) => `<li>${T(`code.consent.${key}.${i + 1}`)}</li>`).join('')}</ul>`;
    const m = openModal('code-consent', `<div class="dialog code-box"><div class="body">
        <h2>${T('code.consent.title')}</h2><p class="lead">${T('code.consent.lead')}</p>
        <div class="code-facts"><b>${T('code.consent.n0')}</b>${list('n0', 3)}<b>${T('code.consent.never')}</b>${list('never', 1)}<b>${T('code.consent.peer')}</b>${list('peer', 3)}</div>
        <p class="note-line">${T('code.consent.when')}</p>
      </div><div class="foot"><button class="btn" data-x="no" autofocus>${T('common.cancel')}</button><button class="btn primary" data-x="yes">${T('code.consent.yes')}</button></div></div>`);
    m.querySelector('[data-x=no]').onclick = () => closeModal('code-consent');
    m.querySelector('[data-x=yes]').onclick = () => {
      closeModal('code-consent');
      S.settings.code_connect = true;
      saveSettings();
      then?.();
    };
  }

  // What to try, by the kind of failure.
  function failure(e) {
    const tips = { code_none: 2, code_relay: 2, code_offline: 1, code_declined: 1, code_screen: 1, code_ready: MAC ? 1 : 0, code_expired: 0, lost: 1 }[e.kind] || 0;
    const title = { code_typo: T('code.typo'), code_busy: T('code.busy') }[e.kind] || e.msg || T('error.other.title');
    return `<p class="code-err" role="alert">${I('E783')}<span>${esc(title)}</span></p>${tips ? `<ul class="tips">${Array.from({ length: tips }, (_, i) => `<li>${I('E946')}<span>${T(`code.tip.${e.kind}.${i + 1}`)}</span></li>`).join('')}</ul>` : ''}`;
  }

  // ---- this computer's code

  const left = () => Math.max(0, Math.ceil(shown.until - Date.now() / 1000));
  const clock = () => { const s = left(); return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`; };

  function share() {
    if (!enabled()) return consent(share);
    if (!shareBox?.isConnected) {
      shareBox = openModal('code-share', `<div class="dialog code-box"><div class="body"></div><div class="foot"></div></div>`, { sticky: true });
      // A code nobody can see any more isn't left open. A connection in use goes on.
      shareBox.addEventListener('itda-modal-close', () => {
        shareBox = null;
        if (['making', 'ready', 'asking'].includes(shown.state)) send('code_cancel');
      });
      shareBox.addEventListener('click', (e) => {
        const x = e.target.closest('[data-x]')?.dataset.x;
        if (x === 'close') closeModal('code-share');
        else if (x === 'new') make(!!shown.view_only);
        else if (x === 'stop') send('code_cancel');
        else if (x === 'copy') copy(shown.code);
      });
      shareBox.addEventListener('change', (e) => { if (e.target.dataset.x === 'view') make(e.target.checked); });
    }
    if (shown.state === 'live') drawShare();
    else make(false);
  }

  function make(viewOnly) {
    shown = { state: 'making', view_only: viewOnly };
    drawShare();
    send('code_new', { view_only: viewOnly });
  }

  function copy(text) {
    const area = document.createElement('textarea');
    area.value = text;
    (shareBox || document.body).appendChild(area);
    area.select();
    const ok = document.execCommand('copy');
    area.remove();
    toast(ok ? T('code.copied') : T('code.copyFailed'), ok ? 'E8C8' : 'E783', !ok);
  }

  function drawShare() {
    if (!shareBox) return;
    const s = shown, who = `<b>${esc(s.who || '')}</b>`;
    const view = `<label class="check"><input type="checkbox" data-x="view" ${s.view_only ? 'checked' : ''}>${T('code.share.viewOnly')}</label>`;
    const close = `<button class="btn" data-x="close">${s.state === 'live' ? T('common.close') : T('common.cancel')}</button>`;
    const [body, foot] = {
      making: () => [`<p class="lead">${T('code.share.lead')}</p><div class="code-big wait" role="status"><span class="spin"></span>${T('code.share.making')}</div>`, close],
      ready: () => [`<p class="lead">${T('code.share.lead')}</p><div class="code-big" data-code>${esc(s.code)}</div>
          <p class="code-left">${T('code.share.once')} <span data-left>${clock()}</span></p>${view}
          ${s.no_input && !s.view_only ? `<p class="warn-note">${I('E7BA')} ${T('code.share.noInput')}</p>` : ''}`,
        `${close}<button class="btn primary" data-x="copy" autofocus>${I('E8C8')}${T('code.share.copy')}</button>`],
      asking: () => [`<div class="code-big wait" role="status">${T('code.share.asking', { who })}</div>`, close],
      live: () => [`<div class="code-big wait" role="status">${T(s.view_only ? 'code.share.live.view' : 'code.share.live', { who })}</div>`, `${close}<button class="btn danger" data-x="stop">${T('code.share.stop')}</button>`],
      ended: () => [s.error ? failure(s.error) : `<div class="code-big wait" role="status">${T('code.share.ended')}</div>`,
        `<button class="btn" data-x="close">${T('common.close')}</button><button class="btn primary" data-x="new" autofocus>${T('code.share.again')}</button>`],
    }[s.state]?.() || ['', close];
    shareBox.querySelector('.body').innerHTML = `<h2>${T('code.share.title')}</h2>${body}`;
    shareBox.querySelector('.foot').innerHTML = foot;
    shareBox.querySelector('.foot [autofocus]')?.focus();
    clearInterval(tick);
    if (s.state === 'ready') tick = setInterval(() => {
      const t = shareBox?.querySelector('[data-left]');
      if (t) t.textContent = clock(); else clearInterval(tick);
    }, 1000);
  }

  // ---- another computer's code

  function open(error = null) {
    if (!enabled()) return consent(open);
    openBox = openModal('code-open', `<div class="dialog small code-box"><div class="body">
        <h2>${T('code.open.title')}</h2><p class="lead">${T('code.open.lead')}</p>
        <div class="field"><label>${T('code.open.label')}</label><input class="input code-input" id="code-input" maxlength="24" autocomplete="off" autocapitalize="characters" spellcheck="false" placeholder="XXXX-XXXX-XXXX" autofocus></div>
        <div data-how role="status"></div>
      </div><div class="foot"><button class="btn" data-x="close">${T('common.cancel')}</button><button class="btn primary" data-x="go">${I('E768')}${T('common.connect')}</button></div></div>`, { sticky: true });
    const box = openBox, input = box.querySelector('#code-input'), go = box.querySelector('[data-x=go]');
    // Grouped as it's shown, unless the person is fixing something in the middle.
    input.addEventListener('input', () => {
      if (input.selectionStart !== input.value.length) return;
      const raw = input.value.replace(/[^0-9a-z]/gi, '').toUpperCase().slice(0, 12);
      input.value = raw.replace(/(.{4})(?=.)/g, '$1-');
    });
    go.onclick = () => {
      if (box.busy || !input.value.trim()) return input.focus();
      send('code_open', { code: input.value });
    };
    input.addEventListener('keydown', (e) => { if (e.key === 'Enter' && !e.isComposing) { e.preventDefault(); go.click(); } });
    box.querySelector('[data-x=close]').onclick = () => closeModal('code-open');
    box.addEventListener('itda-modal-close', () => { openBox = null; if (box.busy) send('code_stop'); });
    if (error) drawOpen({ state: 'failed', error });
  }

  function drawOpen(s) {
    if (!openBox) return;
    const busy = openBox.busy = s.state === 'finding' || s.state === 'asking';
    openBox.querySelector('#code-input').disabled = busy;
    openBox.querySelector('[data-x=go]').disabled = busy;
    openBox.querySelector('[data-how]').innerHTML = busy ? `<p class="code-how"><span class="spin"></span>${T(`code.open.${s.state}`)}</p>` : s.error ? failure(s.error) : '';
    if (s.error) {
      const input = openBox.querySelector('#code-input');
      input.focus();
      input.select();
    }
  }

  window.ItdaCode = {
    share, open, consent, enabled,
    host: (id) => opened && opened.id === id ? { host: '', user: '', kind: '', opts: {}, ...opened } : undefined,
    // An error of the opened computer's window, told here: there's no saved connection to retry.
    error(id, kind, msg) {
      if (opened?.id !== id) return false;
      opened = null;
      open({ kind: kind === 'lost' ? kind : 'other', msg });
      return true;
    },
    message(m) {
      if (m.type === 'code_shown') {
        // (A choice made meanwhile is newer than what this one says.)
        shown = { view_only: shown.view_only, ...m };
        // (The page loaded anew: nobody sees this code.)
        if (!shareBox && ['making', 'ready', 'asking'].includes(m.state)) send('code_cancel');
        drawShare();
        if (S.page === 'share') render();
        return true;
      }
      if (m.type !== 'code_open') return false;
      if (m.state === 'open') {
        opened = { id: m.id, name: m.name, os: m.os };
        if (openBox) { openBox.busy = false; closeModal('code-open'); }
        showConnecting(m.id);
      } else if (m.state === 'failed') {
        // (Neither of these touches a computer already open.)
        if (!['code_typo', 'code_busy'].includes(m.error?.kind)) opened = null;
        closeModal('connecting');
        if (openBox) drawOpen(m); else open(m.error);
      } else {
        if (m.state === 'idle') opened = null;
        // (Not over the reason the last one failed.)
        if (m.state !== 'idle' || openBox?.busy) drawOpen(m);
      }
      return true;
    },
    // On the Share page.
    panel() {
      const on = enabled();
      const live = shown.state === 'live';
      return `<div class="group-title" id="share-code">${I('E72D')} ${T('code.group')} <span class="pill mute">${T('code.trial')}</span></div>
        ${live ? `<div class="banner" role="status">${I('E7B3')}<div class="txt"><b>${T('code.share.live', { who: esc(shown.who) })}</b></div><button class="btn danger" data-act="code-stop">${T('code.share.stop')}</button></div>` : ''}
        ${setting('E72D', T('code.row.share'), T('code.row.share.desc'), `<button class="btn" data-act="code-share">${T('code.row.share.do')}</button>`)}
        ${setting('E8D7', T('code.row.open'), T('code.row.open.desc'), `<button class="btn" data-act="code-open">${T('code.row.open.do')}</button>`)}
        <div class="setting last">${I('E774')}<div class="txt"><b id="code-use">${T('code.row.use')}</b><span>${T('code.row.use.desc')}</span></div><label class="switch"><input type="checkbox" id="code-connect" aria-labelledby="code-use" ${on ? 'checked' : ''}><span></span></label></div>`;
    },
    act(a) {
      if (a === 'code-share') share();
      else if (a === 'code-open') open();
      else if (a === 'code-stop') send('code_cancel');
      else return false;
      return true;
    },
  };
  document.addEventListener('change', (e) => {
    if (e.target.id !== 'code-connect') return;
    if (e.target.checked) {
      e.target.checked = false; // (on once it's agreed to)
      return consent();
    }
    S.settings.code_connect = false;
    saveSettings();
  });
})();
