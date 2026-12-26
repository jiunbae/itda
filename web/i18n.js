// Translations for the web UI (home window, file windows, help, web viewer).
// Catalogs: web/locales/{ko,en}.js, flat maps of stable message IDs. Korean is the source
// language; scripts/i18n-check.mjs keeps both catalogs in step and the UI free of literals.
//
// Language, first match wins:
//   ?lang=ko|en in the page URL, or ITDA_LANG when the app started (tests and recordings)
//   the person's choice: Settings → Language in the app (S.settings.lang), or the web
//     viewer's own picker on a phone (localStorage), passed in with I18N.setPref()
//   window.ITDA_LANG: what the app resolved when it opened this window
//   the system: window.ITDA_OS_LANG (the app's OS language), else the browser's
// Korean when that starts with "ko", otherwise English.
//
//   T('home.connected', { name })            '{name}에 연결했습니다'
//   T('files.items', { count: 3 })           { one: '{count} item', other: '{count} items' }
// Values are trusted markup where the caller puts them in innerHTML; escape what you pass in.
(function () {
  'use strict';
  const LANGS = ['ko', 'en'];
  const CATALOG = { ko: Object.create(null), en: Object.create(null) };
  const norm = (l) => (String(l || '').toLowerCase().startsWith('ko') ? 'ko' : 'en');
  // ?lang= in the URL, or the app started with ITDA_LANG (window.ITDA_LANG_FORCED): the
  // person's choice can't change the language.
  const param = (() => {
    try { const v = new URLSearchParams(location.search).get('lang'); if (LANGS.includes(v)) return v; } catch (_) { /* no URL */ }
    return window.ITDA_LANG_FORCED && LANGS.includes(window.ITDA_LANG) ? window.ITDA_LANG : null;
  })();
  const system = () => norm(window.ITDA_OS_LANG || (navigator.languages && navigator.languages[0]) || navigator.language);
  let pref = 'auto';
  let lang = param || (LANGS.includes(window.ITDA_LANG) ? window.ITDA_LANG : system());
  let plural = null;
  const listeners = [];

  // '거실 PC을(를)' → '거실 PC를', '1.0.44을(를)' → '1.0.44를': the particle follows how the word before it
  // ends when read aloud. Other Latin words can be read either way, so those keep both forms.
  const PARTICLES = { '을(를)': ['을', '를'], '이(가)': ['이', '가'], '은(는)': ['은', '는'], '(으)로': ['으로', '로'] };
  function particles(text) {
    return text.replace(/([가-힣]|\d|mac|pc)((?:<\/\w+>|['"’”)])*)(을\(를\)|이\(가\)|은\(는\)|\(으\)로)/gi, (all, end, close, pair) => {
      const c = end.toLowerCase();
      // The final consonant: 0 none, 8 ㄹ (only that one takes 로), anything else another.
      const last = c === 'mac' ? 1 : c === 'pc' ? 0 : c <= '9' ? [1, 8, 0, 1, 0, 0, 1, 8, 8, 0][c] : (c.charCodeAt(0) - 0xac00) % 28;
      return end + close + PARTICLES[pair][last === 0 || (last === 8 && pair === '(으)로') ? 1 : 0];
    });
  }

  function T(key, vars) {
    let v = CATALOG[lang][key];
    if (v === undefined) v = CATALOG.ko[key];
    if (v === undefined) { if (window.console) console.warn('i18n: missing', key); return key; }
    if (typeof v === 'object') {
      const n = vars && Number(vars.count);
      if (!plural) plural = new Intl.PluralRules(lang === 'ko' ? 'ko-KR' : 'en-US');
      v = v[plural.select(Number.isFinite(n) ? n : 0)] ?? v.other;
    }
    if (!vars) return v;
    v = v.replace(/\{(\w+)\}/g, (m, k) => (k in vars && vars[k] != null ? String(vars[k]) : m));
    return lang === 'ko' ? particles(v) : v;
  }

  // Static markup: data-i18n="key" (text), data-i18n-html="key" (markup),
  // data-i18n-attr="title:key;aria-label:key2;placeholder:key3". Only on markup that scripts
// never rewrite: a language change re-applies these. Pages call I18N.apply() once at start.
  function apply(root) {
    root = root || document;
    if (root === document && document.documentElement) document.documentElement.lang = lang;
    root.querySelectorAll('[data-i18n]').forEach((e) => { e.textContent = T(e.dataset.i18n); });
    root.querySelectorAll('[data-i18n-html]').forEach((e) => { e.innerHTML = T(e.dataset.i18nHtml); });
    root.querySelectorAll('[data-i18n-attr]').forEach((e) => {
      for (const pair of e.dataset.i18nAttr.split(';')) {
        const i = pair.indexOf(':');
        if (i > 0) e.setAttribute(pair.slice(0, i).trim(), T(pair.slice(i + 1).trim()));
      }
    });
  }

  function setLang(next) {
    if (next === lang) return false;
    lang = next;
    plural = null;
    apply(document);
    for (const f of listeners.slice()) { try { f(lang); } catch (e) { if (window.console) console.error(e); } }
    return true;
  }

  window.T = T;
  window.I18N = {
    LANGS,
    particles,
    get lang() { return lang; },
    get pref() { return pref; },
    /** BCP 47 tag for Intl / toLocaleString. */
    get locale() { return lang === 'ko' ? 'ko-KR' : 'en-US'; },
    /** The language "auto" picks here. */
    get system() { return system(); },
    /** The URL or ITDA_LANG forces a language: the choice can't change it. */
    get forced() { return !!param; },
    add(l, dict) { Object.assign(CATALOG[l], dict); },
    has(key) { return CATALOG.ko[key] !== undefined; },
    /** "auto" | "ko" | "en"; true when the shown language changed. */
    setPref(p) { pref = LANGS.includes(p) ? p : 'auto'; return setLang(param || (pref === 'auto' ? system() : pref)); },
    onChange(f) { listeners.push(f); },
    apply,
    T,
  };
})();
