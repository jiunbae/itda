// Drives src/cu_e2e.rs: the bundled noVNC in a headless browser (classic, continuous, slow link).
//   cargo test --release cu_e2e -- --ignored --nocapture &   then   node scripts/cu-e2e.mjs
//   (or both at once: scripts/render-e2e.sh cu_e2e::cu_e2e 18790 scripts/cu-e2e.mjs)
// Needs Playwright (PLAYWRIGHT=/path/to/node_modules/playwright). ENGINE=webkit runs it in
// WebKit (as the Mac app's WKWebView); CHROMIUM/WEBKIT: browser binary.
const pw = await import(process.env.PLAYWRIGHT ?? 'playwright');
const engines = pw.chromium ? pw : pw.default;
const engine = process.env.ENGINE || 'chromium';
const exe = engine === 'chromium' ? process.env.CHROMIUM : process.env.WEBKIT;
const browser = await engines[engine].launch(exe ? { executablePath: exe } : {});
// Wait for the test server (it may still be compiling).
for (let i = 0; ; i++) {
  try {
    await fetch('http://127.0.0.1:18790/ping');
    break;
  } catch (e) {
    if (i > 600) throw e;
    await new Promise((r) => setTimeout(r, 500));
  }
}
try {
  for (const mode of ['classic', 'cu', 'slow']) {
    const page = await browser.newPage({locale:'ko-KR'});
    page.on('console', (m) => m.type() === 'error' && console.log(`[${mode}] ${m.text()}`));
    await page.goto(`http://127.0.0.1:18790/?mode=${mode}`);
    await page.waitForFunction(() => document.title === 'done', null, { timeout: 15000 });
    await page.close();
  }
} finally {
  await browser.close();
}
