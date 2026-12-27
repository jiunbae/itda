// Itda website: KO/EN switch, nav shadow, reveal-on-scroll, guide TOC highlight. No dependencies.
(function () {
  'use strict';
  var root = document.documentElement;
  root.classList.add('js');

  // ---- language: ?lang= > saved choice > browser language (Korean first)
  function saved() { try { return localStorage.getItem('itda.lang'); } catch (e) { return null; } }
  function save(v) { try { localStorage.setItem('itda.lang', v); } catch (e) {} }
  var q = new URLSearchParams(location.search).get('lang');
  var explicit = q === 'ko' || q === 'en';
  var lang = (explicit ? q : saved()) || (/^ko\b/i.test(navigator.language || 'ko') ? 'ko' : 'en');

  // Collect links without a language override before adding the current language.
  var languageLinks = [];
  if (explicit) {
    var site = new URL('./', location.href);
    var pagePaths = [site.pathname, site.pathname + 'index.html', site.pathname + 'start.html'];
    document.querySelectorAll('a[href]:not([href^="#"]):not([download])').forEach(function (a) {
      if (a.origin !== site.origin || !pagePaths.includes(a.pathname)) return;
      var url = new URL(a.href);
      if (!url.searchParams.has('lang')) languageLinks.push({anchor: a, url: url});
    });
  }
  function apply(l) {
    lang = l;
    root.dataset.lang = l;
    root.lang = l;
    document.querySelectorAll('[data-' + l + '-title]').forEach(function (el) { el.title = el.getAttribute('data-' + l + '-title'); });
    document.querySelectorAll('[data-' + l + '-alt]').forEach(function (el) { el.alt = el.getAttribute('data-' + l + '-alt'); });
    document.querySelectorAll('[data-' + l + '-label]').forEach(function (el) { el.setAttribute('aria-label', el.getAttribute('data-' + l + '-label')); });
    document.querySelectorAll('[data-' + l + '-content]').forEach(function (el) { el.setAttribute('content', el.getAttribute('data-' + l + '-content')); });
    var t = document.querySelector('meta[name="title-' + l + '"]');
    if (t) document.title = t.content;
    document.querySelectorAll('.lang button').forEach(function (b) { b.setAttribute('aria-pressed', String(b.dataset.set === l)); });
    languageLinks.forEach(function (link) {
      link.url.searchParams.set('lang', l);
      link.anchor.href = link.url.href;
    });
  }
  apply(lang);
  document.addEventListener('click', function (e) {
    var b = e.target.closest && e.target.closest('.lang button');
    if (!b) return;
    var l = b.dataset.set;
    if (explicit && l !== lang) {
      var url = new URL(location.href);
      url.searchParams.set('lang', l);
      history.replaceState(history.state, '', url);
    }
    save(l);
    apply(l);
  });

  // Once a download starts, say what comes next right under the button that was pressed.
  var after = document.getElementById('after-dl');
  if (after) document.querySelectorAll('.cta a[href*="/releases/latest/download/"]').forEach(function (a) {
    a.addEventListener('click', function () {
      var os = /\.exe$/.test(a.getAttribute('href')) ? 'win' : 'mac';
      after.querySelectorAll('[data-for]').forEach(function (d) { d.hidden = d.dataset.for !== os; });
      a.closest('.cta').insertAdjacentElement('afterend', after);
      after.hidden = false;
    });
  });

  // Compare the platform layouts without leaving the file-browser story.
  document.querySelectorAll('[data-platform-gallery]').forEach(function (gallery) {
    var tabs = Array.from(gallery.querySelectorAll('[data-platform]'));
    function select(tab, focus) {
      tabs.forEach(function (item) {
        var on = item === tab;
        item.setAttribute('aria-selected', String(on));
        item.tabIndex = on ? 0 : -1;
        document.getElementById(item.getAttribute('aria-controls')).hidden = !on;
      });
      if (focus) tab.focus();
    }
    tabs.forEach(function (tab, index) {
      tab.addEventListener('click', function () { select(tab, false); });
      tab.addEventListener('keydown', function (event) {
        var next = event.key === 'ArrowRight' ? (index + 1) % tabs.length : event.key === 'ArrowLeft' ? (index + tabs.length - 1) % tabs.length : event.key === 'Home' ? 0 : event.key === 'End' ? tabs.length - 1 : -1;
        if (next < 0) return;
        event.preventDefault(); select(tabs[next], true);
      });
    });
    select(tabs[0], false); gallery.classList.add('ready');
  });

  // Product captures open in a keyboard-accessible viewer; the original link works without JS.
  var viewer, lastPreview;
  document.addEventListener('click', function (e) {
    var link = e.target.closest && e.target.closest('[data-preview]');
    if (!link || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    if (!window.HTMLDialogElement) return;
    e.preventDefault();
    if (!viewer) {
      viewer = document.createElement('dialog');
      viewer.className = 'image-dialog';
      viewer.setAttribute('aria-labelledby', 'preview-caption');
      viewer.innerHTML = '<header><p id="preview-caption"></p><button type="button" data-image-size></button><button type="button" data-image-close></button></header><div class="image-scroll"><img alt=""></div>';
      document.body.appendChild(viewer);
      viewer.querySelector('[data-image-close]').addEventListener('click', function () { viewer.close(); });
      viewer.querySelector('[data-image-size]').addEventListener('click', function () {
        viewer.classList.toggle('actual');
        this.setAttribute('aria-pressed', String(viewer.classList.contains('actual')));
      });
      viewer.addEventListener('close', function () {
        // A queued close event must not steal focus after the user has moved on.
        if (lastPreview && (document.activeElement === document.body || viewer.contains(document.activeElement))) lastPreview.focus({preventScroll:true});
      });
      viewer.addEventListener('click', function (event) {
        var box = viewer.getBoundingClientRect();
        if (event.target === viewer && (event.clientX < box.left || event.clientX > box.right || event.clientY < box.top || event.clientY > box.bottom)) viewer.close();
      });
    }
    lastPreview = link;
    var img = link.querySelector('img');
    var dark = window.matchMedia('(prefers-color-scheme: dark)').matches;
    viewer.querySelector('img').src = link.dataset[dark ? 'fullDark' : 'fullLight'] || link.dataset.full || link.href;
    viewer.querySelector('img').alt = img ? img.alt : '';
    viewer.querySelector('p').textContent = img ? img.alt : (lang === 'ko' ? '화면 크게 보기' : 'Screenshot');
    viewer.querySelector('[data-image-close]').textContent = lang === 'ko' ? '닫기' : 'Close';
    var size = viewer.querySelector('[data-image-size]');
    size.textContent = lang === 'ko' ? '원본 크기' : 'Actual size';
    size.setAttribute('aria-pressed', 'false');
    viewer.classList.remove('actual');
    viewer.showModal();
    viewer.querySelector('[data-image-close]').focus();
  });

  // ---- nav border once scrolled
  var nav = document.querySelector('.nav');
  function onScroll() { if (nav) nav.classList.toggle('scrolled', window.scrollY > 8); }
  window.addEventListener('scroll', onScroll, { passive: true });
  onScroll();

  // ---- reveal on scroll
  var items = document.querySelectorAll('.reveal');
  if ('IntersectionObserver' in window) {
    var io = new IntersectionObserver(function (es) {
      es.forEach(function (en) { if (en.isIntersecting) { en.target.classList.add('in'); io.unobserve(en.target); } });
    }, { rootMargin: '0px 0px -8% 0px', threshold: 0.08 });
    items.forEach(function (el) { io.observe(el); });
  } else {
    items.forEach(function (el) { el.classList.add('in'); });
  }

  // ---- film: load when visible, play muted; Reduce Motion shows the poster with controls
  var film = document.getElementById('film-video');
  if (film) {
    var still = window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches;
    var load = function () {
      if (film.dataset.loaded) return;
      film.dataset.loaded = '1';
      film.querySelectorAll('source[data-src]').forEach(function (s) { s.src = s.dataset.src; });
      film.load();
    };
    // Reduce Motion: poster and controls; the film downloads only once someone presses play.
    if (still) { film.controls = true; film.loop = false; film.addEventListener('play', function () { if (!film.dataset.loaded) { load(); film.play().catch(function () {}); } }); }
    else if ('IntersectionObserver' in window) {
      new IntersectionObserver(function (es) {
        es.forEach(function (en) {
          if (en.isIntersecting) { load(); film.play().catch(function () { film.controls = true; }); }
          else if (film.dataset.loaded) film.pause();
        });
      }, { threshold: 0.35 }).observe(film);
    } else { film.controls = true; load(); }
  }

  // ---- guide: highlight the step in view
  var links = document.querySelectorAll('.toc a[href^="#"]');
  if (links.length && 'IntersectionObserver' in window) {
    var map = {};
    links.forEach(function (a) { map[a.getAttribute('href').slice(1)] = a; });
    var spy = new IntersectionObserver(function (es) {
      es.forEach(function (en) {
        if (!en.isIntersecting) return;
        links.forEach(function (a) { a.classList.remove('on'); });
        var a = map[en.target.id];
        if (a) a.classList.add('on');
      });
    }, { rootMargin: '-30% 0px -60% 0px' });
    Object.keys(map).forEach(function (id) { var s = document.getElementById(id); if (s) spy.observe(s); });
  }
})();
