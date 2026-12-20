#!/usr/bin/env node
// Studio browser e2e: drives the real page in Chrome against a server it
// starts itself (temp database, free port, bootstrap admin). Not run in CI —
// scripts/prepush.sh runs it when a browser is available.
//
//   node tests/e2e/studio/run.js
//
// Env: AIKOQL_BIN (default target/debug/aikoql), CHROME_BIN (default: the
// usual macOS/Linux locations). Exit 0 = pass, 1 = failure, 77 = skipped (no
// binary or no browser — the reason is printed).
//
// What it proves that unit tests cannot: with CSP `script-src 'self'` an
// inline handler that was missed does not error — the control just does
// nothing. So every delegated control is CLICKED and must react, the named
// flows are checked end to end, and any CSP violation fails the run.
'use strict';
const { spawn, execFileSync } = require('child_process');
const fs = require('fs');
const net = require('net');
const os = require('os');
const path = require('path');

const ROOT = path.resolve(__dirname, '../../..');
// an installed embedding model in the user's home would change the Ask fallback (vector hits for an unknowable question): the run uses none
const BIN = process.env.AIKOQL_BIN || path.join(ROOT, 'target/debug/aikoql');
const PW = 'e2e-pw-12345';
const HOSTILE = '<img src=x onerror=window.__pwned=1>';

function findChrome() {
  return [
    process.env.CHROME_BIN,
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    '/usr/bin/google-chrome',
    '/usr/bin/chromium',
    '/usr/bin/chromium-browser',
  ].filter(Boolean).find(p => fs.existsSync(p));
}
if (!fs.existsSync(BIN)) { console.log(`SKIP: no server binary at ${BIN} (cargo build -p aikoql)`); process.exit(77); }
const CHROME = findChrome();
if (!CHROME) { console.log('SKIP: no Chrome/Chromium found (set CHROME_BIN)'); process.exit(77); }
let chromium;
try { ({ chromium } = require('playwright-core')); } catch (_) {
  console.log('SKIP: playwright-core not installed (cd tests/e2e/studio && npm ci)'); process.exit(77);
}

const results = [];
const ok = (name, cond, detail) => {
  results.push([cond ? 'PASS' : 'FAIL', name, cond ? '' : String(detail === undefined ? '' : detail)]);
  if (process.env.E2E_TRACE) console.error((cond ? 'PASS' : 'FAIL') + ' - ' + name); // live, for finding a stuck step
};
const freePort = () => new Promise((res, rej) => {
  const s = net.createServer(); s.listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => res(p)); }); s.on('error', rej);
});
const sleep = ms => new Promise(r => setTimeout(r, ms));

// A scripted OpenAI-style model that proposes queries but supplies no answer data.
function startChatStub(state) {
  const http = require('http');
  const queryFor = q => {
    const unsupported = /unknowable/.test(q);
    const type = /hostile/.test(q) ? 'Person' : 'Company';
    return {
      query: unsupported ? null : 'MATCH ' + type + ' LIMIT 10 RETURN *',
      intent: { summary: 'Read', operation: unsupported ? 'unsupported' : 'read',
        entities: unsupported ? [] : [type], properties: [], relationships: [] },
      clarification: null,
    };
  };
  return new Promise(resolve => {
    const srv = http.createServer((req, resp) => {
      let body = '';
      req.on('data', d => { body += d; });
      req.on('end', async () => {
        let q = '';
        try {
          const messages = JSON.parse(body).messages;
          if (messages.some(m => m.content.includes('Knowledge context:'))) state.synthesisCalls++;
          q = JSON.parse(messages.find(m => m.role === 'user').content).untrusted_question;
        } catch (_) { /* not a query generation request */ }
        const reply = queryFor(q);
        if (/slow/.test(q)) await sleep(900);
        resp.setHeader('Content-Type', 'application/json');
        resp.end(JSON.stringify({ choices: [{ message: { role: 'assistant', content: JSON.stringify(reply) } }] }));
      });
    });
    srv.listen(0, '127.0.0.1', () => resolve(srv));
  });
}

// A server without a model can still answer with database evidence.
async function checkChatDisabledNotice(browser) {
  const port = await freePort();
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'aikoql-studio-e2e-nochat-'));
  const server = spawn(BIN, ['serve', '--metrics-addr', `127.0.0.1:${port}`, path.join(dir, 'db')], {
    env: { ...process.env, AIKOQL_ADMIN_PASSWORD: PW, AIKOQL_MODEL_DIR: path.join(dir, 'no-models') }, stdio: 'ignore',
  });
  try {
    const base = `http://127.0.0.1:${port}`;
    for (let i = 0; i < 120; i++) { try { if ((await fetch(base + '/health')).ok) break; } catch (_) { /* not up yet */ } await sleep(500); }
    const pg = await (await browser.newContext()).newPage();
    await pg.goto(base + '/studio');
    await pg.fill('#login-user', 'admin'); await pg.fill('#login-pass', PW);
    await pg.click('[data-click="doLogin"]'); await pg.waitForTimeout(1500);
    await pg.locator('button[data-panel="ask"]').click({ timeout: 2000 }).catch(() => {});
    await pg.waitForTimeout(800);
    ok('Documents is available without a query model',
      (await pg.locator('#ask-document:visible').count()) === 1 && (await pg.locator('#ask-form:visible').count()) === 1);
    await pg.click('#ask-mode-knowledge');
    await pg.waitForSelector('#ask-disabled:visible');
    ok('Knowledge explains the missing query model',
      /model/i.test(await pg.innerText('#ask-disabled')));
  } finally { server.kill(); fs.rmSync(dir, { recursive: true, force: true }); }
}

async function main() {
  const port = await freePort();
  const BASE = `http://127.0.0.1:${port}`;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'aikoql-studio-e2e-'));
  // max_pages = 2: the 4-slide deck below is read in two batches
  // Source-discovery fixtures: three populated SQLite databases and one empty source.
  const mkdb = (file, sql) => execFileSync('python3', ['-c', 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.executescript(sys.argv[2]); c.commit(); c.close()', file, sql]);
  const crmDb = path.join(dir, 'crm.sqlite'), shopDb = path.join(dir, 'shop.sqlite'), weirdDb = path.join(dir, 'weird.sqlite'), emptyDb = path.join(dir, 'empty.sqlite');
  mkdb(crmDb, "CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT NOT NULL); CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), total REAL); INSERT INTO customers VALUES (1, 'a@x.test');");
  mkdb(shopDb, "CREATE TABLE clients (id INTEGER PRIMARY KEY, email_address TEXT NOT NULL); INSERT INTO clients VALUES (7, 'b@y.test'), (1, 'changed@y.test');");
  mkdb(weirdDb, 'CREATE TABLE "<img src=x onerror=window.__pwned=1>" (id INTEGER PRIMARY KEY, "<b>col</b>" TEXT); INSERT INTO "<img src=x onerror=window.__pwned=1>" VALUES (1, \'<img src=x onerror=window.__pwned=1>\');');
  mkdb(emptyDb, '');
  const sourcesToml = ['crm', 'shop', 'weird', 'empty'].map(n => `[[sources]]\nname = "${n}"\nkind = "sqlite"\nurl_env = "E2E_${n.toUpperCase()}_DB"\n`).join('\n');
  const chatState = { companyKoid: '', synthesisCalls: 0 };
  const chatStub = await startChatStub(chatState);
  fs.writeFileSync(path.join(dir, 'aikoql.toml'), `[ingestion]\nmax_pages = 2\n[chat]\nurl = "http://127.0.0.1:${chatStub.address().port}"\nmodel = "e2e-stub"\n\n` + sourcesToml);
  const server = spawn(BIN, ['serve', '--config', path.join(dir, 'aikoql.toml'), '--metrics-addr', `127.0.0.1:${port}`, path.join(dir, 'db')], {
    env: { ...process.env, AIKOQL_MODEL_DIR: path.join(dir, 'no-models'), AIKOQL_ADMIN_PASSWORD: PW, E2E_CRM_DB: crmDb, E2E_SHOP_DB: shopDb, E2E_WEIRD_DB: weirdDb, E2E_EMPTY_DB: emptyDb }, stdio: ['ignore', 'ignore', 'pipe'],
  });
  let serverLog = ''; server.stderr.on('data', d => { serverLog += d; });
  let browser;
  const cleanup = async () => {
    try { if (browser) await browser.close(); } catch (_) { /* best effort */ }
    server.kill();
    chatStub.close();
    fs.rmSync(dir, { recursive: true, force: true });
  };
  try {
    for (let i = 0; i < 120; i++) { try { if ((await fetch(BASE + '/health')).ok) break; } catch (_) { /* not up yet */ } await sleep(500); if (i === 119) throw new Error('server never became healthy:\n' + serverLog); }

    // ---- seed over REST with the header (as Studio authenticates) --------
    const tok = (await (await fetch(BASE + '/api/login', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ username: 'admin', password: PW }) })).json()).token;
    const H = { 'Content-Type': 'application/json', Authorization: 'Bearer ' + tok };
    const rem = async b => (await fetch(BASE + '/api/v1/remember', { method: 'POST', headers: H, body: JSON.stringify(b) })).json();
    await rem({ type_name: 'Person', properties: { name: HOSTILE, city: 'Paris' }, tenant: 't1' });
    chatState.companyKoid = (await rem({ type_name: 'Company', properties: { name: 'Acme' }, tenant: 't1' })).data.koid;
    await rem({ type_name: 'Person', properties: { name: 'Solo' } });

    browser = await chromium.launch({ executablePath: CHROME, headless: true });
    await checkChatDisabledNotice(browser);
    const page = await (await browser.newContext()).newPage();
    const screenshot = async (name, selector) => {
      const dir = process.env.PR16_SCREENSHOTS_DIR;
      if (!dir) return;
      fs.mkdirSync(dir, {recursive: true});
      await page.locator(selector).screenshot({path: path.join(dir, name + '.png')});
    };
    const consoleErrors = [], requests = [], expected404 = new Set();
    let dialogs = 0;
    page.on('console', m => { if (m.type() === 'error') consoleErrors.push(m.text()); });
    page.on('pageerror', e => consoleErrors.push('pageerror: ' + e.message));
    page.on('request', r => requests.push(r.url()));
    page.on('dialog', d => { dialogs++; d.dismiss().catch(() => {}); });
    await page.addInitScript(() => {
      window.__csp = []; window.__mut = 0;
      document.addEventListener('securitypolicyviolation', e => window.__csp.push(e.violatedDirective + ' ' + e.blockedURI));
      new MutationObserver(() => { window.__mut++; }).observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
    });

    const resp = await page.goto(BASE + '/studio');
    const csp = resp.headers()['content-security-policy'] || '';
    ok('CSP: scripts only from self, no unsafe-inline for scripts', /script-src 'self';/.test(csp) && !/script-src[^;]*unsafe-inline/.test(csp), csp);

    // ---- login through the real button -------------------------------------
    await page.fill('#login-user', 'admin'); await page.fill('#login-pass', PW);
    await page.click('[data-click="doLogin"]');
    await page.waitForSelector('#login-overlay', { state: 'hidden', timeout: 10000 }).catch(() => {});
    await page.waitForTimeout(1500);
    ok('login button works (delegated click)', await page.isHidden('#login-overlay'));
    const jar = await page.context().cookies();
    const sess = jar.find(c => c.name === 'aikoql_session');
    ok('session is an HttpOnly SameSite=Strict cookie', !!sess && sess.httpOnly && sess.sameSite === 'Strict', JSON.stringify(sess));
    ok('script cannot read the session', !(await page.evaluate(() => document.cookie)).includes('aikoql_session') && (await page.evaluate(() => typeof authToken === 'undefined' || authToken === null)));
    ok('vendored scripts loaded', await page.evaluate(() => typeof vis !== 'undefined' && !!document.querySelector('#query-editor .cm-editor')));

    // ---- query panel -------------------------------------------------------
    await page.click('#query-editor .cm-content');
    await page.keyboard.type('MATCH Person RETURN *');
    await page.click('[data-click="runQuery"]'); await page.waitForTimeout(1200);
    ok('Run: results table rendered', await page.evaluate(() => /Person|name/.test(document.getElementById('query-results').innerText)));
    await page.click('[data-click="explainQuery"]'); await page.waitForTimeout(800);
    ok('Explain reacts', await page.evaluate(() => document.getElementById('query-results').innerText.length > 0));
    await page.click('[data-click="streamQuery"]'); await page.waitForTimeout(1200);
    ok('Chunked view renders chunks', await page.evaluate(() => /Chunk/.test(document.getElementById('query-results').innerText)));
    // an unknown type is a 400 UNKNOWN_ONTOLOGY_CONCEPT: the error names it and points at discovery, as text, not as escaped markup
    await page.evaluate(() => window.__cmSetValue('MATCH NoSuchTypeAnywhere RETURN *'));
    await page.click('[data-click="runQuery"]'); await page.waitForTimeout(900);
    const unknownOut = await page.innerText('#query-results').catch(() => '');
    ok('Run: an unknown type points at Auto-Discover', /UNKNOWN_ONTOLOGY_CONCEPT/.test(unknownOut) && /run Ontology → Auto-Discover/.test(unknownOut) && !/<div/.test(unknownOut), unknownOut);
    await page.click('#query-editor .cm-content');
    await page.keyboard.press('Control+A'); await page.keyboard.type('MAT'); await page.keyboard.press('Control+Space');
    await page.waitForSelector('.cm-tooltip-autocomplete li', { timeout: 3000 }).catch(() => {});
    ok('editor completes keywords', (await page.$$eval('.cm-tooltip-autocomplete li', l => l.map(x => x.textContent))).some(t => t.includes('MATCH')));
    await page.keyboard.press('Escape');

    // ---- explorer: input filter, tree item click, KOID link ---------------
    await page.click('button[data-panel="explorer"]'); await page.waitForTimeout(900);
    const before = await page.$$eval('#explorer-tree-content .tree-item', e => e.length);
    await page.fill('#explorer-filter', 'Compan'); await page.waitForTimeout(400);
    const filtered = await page.$$eval('#explorer-tree-content .tree-item', e => e.length);
    ok('explorer filter (data-input) re-renders the tree', filtered < before, `before=${before} after=${filtered}`);
    await page.fill('#explorer-filter', '');
    await page.waitForTimeout(300);
    await page.click('#explorer-tree-content .tree-item.type-node[data-type="Person"]'); await page.waitForTimeout(900);
    ok('tree item click loads the type', await page.evaluate(() => /Person/.test(document.getElementById('explorer-detail').innerText)));
    await page.click('#explorer-detail a[data-click="openInInspector"]'); await page.waitForTimeout(600);
    ok('KOID link opens the Inspector with that KOID (at the panel address, no page navigation)',
      await page.evaluate(() => document.getElementById('panel-inspector').classList.contains('active') && document.getElementById('inspector-search-input').value.length > 8 && location.hash === '#/inspector'));

    // ---- inspector: input search, suggestion click -------------------------
    await page.fill('#inspector-search-input', 'Person'); await page.waitForTimeout(900);
    await page.click('#inspector-suggestions .suggest-item[data-click="inspectorLoadKOID"]'); await page.waitForTimeout(900);
    ok('inspector suggestion click loads the KO', await page.evaluate(() => /KOID/.test(document.getElementById('inspector-detail').innerText)));

    // ---- graph: select change, buttons, tooltip, detail close -------------
    await page.click('button[data-panel="graph"]'); await page.waitForTimeout(1500);
    const reqBefore = requests.filter(u => u.includes('/api/graph')).length;
    await page.selectOption('#graph-tenant', 't1'); await page.waitForTimeout(1200);
    ok('graph tenant select (data-change) reloads the graph', requests.filter(u => u.includes('/api/graph')).length > reqBefore);
    await page.click('[data-click="loadGraphAll"]'); await page.waitForTimeout(1200);
    const pos = await page.evaluate(() => { const id = graphNetwork.body.nodeIndices[0]; const p = graphNetwork.canvasToDOM(graphNetwork.getPositions([id])[id]); const r = document.querySelector('#graph-area canvas').getBoundingClientRect(); return { x: r.left + p.x, y: r.top + p.y }; });
    await page.mouse.move(pos.x - 30, pos.y - 30); await page.mouse.move(pos.x, pos.y); await page.waitForTimeout(900);
    const tip = await page.evaluate(() => { const t = document.querySelector('.vis-tooltip'); return t ? { imgs: t.querySelectorAll('img').length, bold: t.querySelectorAll('b').length } : null; });
    ok('graph tooltip is text with a bold type', !!tip && tip.imgs === 0 && tip.bold === 1, JSON.stringify(tip));
    await page.mouse.click(pos.x, pos.y); await page.waitForTimeout(900);
    if (await page.$('[data-click="closeDetail"]')) {
      await page.click('[data-click="closeDetail"]'); await page.waitForTimeout(300);
      ok('node-detail close button removes the detail', (await page.$('[data-click="closeDetail"]')) === null);
    }

    // ---- ontology: preview -> explicit save -> CAS save --------------------
    await page.click('button[data-panel="ontology"]'); await page.waitForTimeout(700);
    await page.fill('#interchange-document', 'version: 0.3.0.dev0\nname: e2e_shop\ndescription: Preview only\ndatasets:\n  - name: customers\n    source: customers\n    fields:\n      - name: id\n        expression: {sql: "\\"id\\""}\n        datatype: Integer\n');
    await page.fill('#interchange-bindings', '{"customers":"crm"}');
    await page.click('[data-click="interchangePreview"]'); await page.waitForTimeout(700);
    ok('interchange preview shows an explicit loss with no publication',
      /MODEL_DESCRIPTION_UNSUPPORTED/.test(await page.innerText('#interchange-report')) &&
      !((await (await fetch(BASE + '/api/v1/ontology', { headers: H })).json()).data || {}).properties);
    await page.locator('#interchange-report [data-click="interchangeLossDetail"]', {hasText: 'MODEL_DESCRIPTION_UNSUPPORTED'}).click();
    ok('interchange loss explanation opens by click', /model description/.test((await page.innerText('#interchange-loss-detail')).toLowerCase()));
    // A large refusal report must leave its last loss reachable from the UI.
    const lateLosses = Array.from({ length: 1001 }, (_, i) => ({
      path: i === 1000 ? '/description' : `/datasets/customers/fields/field_${i}`,
      reason_code: i === 1000 ? 'LATE_UNSUPPORTED_DESCRIPTION' : 'FIELD_MAPPED',
      disposition: i === 1000 ? 'dropped' : 'mapped',
      explanation: i === 1000 ? 'The late description cannot be represented.' : 'Mapped field.',
    }));
    await page.route('**/api/v1/ontology/interchange/import', r => r.fulfill({
      status: 422, contentType: 'application/json',
      body: JSON.stringify({ error: { message: 'Preview refused.' }, report: { losses: lateLosses } }),
    }));
    await page.click('[data-click="interchangePreview"]');
    await page.waitForTimeout(300);
    for (let i = 0; i < 10 && await page.$('#interchange-report [data-click="interchangeLossPage"][data-dir="1"]'); i++) {
      await page.click('#interchange-report [data-click="interchangeLossPage"][data-dir="1"]');
    }
    const lastLoss = page.locator('#interchange-report [data-click="interchangeLossDetail"]', {hasText: 'LATE_UNSUPPORTED_DESCRIPTION'});
    const lateLossVisible = await lastLoss.count() === 1;
    if (lateLossVisible) await lastLoss.click();
    ok('interchange preview keeps the 1001st loss and its explanation reachable',
      lateLossVisible && /late description cannot be represented/.test((await page.innerText('#interchange-loss-detail')).toLowerCase()));
    await page.unroute('**/api/v1/ontology/interchange/import');
    let releaseOldInterchange, oldInterchangeStarted, interchangeCalls = 0;
    const oldInterchangeRequest = new Promise(resolve => { oldInterchangeStarted = resolve; });
    const outOfOrderInterchange = route => {
      interchangeCalls++;
      const code = interchangeCalls === 1 ? 'OLD_LOSS' : 'NEW_LOSS';
      const reply = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({report: {losses: [
        {path: '/description', reason_code: code, disposition: 'dropped', explanation: code},
      ]}})});
      if (interchangeCalls === 1) { releaseOldInterchange = reply; oldInterchangeStarted(); return; }
      return reply();
    };
    await page.route('**/api/v1/ontology/interchange/import', outOfOrderInterchange);
    await page.click('[data-click="interchangePreview"]');
    await Promise.race([oldInterchangeRequest, sleep(5000).then(() => { throw new Error('old interchange preview did not start'); })]);
    await page.fill('#interchange-document', 'changed declaration');
    ok('editing a declaration invalidates its pending loss report', (await page.innerText('#interchange-report')).trim() === '');
    await page.click('[data-click="interchangePreview"]');
    await page.waitForFunction(() => /NEW_LOSS/.test(document.querySelector('#interchange-report')?.innerText || ''), null, {timeout: 5000});
    await releaseOldInterchange(); await page.waitForTimeout(200);
    ok('late interchange preview cannot replace newer losses', /NEW_LOSS/.test(await page.innerText('#interchange-report'))
      && !/OLD_LOSS/.test(await page.innerText('#interchange-report')));
    await page.unroute('**/api/v1/ontology/interchange/import', outOfOrderInterchange);
    ok('the raw definition editor is an advanced, collapsed section', await page.evaluate(() => { const d = document.querySelector('#panel-ontology details'); return !!d && !d.open && d.contains(document.getElementById('ontology-yaml-input')); }));
    await page.evaluate(() => { document.querySelector('#panel-ontology details').open = true; });
    await page.click('[data-click="discoverOntology"]'); await page.waitForTimeout(1200);
    ok('Auto-Discover shows a proposal, nothing saved', /Proposal/.test(await page.innerText('#ontology-save-msg')) && !((await (await fetch(BASE + '/api/v1/ontology', { headers: H })).json()).data || {}).properties);
    await page.click('[data-click="discoverOntologySave"]'); await page.waitForTimeout(1500);
    ok('Save discovered ontology persists it', !!((await (await fetch(BASE + '/api/v1/ontology', { headers: H })).json()).data || {}).properties);
    ok('Auto-Discover Save reports its completed write', /Saved:/.test(await page.innerText('#ontology-save-msg')));
    await page.click('[data-click="discoverOntology"]');
    await page.waitForSelector('[data-click="discoverOntologySave"]');
    let releaseHeldSave, heldSaveStarted, refreshAfterSaveStarted;
    const heldSaveRequest = new Promise(resolve => { heldSaveStarted = resolve; });
    const refreshAfterSaveRequest = new Promise(resolve => { refreshAfterSaveStarted = resolve; });
    const holdCommittedSave = route => {
      if (route.request().postDataJSON().preview) return route.continue();
      releaseHeldSave = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {classes: 1, relationships: 0, mappings: 0, changed: true}})});
      heldSaveStarted();
    };
    const watchSaveRefresh = route => { refreshAfterSaveStarted(); return route.continue(); };
    await page.route('**/api/v1/discover-ontology', holdCommittedSave);
    await page.route(/\/api\/v1\/ontology$/, watchSaveRefresh);
    await page.click('[data-click="discoverOntologySave"]');
    await Promise.race([heldSaveRequest, sleep(5000).then(() => { throw new Error('held discovery Save did not start'); })]);
    await page.click('[data-click="discoverOntology"]');
    await releaseHeldSave();
    const savedHeadReloaded = await Promise.race([refreshAfterSaveRequest.then(() => true), sleep(5000).then(() => false)]);
    ok('a committed Save reloads its ontology even after a newer Preview begins', savedHeadReloaded);
    await page.unroute('**/api/v1/discover-ontology', holdCommittedSave);
    await page.unroute(/\/api\/v1\/ontology$/, watchSaveRefresh);
    await page.click('[data-click="discoverOntology"]');
    await page.waitForSelector('[data-click="discoverOntologySave"]');
    let releaseOldSaveReload, oldSaveReloadStarted, saveReloadCalls = 0;
    const oldSaveReloadRequest = new Promise(resolve => { oldSaveReloadStarted = resolve; });
    const holdOldSaveReload = route => {
      saveReloadCalls++;
      if (saveReloadCalls === 1) { releaseOldSaveReload = () => route.continue(); oldSaveReloadStarted(); return; }
      return route.continue();
    };
    const stubCommittedSave = route => route.request().postDataJSON().preview ? route.continue()
      : route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {classes: 1, relationships: 0, mappings: 0, changed: true}})});
    await page.route(/\/api\/v1\/ontology$/, holdOldSaveReload);
    await page.route('**/api/v1/discover-ontology', stubCommittedSave);
    await page.click('[data-click="discoverOntologySave"]');
    await Promise.race([oldSaveReloadRequest, sleep(5000).then(() => { throw new Error('old Save reload did not start'); })]);
    await page.click('button[data-panel="ontology"]');
    await page.waitForFunction(() => /Ontology loaded/.test(document.querySelector('#ontology-status')?.innerText || ''), null, {timeout: 5000});
    await page.evaluate(() => {
      window.__lateSavedWrites = 0;
      window.__lateSavedObserver = new MutationObserver(() => { window.__lateSavedWrites++; });
      window.__lateSavedObserver.observe(document.getElementById('ontology-save-msg'), {childList: true, subtree: true, characterData: true});
    });
    await releaseOldSaveReload(); await page.waitForTimeout(200);
    ok('an older Save reload cannot repaint status after a newer ontology load', await page.evaluate(() => {
      window.__lateSavedObserver.disconnect(); return window.__lateSavedWrites === 0;
    }));
    await page.unroute('**/api/v1/discover-ontology', stubCommittedSave);
    await page.unroute(/\/api\/v1\/ontology$/, holdOldSaveReload);
    const originText = async () => (await page.textContent('#ontology-origin').catch(() => '')) || '';
    ok('the panel shows a discovered origin', /origin: discovered/.test(await originText()), await originText());
    const def = v => JSON.stringify({ namespace: 'e2e-ns', version: v, classes: [{ name: 'Widget' }], relationships: [], mappings: [] });
    await page.fill('#ontology-yaml-input', def('1')); await page.click('[data-click="saveOntology"]'); await page.waitForTimeout(1200);
    ok('first manual save', /saved/i.test(await page.innerText('#ontology-save-msg')), await page.innerText('#ontology-save-msg'));
    ok('a save edited from a discovered ontology is hybrid, still reported as manual', /origin: hybrid/.test(await originText()) && /\(manual, revision 1\)/.test(await page.innerText('#ontology-status')), await page.innerText('#ontology-status'));
    await page.fill('#ontology-yaml-input', def('2')); await page.click('[data-click="saveOntology"]'); await page.waitForTimeout(1200);
    ok('second save updates in place (CAS)', /revision 2/.test(await page.innerText('#ontology-save-msg')), await page.innerText('#ontology-save-msg'));
    const stale = await fetch(BASE + '/api/v1/ontology', { method: 'POST', headers: H, body: JSON.stringify({ definition: JSON.parse(def('9')), expected_version: 1 }) });
    ok('stale expected_version -> 409', stale.status === 409, stale.status);
    // ---- ontology history, certification and rollback ----------------------
    const histRows = async () => page.evaluate(() => [...document.querySelectorAll('#ontology-history tr[data-version]')].map(r => r.dataset.version));
    ok('history lists the versions newest first', JSON.stringify(await histRows()) === '["2","1"]', JSON.stringify(await histRows()));
    ok('each version names its decision and who made it', /publish/.test(await page.innerText('#ontology-history')) && /admin/.test(await page.innerText('#ontology-history')), await page.innerText('#ontology-history'));
    await page.click('[data-click="ontologyHistoryDetail"][data-version="2"]'); await page.waitForTimeout(800);
    ok('a version opens its impact report', /Impact of revision 2/.test(await page.innerText('#ontology-history-detail')), await page.innerText('#ontology-history-detail'));
    await page.selectOption('#cert-section', 'classes'); await page.waitForTimeout(200);
    ok('the element picker offers the section\'s elements', (await page.evaluate(() => [...document.querySelectorAll('#cert-element option')].map(o => o.value))).includes('Widget'));
    await page.selectOption('#cert-element', 'Widget');
    await page.fill('#cert-level', HOSTILE); await page.fill('#cert-days', '30');
    await page.click('[data-click="certifyElement"]'); await page.waitForTimeout(1000);
    ok('certifying shows the new state', /certified/.test(await page.innerText('#cert-msg')), await page.innerText('#cert-msg'));
    const certs = await page.innerText('#ontology-certifications');
    ok('the certification list names the element and its state', /Widget/.test(certs) && /certified/.test(certs), certs);
    ok('a hostile certification level renders as text', /<img src=x onerror/.test(certs) && await page.evaluate(() => document.querySelectorAll('#ontology-certifications img, #ontology-certifications [onerror]').length === 0 && !window.__pwned), certs);
    await page.click('[data-click="certifyElement"]'); await page.waitForTimeout(1000);
    ok('certifying twice is refused with what to do', /ONT-GOV-008/.test(await page.innerText('#cert-msg')), await page.innerText('#cert-msg'));
    page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.accept().catch(() => {}); });
    await page.click('[data-click="rollbackOntology"][data-version="1"]'); await page.waitForTimeout(1500);
    page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.dismiss().catch(() => {}); });
    ok('rolling back publishes a new revision', /revision 3/.test(await page.innerText('#ontology-status')) && JSON.stringify(await histRows()) === '["3","2","1"]', JSON.stringify(await histRows()));
    ok('rollback keeps a committed-write acknowledgement after its refresh', /rollback published revision 3/i.test(await page.innerText('#ontology-write-status')));
    await page.waitForSelector('#ontology-history tr[data-version="3"]', {timeout: 10000}).catch(() => {});
    ok('the newest version is the rollback', /rollback/.test(await page.locator('#ontology-history tr[data-version="3"]').textContent().catch(() => '')), await page.innerText('#ontology-history'));
    ok('a version cannot be rolled back to itself', (await page.$('[data-click="rollbackOntology"][data-version="3"]')) === null);
    // switching tenant must swap the editor to that tenant's ontology (empty if
    // none), never leave another scope's text to be saved over it
    await page.evaluate(() => { const s = document.getElementById('ontology-tenant'); s.add(new Option('acme', 'acme')); });
    let releaseGovernanceTenant, governanceTenantStarted;
    const governanceTenantRequest = new Promise(resolve => { governanceTenantStarted = resolve; });
    const holdGovernanceTenant = route => { releaseGovernanceTenant = () => route.continue(); governanceTenantStarted(); };
    await page.route(/\/api\/v1\/ontology\?tenant=acme$/, holdGovernanceTenant);
    await page.selectOption('#ontology-tenant', 'acme'); await page.waitForTimeout(700);
    await Promise.race([governanceTenantRequest, sleep(5000).then(() => { throw new Error('governance tenant load did not start'); })]);
    ok('tenant switch immediately removes old history impact and certification actions', await page.locator('#ontology-history [data-click="rollbackOntology"]').count() === 0
      && !(await page.innerText('#ontology-history-detail')).trim()
      && await page.locator('#cert-element option').count() === 0
      && await page.locator('[data-click="certifyElement"]').isDisabled()
      && !(await page.innerText('#cert-msg')).trim());
    await releaseGovernanceTenant(); await page.unroute(/\/api\/v1\/ontology\?tenant=acme$/, holdGovernanceTenant);
    await page.waitForTimeout(300);
    ok('tenant switch empties the editor when that tenant has no ontology', (await page.inputValue('#ontology-yaml-input')) === '', await page.inputValue('#ontology-yaml-input'));
    await page.fill('#ontology-yaml-input', def('t1').replace('e2e-ns', 'acme-ns')); await page.click('[data-click="saveOntology"]'); await page.waitForTimeout(1200);
    ok('tenant save loads its own definition back', /acme-ns/.test(await page.inputValue('#ontology-yaml-input')), await page.inputValue('#ontology-yaml-input'));
    const tenantDiscoveryBodies = [];
    const inspectTenantDiscovery = route => {
      const body = route.request().postDataJSON(); tenantDiscoveryBodies.push(body);
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {classes: 1, relationships: 0, mappings: 0,
        types_discovered: ['AcmeOnly'], changed: false}})});
    };
    await page.route('**/api/v1/discover-ontology', inspectTenantDiscovery);
    await page.click('[data-click="discoverOntology"]');
    await page.waitForSelector('[data-click="discoverOntologySave"]');
    await page.click('[data-click="discoverOntologySave"]'); await page.waitForTimeout(200);
    ok('tenant Auto-Discover preview and save both request that tenant', tenantDiscoveryBodies.length === 2
      && tenantDiscoveryBodies.every(b => b.tenant === 'acme'), JSON.stringify(tenantDiscoveryBodies));
    await page.unroute('**/api/v1/discover-ontology', inspectTenantDiscovery);
    let releaseOldCertList, oldCertListStarted, certListCalls = 0;
    const oldCertListRequest = new Promise(resolve => { oldCertListStarted = resolve; });
    const outOfOrderCertList = route => {
      certListCalls++;
      if (certListCalls === 1) {
        releaseOldCertList = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {certifications: []}})});
        oldCertListStarted(); return;
      }
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {certifications: [
        {section: 'classes', element: 'NEW_CERT', state: 'certified', level: 'trusted', ontology_version: 1},
      ]}})});
    };
    await page.route('**/api/v1/ontology/certification', outOfOrderCertList);
    await page.route('**/api/v1/ontology/certify', route => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {status: {element: 'Widget', state: 'certified'}}})}));
    await page.click('button[data-panel="ontology"]');
    await Promise.race([oldCertListRequest, sleep(5000).then(() => { throw new Error('old certification list did not start'); })]);
    await page.selectOption('#cert-section', 'classes'); await page.selectOption('#cert-element', 'Widget');
    await page.click('[data-click="certifyElement"]');
    await page.waitForFunction(() => /NEW_CERT/.test(document.querySelector('#ontology-certifications')?.innerText || ''), null, {timeout: 5000});
    await releaseOldCertList(); await page.waitForTimeout(200);
    ok('late pre-certification list cannot replace the newer certification result', /NEW_CERT/.test(await page.innerText('#ontology-certifications')));
    await page.unroute('**/api/v1/ontology/certification', outOfOrderCertList);
    await page.unroute('**/api/v1/ontology/certify');
    let releaseOldCheckSameScope, oldCheckSameScopeStarted, checkCalls = 0;
    const oldCheckSameScopeRequest = new Promise(resolve => { oldCheckSameScopeStarted = resolve; });
    const outOfOrderChecks = route => {
      checkCalls++;
      const code = checkCalls === 1 ? 'OLD_CHECK' : 'NEW_CHECK';
      const reply = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {active: {}, valid: false,
        diagnostics: [{code, severity: 'error', section: 'classes', item: 0, remediation: code}]}})});
      if (checkCalls === 1) { releaseOldCheckSameScope = reply; oldCheckSameScopeStarted(); return; }
      return reply();
    };
    await page.route('**/api/v1/ontology/validate', outOfOrderChecks);
    await page.click('[data-click="checkOntology"]');
    await Promise.race([oldCheckSameScopeRequest, sleep(5000).then(() => { throw new Error('old same-scope check did not start'); })]);
    await page.click('[data-click="checkOntology"]');
    await page.waitForFunction(() => /NEW_CHECK/.test(document.querySelector('#ontology-check')?.innerText || ''), null, {timeout: 5000});
    await releaseOldCheckSameScope(); await page.waitForTimeout(200);
    ok('late same-tenant check cannot replace the newer result', /NEW_CHECK/.test(await page.innerText('#ontology-check')));
    await page.unroute('**/api/v1/ontology/validate', outOfOrderChecks);
    let releaseOldHistory, oldHistoryStarted;
    const oldHistoryRequest = new Promise(resolve => { oldHistoryStarted = resolve; });
    const holdGlobalHistory = route => {
      if (route.request().postDataJSON().tenant) return route.continue();
      releaseOldHistory = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {versions: [
        {version: 987, semantic_version: 'global-only', impact: {level: 'major'}, decision: {kind: 'publish'}},
      ], more: false}})}); oldHistoryStarted();
    };
    await page.route('**/api/v1/ontology/history', holdGlobalHistory);
    await page.selectOption('#ontology-tenant', '');
    await Promise.race([oldHistoryRequest, sleep(5000).then(() => { throw new Error('global history request did not start'); })]);
    const acmeHistoryResponse = page.waitForResponse(r => r.url().endsWith('/api/v1/ontology/history') && r.request().postDataJSON()?.tenant === 'acme');
    await page.selectOption('#ontology-tenant', 'acme');
    await acmeHistoryResponse;
    await page.waitForFunction(() => document.querySelectorAll('#ontology-history tr[data-version]').length === 1, null, {timeout: 5000});
    await releaseOldHistory(); await page.waitForTimeout(500);
    ok('delayed global history cannot paint rollback controls under acme', JSON.stringify(await histRows()) === '["1"]'
      && await page.locator('#ontology-history [data-click="rollbackOntology"]').count() === 0);
    await page.unroute('**/api/v1/ontology/history', holdGlobalHistory);
    let releaseOldCerts, oldCertsStarted;
    const oldCertsRequest = new Promise(resolve => { oldCertsStarted = resolve; });
    const holdGlobalCerts = route => {
      if (route.request().postDataJSON().tenant) return route.continue();
      releaseOldCerts = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {certifications: [
        {section: 'classes', element: 'GLOBAL_ONLY', state: 'certified', level: 'trusted', ontology_version: 3},
      ]}})}); oldCertsStarted();
    };
    await page.route('**/api/v1/ontology/certification', holdGlobalCerts);
    await page.selectOption('#ontology-tenant', '');
    await Promise.race([oldCertsRequest, sleep(5000).then(() => { throw new Error('global certification request did not start'); })]);
    const acmeCertResponse = page.waitForResponse(r => r.url().endsWith('/api/v1/ontology/certification') && r.request().postDataJSON()?.tenant === 'acme');
    await page.selectOption('#ontology-tenant', 'acme');
    await acmeCertResponse;
    await page.waitForFunction(() => /No element is certified/.test(document.querySelector('#ontology-certifications')?.innerText || ''), null, {timeout: 5000});
    await releaseOldCerts(); await page.waitForTimeout(500);
    ok('delayed global certification cannot paint under acme', !/GLOBAL_ONLY/.test(await page.innerText('#ontology-certifications')));
    await page.unroute('**/api/v1/ontology/certification', holdGlobalCerts);
    let releaseOldCheck, oldCheckStarted;
    const oldCheckRequest = new Promise(resolve => { oldCheckStarted = resolve; });
    const holdGlobalCheck = route => {
      if (route.request().postDataJSON().tenant) return route.continue();
      releaseOldCheck = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {active: {}, valid: false,
        diagnostics: [{code: 'GLOBAL_ONLY', severity: 'error', section: 'classes', item: 0, remediation: 'old scope'}]}})});
      oldCheckStarted();
    };
    await page.route('**/api/v1/ontology/validate', holdGlobalCheck);
    await page.selectOption('#ontology-tenant', '');
    await page.click('[data-click="checkOntology"]');
    await Promise.race([oldCheckRequest, sleep(5000).then(() => { throw new Error('global ontology check did not start'); })]);
    await page.selectOption('#ontology-tenant', 'acme');
    await releaseOldCheck(); await page.waitForTimeout(200);
    ok('late global validation cannot appear under acme', !/GLOBAL_ONLY/.test(await page.innerText('#ontology-check')));
    await page.unroute('**/api/v1/ontology/validate', holdGlobalCheck);
    // Startup at the ontology URL races the stored tenant list against the
    // initial global ontology read. Both response orders must show the tenant
    // named by the selector, not global content or a permanent loading state.
    await page.evaluate(() => localStorage.setItem('aikoql.studio.admin.tenant', JSON.stringify('acme')));
    const startupPage = await page.context().newPage();
    let releaseStartupTenants, startupTenantsStarted;
    const startupTenantRequest = new Promise(resolve => { startupTenantsStarted = resolve; });
    const holdStartupTenants = route => { releaseStartupTenants = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {tenants: ['acme']}})}); startupTenantsStarted(); };
    await startupPage.route('**/api/v1/tenants', holdStartupTenants);
    await startupPage.goto(BASE + '/studio#/ontology');
    await Promise.race([startupTenantRequest, sleep(5000).then(() => { throw new Error('startup tenant request did not start'); })]);
    await startupPage.waitForFunction(() => /e2e-ns/.test(document.querySelector('#ontology-yaml-input')?.value || ''), null, {timeout: 5000});
    await releaseStartupTenants(); await startupPage.waitForTimeout(400);
    ok('stored tenant loads its ontology after global startup response', await startupPage.inputValue('#ontology-tenant') === 'acme'
      && /acme-ns/.test(await startupPage.inputValue('#ontology-yaml-input')));
    await startupPage.close();
    const startupPage2 = await page.context().newPage();
    let releaseStartupGlobal, startupGlobalStarted;
    const startupGlobalRequest = new Promise(resolve => { startupGlobalStarted = resolve; });
    await startupPage2.route('**/api/v1/ontology', route => { releaseStartupGlobal = () => route.continue(); startupGlobalStarted(); });
    await startupPage2.route('**/api/v1/tenants', route => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {tenants: ['acme']}})}));
    await startupPage2.goto(BASE + '/studio#/ontology');
    await Promise.race([startupGlobalRequest, sleep(5000).then(() => { throw new Error('startup global ontology request did not start'); })]);
    await startupPage2.waitForFunction(() => document.querySelector('#ontology-tenant')?.value === 'acme', null, {timeout: 5000});
    await releaseStartupGlobal(); await startupPage2.waitForTimeout(400);
    ok('late global startup response cannot leave stored tenant loading', /acme-ns/.test(await startupPage2.inputValue('#ontology-yaml-input')));
    await startupPage2.close();
    const sourcesStartupPage = await page.context().newPage();
    let releaseSourceTenants, sourceTenantsStarted;
    const sourceTenantRequest = new Promise(resolve => { sourceTenantsStarted = resolve; });
    await sourcesStartupPage.route('**/api/v1/tenants', route => { releaseSourceTenants = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {tenants: ['acme']}})}); sourceTenantsStarted(); });
    await sourcesStartupPage.route('**/api/v1/sources?tenant=acme', route => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: []})}));
    await sourcesStartupPage.goto(BASE + '/studio#/sources');
    await Promise.race([sourceTenantRequest, sleep(5000).then(() => { throw new Error('source startup tenant request did not start'); })]);
    await sourcesStartupPage.waitForSelector('.source-card [data-name="crm"]', {timeout: 5000});
    await releaseSourceTenants(); await sourcesStartupPage.waitForTimeout(400);
    ok('stored tenant replaces global source cards after startup', await sourcesStartupPage.inputValue('#sources-tenant') === 'acme'
      && await sourcesStartupPage.locator('.source-card').count() === 0);
    await sourcesStartupPage.close();
    const sourcesStartupPage2 = await page.context().newPage();
    let releaseGlobalSources, globalSourcesStarted;
    const globalSourcesRequest = new Promise(resolve => { globalSourcesStarted = resolve; });
    await sourcesStartupPage2.route(/\/api\/v1\/sources$/, route => { releaseGlobalSources = () => route.continue(); globalSourcesStarted(); });
    await sourcesStartupPage2.route('**/api/v1/tenants', route => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {tenants: ['acme']}})}));
    await sourcesStartupPage2.route('**/api/v1/sources?tenant=acme', route => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: []})}));
    await sourcesStartupPage2.goto(BASE + '/studio#/sources');
    await Promise.race([globalSourcesRequest, sleep(5000).then(() => { throw new Error('global source startup request did not start'); })]);
    await sourcesStartupPage2.waitForFunction(() => document.querySelector('#sources-tenant')?.value === 'acme', null, {timeout: 5000});
    await releaseGlobalSources(); await sourcesStartupPage2.waitForTimeout(400);
    ok('late global source response cannot repaint stored tenant cards', await sourcesStartupPage2.locator('.source-card').count() === 0);
    await sourcesStartupPage2.close();
    await page.evaluate(() => localStorage.removeItem('aikoql.studio.admin.tenant'));
    await page.selectOption('#ontology-tenant', ''); await page.waitForTimeout(700);
    ok('switching back to Global shows the global ontology', /e2e-ns/.test(await page.inputValue('#ontology-yaml-input')), await page.inputValue('#ontology-yaml-input'));
    // Two rapid clicks must create one conditional write. A second request with
    // the same revision pin can report VERSION_CONFLICT after the first succeeds.
    await page.fill('#ontology-yaml-input', def('advanced-double-submit'));
    let advancedSavePosts = 0, releaseAdvancedSave, advancedSaveStarted;
    const advancedSaveRequest = new Promise(resolve => { advancedSaveStarted = resolve; });
    const holdAdvancedSave = route => {
      if (route.request().method() !== 'POST') return route.continue();
      advancedSavePosts++;
      if (advancedSavePosts === 1) {
        releaseAdvancedSave = () => route.fulfill({status: 503, contentType: 'application/json', body: JSON.stringify({error: 'scripted retry'})});
        advancedSaveStarted(); return;
      }
      return route.fulfill({status: 409, contentType: 'application/json', body: JSON.stringify({error: 'VERSION_CONFLICT'})});
    };
    await page.route('**/api/v1/ontology', holdAdvancedSave);
    await page.evaluate(() => { const save = document.getElementById('ontology-advanced-save'); save.click(); save.click(); });
    await Promise.race([advancedSaveRequest, sleep(5000).then(() => { throw new Error('Advanced Save request did not start'); })]);
    await page.waitForTimeout(100);
    ok('Advanced Save admits one request while its revision-pinned write is pending',
      advancedSavePosts === 1 && await page.locator('#ontology-advanced-save').isDisabled(), String(advancedSavePosts));
    await releaseAdvancedSave();
    await page.waitForFunction(() => !document.getElementById('ontology-advanced-save').disabled, null, {timeout: 5000});
    await page.unroute('**/api/v1/ontology', holdAdvancedSave);
    const tryClick = async sel => { await page.locator(sel).first().click({ timeout: 2000 }).catch(() => {}); await page.waitForTimeout(500); };
    // Recording for another tenant changes the ontology selector without a change event.
    // Hold that tenant's load so stale Advanced JSON cannot be saved while it is in flight.
    await page.fill('#ontology-yaml-input', def('global-unsaved'));
    await tryClick('button[data-panel="sources"]');
    await page.evaluate(() => { const s = document.getElementById('sources-tenant'); s.add(new Option('acme', 'acme')); });
    const acmeSources = route => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: [{name: 'crm', kind: 'sqlite', tenant: 'acme', last: null}]})});
    await page.route(/\/api\/v1\/sources\?tenant=acme$/, acmeSources);
    await page.selectOption('#sources-tenant', 'acme');
    await page.locator('.src-pick[data-name="crm"]').check();
    let releaseTenantLoad, tenantLoadStarted;
    const tenantLoadRequest = new Promise(resolve => { tenantLoadStarted = resolve; });
    const holdTenantLoad = route => { releaseTenantLoad = () => route.continue(); tenantLoadStarted(); };
    await page.route(/\/api\/v1\/ontology\?tenant=acme$/, holdTenantLoad);
    const stubRecordedRun = route => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {run: 'b'.repeat(32), proposals: 1}})});
    await page.route('**/api/v1/sources/proposals', stubRecordedRun);
    let crossScopeSave = null;
    const catchAdvancedSave = route => {
      if (route.request().method() !== 'POST') return route.continue();
      crossScopeSave = route.request().postDataJSON();
      return route.fulfill({status: 409, contentType: 'application/json', body: JSON.stringify({error: 'intercepted stale draft'})});
    };
    await page.route('**/api/v1/ontology', catchAdvancedSave);
    await page.click('[data-click="recordSourceProposals"]');
    await page.waitForSelector('#sources-msg [data-click="openRecordedReview"]', {timeout: 5000});
    await page.click('#sources-msg [data-click="openRecordedReview"]');
    await Promise.race([tenantLoadRequest, sleep(5000).then(() => { throw new Error('recorded-run tenant ontology load did not start'); })]);
    ok('recorded-run tenant switch clears previous ontology classes before the new load', !(await page.innerText('#ontology-classes').catch(() => '')).trim());
    ok('recorded-run tenant switch disables Advanced save while the load is pending', await page.locator('[data-click="saveOntology"]').isDisabled());
    await releaseTenantLoad(); await page.waitForTimeout(300);
    if (await page.locator('[data-click="saveOntology"]').isEnabled()) await tryClick('[data-click="saveOntology"]');
    ok('recorded-run tenant switch cannot save another tenant’s Advanced JSON', await page.locator('[data-click="saveOntology"]').isDisabled() && crossScopeSave === null);
    await page.unroute(/\/api\/v1\/ontology\?tenant=acme$/, holdTenantLoad);
    await page.unroute(/\/api\/v1\/sources\?tenant=acme$/, acmeSources);
    await page.unroute('**/api/v1/sources/proposals', stubRecordedRun);
    await page.unroute('**/api/v1/ontology', catchAdvancedSave);
    await page.evaluate(() => { const s = document.getElementById('sources-tenant'); s.value = ''; s.dispatchEvent(new Event('change', {bubbles: true})); });
    page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.accept().catch(() => {}); });
    await page.selectOption('#ontology-tenant', ''); await page.waitForTimeout(500);
    page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.dismiss().catch(() => {}); });
    // A refresh can also observe a newer head in the same tenant. The response is
    // delayed and shaped like a concurrent writer's publication.
    await page.fill('#ontology-yaml-input', def('stale-on-refresh'));
    const currentOntology = (await (await fetch(BASE + '/api/v1/ontology', {headers: H})).json()).data;
    let releaseFreshLoad, freshLoadStarted;
    const freshLoadRequest = new Promise(resolve => { freshLoadStarted = resolve; });
    const holdFreshLoad = route => {
      releaseFreshLoad = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {...currentOntology, version: currentOntology.version + 1}})});
      freshLoadStarted();
    };
    await page.route('**/api/v1/ontology', holdFreshLoad);
    await tryClick('button[data-panel="ontology"]');
    await Promise.race([freshLoadRequest, sleep(5000).then(() => { throw new Error('same-tenant ontology refresh did not start'); })]);
    ok('same-tenant refresh disables Advanced save while a newer head loads', await page.locator('[data-click="saveOntology"]').isDisabled());
    await releaseFreshLoad(); await page.waitForTimeout(300);
    ok('same-tenant newer revision leaves an unsaved draft visible but unsaveable', /stale-on-refresh/.test(await page.inputValue('#ontology-yaml-input'))
      && await page.locator('[data-click="saveOntology"]').isDisabled());
    await page.unroute('**/api/v1/ontology', holdFreshLoad);
    const failSameTenantReload = route => route.fulfill({status: 503, contentType: 'application/json', body: JSON.stringify({error: 'reload unavailable'})});
    await page.route('**/api/v1/ontology', failSameTenantReload);
    await tryClick('button[data-panel="ontology"]');
    await page.waitForFunction(() => /reload unavailable/.test(document.querySelector('#ontology-status')?.innerText || ''), null, {timeout: 5000});
    ok('failed same-tenant reload clears old ontology details and actions', (await page.innerText('#ontology-classes')).trim() === ''
      && (await page.innerText('#ontology-mappings')).trim() === ''
      && await page.locator('[data-click="saveOntology"]').isDisabled()
      && await page.locator('#ontology-edit-publish').isDisabled());
    await page.unroute('**/api/v1/ontology', failSameTenantReload);
    page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.accept().catch(() => {}); });
    await page.selectOption('#ontology-tenant', 'acme'); await page.waitForTimeout(400);
    await page.selectOption('#ontology-tenant', ''); await page.waitForTimeout(400);
    page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.dismiss().catch(() => {}); });
    // an ontology is written only by publication: a direct write of one is refused
    const direct = await rem({ type_name: 'Ontology', tenant: 'evil', properties: { namespace: 'evil-ns', version: '1', classes: [{ name: 'X' }], origin: HOSTILE } });
    ok('an ontology written directly is refused', /ONT-GOV-009/.test(JSON.stringify(direct)), JSON.stringify(direct));
    // what a saved ontology holds is stored text: never markup
    const evil = await fetch(BASE + '/api/v1/ontology', { method: 'POST', headers: H, body: JSON.stringify({ tenant: 'evil', definition: { namespace: 'evil-ns', version: '1', classes: [{ name: 'X', description: HOSTILE }], relationships: [], mappings: [] } }) });
    ok('a hostile description saves', evil.status === 200, evil.status);
    await page.evaluate(() => { const s = document.getElementById('ontology-tenant'); s.add(new Option('evil', 'evil')); });
    await page.selectOption('#ontology-tenant', 'evil'); await page.waitForTimeout(700);
    ok('a hostile stored description renders as text', /<img src=x onerror/.test(await page.innerText('#ontology-classes')) && await page.evaluate(() => document.querySelectorAll('#panel-ontology img, #panel-ontology [onerror]').length === 0 && !window.__pwned), await page.innerText('#ontology-classes'));
    await page.selectOption('#ontology-tenant', ''); await page.waitForTimeout(700);

    // ---- Data Sources: discover, preview, merge, publish, import, query ------
    const runMode = async (name, mode) => {
      await page.locator('.source-mode[data-name="'+name+'"]').selectOption(mode);
      await tryClick('[data-click="runSourceMode"][data-name="'+name+'"]');
    };
    await tryClick('button[data-panel="sources"]');
    await page.waitForTimeout(700);
    const listText = await page.innerText('#sources-list').catch(() => '');
    ok('Data Sources lists the configured sources', /crm/.test(listText) && /shop/.test(listText) && /weird/.test(listText), listText.slice(0, 200));
    let releaseOldSourceList, oldSourceListStarted, sourceListCalls = 0;
    const oldSourceListRequest = new Promise(resolve => { oldSourceListStarted = resolve; });
    const outOfOrderSourceList = route => {
      sourceListCalls++;
      if (sourceListCalls === 1) {
        releaseOldSourceList = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: [{name: 'OLD_ONLY', kind: 'sqlite', last: null}]})});
        oldSourceListStarted(); return;
      }
      return route.continue();
    };
    await page.route(/\/api\/v1\/sources$/, outOfOrderSourceList);
    await page.click('button[data-panel="sources"]');
    await Promise.race([oldSourceListRequest, sleep(5000).then(() => { throw new Error('old source list did not start'); })]);
    await page.click('button[data-panel="sources"]');
    await page.waitForSelector('.src-pick[data-name="crm"]');
    await releaseOldSourceList(); await page.waitForTimeout(200);
    ok('late same-tenant source list cannot overwrite newer cards', await page.locator('.src-pick[data-name="OLD_ONLY"]').count() === 0);
    await page.unroute(/\/api\/v1\/sources$/, outOfOrderSourceList);
    await page.click('button[data-panel="sources"]'); await page.waitForSelector('.src-pick[data-name="crm"]');
    const sourceMode = page.locator('.source-mode[data-name="crm"]');
    ok('Discovery Center names schema, bounded sample and import as distinct choices', await sourceMode.count() === 1
      && JSON.stringify(await sourceMode.locator('option').evaluateAll(options => options.map(o => o.value))) === '["schema","sample","ingest"]');
    let releaseHiddenDiscovery, hiddenDiscoveryStarted;
    const hiddenDiscoveryRequest = new Promise(resolve => { hiddenDiscoveryStarted = resolve; });
    const holdHiddenDiscovery = route => {
      releaseHiddenDiscovery = () => route.continue(); hiddenDiscoveryStarted();
    };
    await page.route('**/api/v1/sources/discover', holdHiddenDiscovery);
    await runMode('crm', 'schema');
    await Promise.race([hiddenDiscoveryRequest, sleep(5000).then(() => { throw new Error('hidden-panel discovery did not start'); })]);
    await page.click('button[data-panel="ontology"]');
    await page.selectOption('#tenant-context', 't1');
    await releaseHiddenDiscovery(); await page.waitForTimeout(200);
    ok('header tenant change invalidates a hidden Sources request', await page.inputValue('#sources-tenant') === 't1'
      && (await page.innerText('#sources-result')).trim() === '');
    await page.unroute('**/api/v1/sources/discover', holdHiddenDiscovery);
    await page.selectOption('#tenant-context', '');
    await page.click('button[data-panel="sources"]'); await page.waitForSelector('.src-pick[data-name="crm"]');
    if (await sourceMode.count()) {
      let releaseOldDiscovery, oldDiscoveryStarted;
      const oldDiscoveryRequest = new Promise(resolve => { oldDiscoveryStarted = resolve; });
      const outOfOrderDiscovery = route => {
        if (route.request().postDataJSON().source === 'crm') {
          releaseOldDiscovery = () => route.continue(); oldDiscoveryStarted(); return;
        }
        return route.continue();
      };
      await page.route('**/api/v1/sources/discover', outOfOrderDiscovery);
      await runMode('crm', 'schema');
      await Promise.race([oldDiscoveryRequest, sleep(5000).then(() => { throw new Error('old discovery did not start'); })]);
      await runMode('shop', 'schema');
      await page.waitForFunction(() => /shop:/.test(document.querySelector('#sources-result')?.innerText || ''), null, {timeout: 5000});
      await releaseOldDiscovery(); await page.waitForTimeout(200);
      ok('late schema action cannot overwrite the newer source result', /shop:/.test(await page.innerText('#sources-result')));
      await page.unroute('**/api/v1/sources/discover', outOfOrderDiscovery);
      let releaseHeldDiscover, heldDiscoverStarted, sourceListRefreshes = 0, secondSourceList;
      const heldDiscoverRequest = new Promise(resolve => { heldDiscoverStarted = resolve; });
      const secondSourceListRequest = new Promise(resolve => { secondSourceList = resolve; });
      const holdDiscoverForReload = route => { releaseHeldDiscover = () => route.continue(); heldDiscoverStarted(); };
      const countSourceListRefresh = route => { sourceListRefreshes++; if (sourceListRefreshes === 2) secondSourceList(); return route.continue(); };
      await page.route('**/api/v1/sources/discover', holdDiscoverForReload);
      await page.route(/\/api\/v1\/sources$/, countSourceListRefresh);
      await runMode('crm', 'schema');
      await Promise.race([heldDiscoverRequest, sleep(5000).then(() => { throw new Error('held discovery did not start'); })]);
      await page.dispatchEvent('#sources-tenant', 'change');
      await page.waitForSelector('.src-pick[data-name="crm"]');
      await releaseHeldDiscover();
      await Promise.race([secondSourceListRequest, sleep(5000).then(() => { throw new Error('committed discovery did not refresh sources'); })]);
      await page.waitForFunction(() => /Schema discovery finished for crm/.test(document.querySelector('#toasts')?.innerText || ''));
      ok('held discovery acknowledges its origin and refreshes the list after reload', sourceListRefreshes >= 2
        && (await page.innerText('#sources-result')).trim() === '');
      await page.unroute(/\/api\/v1\/sources$/, countSourceListRefresh);
      await page.unroute('**/api/v1/sources/discover', holdDiscoverForReload);
      await runMode('crm', 'schema');
      ok('schema choice reads only the schema', /2 containers/.test(await page.innerText('#sources-result')) && !/rows read/.test(await page.innerText('#sources-result')));
      await screenshot('pr16-source-discovery', '#panel-sources');
      await runMode('crm', 'sample');
      ok('sample choice reports the rows read', /rows read/.test(await page.innerText('#sources-result')));
      await runMode('crm', 'ingest');
      ok('ingest choice requires checked tables', /Check at least one table/.test(await page.innerText('#sources-msg')));
    }
    await runMode('empty', 'schema');
    ok('an empty configured source explains that nothing can be imported yet', /no tables to import/i.test(await page.innerText('#sources-list')));
    await runMode('crm', 'schema');
    ok('Discover reports the container count', /2 containers/.test(await page.innerText('#sources-result').catch(() => '')), await page.innerText('#sources-result').catch(() => 'no panel'));
    await runMode('shop', 'schema');
    await runMode('weird', 'schema');
    await tryClick('.source-card [data-click="showSourceSchemaHistory"][data-name="customers"]');
    ok('schema history lists the recorded table revision', /Schema history: customers/.test(await page.innerText('#sources-schema-history').catch(() => ''))
      && /Revision/.test(await page.innerText('#sources-schema-history').catch(() => '')));
    await tryClick('#sources-schema-history [data-click="viewSourceSchemaVersion"]');
    ok('schema history reads one exact revision with its fields', /"id"/.test(await page.innerText('#sources-schema-version').catch(() => '')));
    const schemaCatalogRoute = route => {
      const after = route.request().postDataJSON().after;
      const data = after
        ? {tables: [{name: 'table_104', koid: 'b'.repeat(32), deleted: false}], next_after: null}
        : {tables: [{name: 'removed_customers', koid: 'a'.repeat(32), deleted: true}], next_after: 'a'.repeat(32)};
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data})});
    };
    await page.route('**/api/v1/sources/schema-tables', schemaCatalogRoute);
    await page.click('.source-card [data-click="listSourceSchemaTables"][data-source="crm"]');
    await page.waitForSelector('#sources-schema-history [data-click="sourceSchemaTablesPage"]');
    ok('recorded table catalog exposes a dropped table independently of import choices', /removed_customers/.test(await page.innerText('#sources-schema-history'))
      && /Dropped/.test(await page.innerText('#sources-schema-history')));
    await page.click('#sources-schema-history [data-click="sourceSchemaTablesPage"]');
    await page.waitForFunction(() => /table_104/.test(document.querySelector('#sources-schema-history')?.innerText || ''));
    ok('recorded table catalog pages beyond the live import choices', /table_104/.test(await page.innerText('#sources-schema-history')));
    await page.unroute('**/api/v1/sources/schema-tables', schemaCatalogRoute);
    let releaseHeldImport, heldImportStarted;
    const heldImportRequest = new Promise(resolve => { heldImportStarted = resolve; });
    const holdImportForReload = route => { releaseHeldImport = () => route.continue(); heldImportStarted(); };
    await page.route('**/api/v1/sources/import', holdImportForReload);
    await page.check('.imp-pick[data-source="crm"][data-name="customers"]');
    await runMode('crm', 'ingest');
    await Promise.race([heldImportRequest, sleep(5000).then(() => { throw new Error('held import did not start'); })]);
    await page.dispatchEvent('#sources-tenant', 'change');
    await page.waitForSelector('.src-pick[data-name="crm"]');
    await releaseHeldImport();
    await page.waitForFunction(() => /Import finished for crm/.test(document.querySelector('#toasts')?.innerText || ''));
    ok('held import acknowledges its original source after a list reload', (await page.innerText('#sources-result')).trim() === '');
    await page.unroute('**/api/v1/sources/import', holdImportForReload);
    await page.check('.src-pick[data-name="crm"]');
    await page.click('[data-click="previewSourceOntology"]');
    await page.waitForSelector('#sources-preview [data-click="applySourceOntology"]', {timeout: 20000});
    const emptySourceList = route => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: []})});
    const retainedCatalog = route => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {
      tables: [{name: 'removed_customers', koid: 'a'.repeat(32), deleted: true}], next_after: null
    }})});
    await page.route('**/api/v1/sources', emptySourceList);
    await page.route('**/api/v1/sources/schema-tables', retainedCatalog);
    await page.dispatchEvent('#sources-tenant', 'change');
    await page.waitForFunction(() => /No sources configured/.test(document.querySelector('#sources-list')?.innerText || ''));
    ok('removed source has no active card', await page.locator('.source-card').count() === 0);
    ok('source list reload clears the prior action result', (await page.innerText('#sources-result')).trim() === '');
    ok('removed source reload clears the prior preview and Publish action',
      (await page.innerText('#sources-preview')).trim() === ''
      && await page.locator('#sources-preview [data-click="applySourceOntology"]').count() === 0);
    ok('recorded history has an independent source lookup', await page.locator('#sources-history-source').count() === 1);
    if (await page.locator('#sources-history-source').count()) {
      await page.fill('#sources-history-source', 'crm');
      await page.click('[data-click="lookupSourceSchemaTables"]');
      await page.waitForFunction(() => /removed_customers/.test(document.querySelector('#sources-schema-history')?.innerText || ''));
      ok('recorded schema history remains reachable after source removal', /Dropped/.test(await page.innerText('#sources-schema-history')));
      await screenshot('pr16-retained-source-history', '#panel-sources');
      await page.click('[data-click="lookupSourceSchemaTables"][data-legacy="true"]');
      await page.waitForFunction(() => /Legacy unverified history/.test(document.querySelector('#sources-schema-history')?.innerText || ''));
      ok('legacy history remains reachable after source removal', /removed_customers/.test(await page.innerText('#sources-schema-history')));
      await page.unroute('**/api/v1/sources/schema-tables', retainedCatalog);
      let releaseHeldCatalog, heldCatalogStarted;
      const heldCatalog = new Promise(resolve => { heldCatalogStarted = resolve; });
      const heldCatalogRoute = route => {
        heldCatalogStarted();
        releaseHeldCatalog = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {
          tables: [{name: 'removed_customers', koid: 'a'.repeat(32), deleted: true}], next_after: null
        }})});
      };
      await page.route('**/api/v1/sources/schema-tables', heldCatalogRoute);
      await page.click('[data-click="lookupSourceSchemaTables"]');
      await Promise.race([heldCatalog, sleep(5000).then(() => { throw new Error('history lookup did not start'); })]);
      await page.fill('#sources-history-source', 'another_source');
      await releaseHeldCatalog();
      await page.waitForTimeout(100);
      ok('editing the source name clears and invalidates held history', await page.locator('#sources-schema-history:visible').count() === 0);
      await page.unroute('**/api/v1/sources/schema-tables', heldCatalogRoute);
    }
    await page.unroute('**/api/v1/sources/schema-tables', retainedCatalog);
    await page.unroute('**/api/v1/sources', emptySourceList);
    await page.dispatchEvent('#sources-tenant', 'change');
    const legacyCatalogRequests = [];
    const legacyCatalogRoute = route => {
      const body = route.request().postDataJSON();
      legacyCatalogRequests.push(body);
      const data = body.after
        ? {tables: [{name: 'old_customers', koid: 'c'.repeat(32), deleted: true, provenance: 'legacy_unverified'}], next_after: null, provenance: 'legacy_unverified'}
        : {tables: [], next_after: 'a'.repeat(32), provenance: 'legacy_unverified'};
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data})});
    };
    const legacyHistoryRequests = [];
    const legacyHistoryRoute = route => {
      const body = route.request().postDataJSON();
      legacyHistoryRequests.push(body);
      const data = body.at
        ? {object: {version: 1, properties: {container: {name: 'old_customers'}}}, provenance: 'legacy_unverified'}
        : {versions: [{version: 1, commit_ts: '655360000', hash: 'unverified'}], next_before: null, provenance: 'legacy_unverified'};
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data})});
    };
    await page.route('**/api/v1/sources/schema-tables', legacyCatalogRoute);
    await page.route('**/api/v1/sources/schema-history', legacyHistoryRoute);
    await page.click('.source-card [data-click="listSourceSchemaTables"][data-source="crm"][data-legacy="true"]');
    await page.waitForSelector('#sources-schema-history [data-click="sourceSchemaTablesPage"]');
    await page.click('#sources-schema-history [data-click="sourceSchemaTablesPage"]');
    await page.waitForFunction(() => /old_customers/.test(document.querySelector('#sources-schema-history')?.innerText || ''));
    ok('legacy archive pages past unrelated entries and labels unverified records',
      legacyCatalogRequests.length === 2 && legacyCatalogRequests.every(body => body.legacy === true)
      && /Read-only records/.test(await page.innerText('#sources-schema-history'))
      && /Dropped/.test(await page.innerText('#sources-schema-history')));
    await page.click('#sources-schema-history [data-click="showSourceSchemaHistory"]');
    await page.waitForSelector('#sources-schema-history [data-click="viewSourceSchemaVersion"]');
    await page.click('#sources-schema-history [data-click="viewSourceSchemaVersion"]');
    await page.waitForFunction(() => /legacy unverified/.test(document.querySelector('#sources-schema-version')?.innerText || ''));
    ok('legacy history and exact revision stay read-only and carry the unverified flag',
      legacyHistoryRequests.length === 2 && legacyHistoryRequests.every(body => body.legacy === true)
      && /old_customers/.test(await page.innerText('#sources-schema-version')));
    while (await page.locator('#toasts [data-click="dismissToast"]').count()) {
      await page.locator('#toasts [data-click="dismissToast"]').first().click();
    }
    await screenshot('pr16-legacy-unverified', '#sources-schema-history');
    await page.unroute('**/api/v1/sources/schema-tables', legacyCatalogRoute);
    await page.unroute('**/api/v1/sources/schema-history', legacyHistoryRoute);
    // Same table, different selections: slow responses must not replace the
    // page or exact revision the reviewer chose most recently.
    let releaseOlderHistory, olderHistoryStarted;
    const olderHistoryRequest = new Promise(resolve => { olderHistoryStarted = resolve; });
    let releaseFirstRevision, firstRevisionStarted;
    const firstRevisionRequest = new Promise(resolve => { firstRevisionStarted = resolve; });
    const schemaRaceRoute = route => {
      const body = route.request().postDataJSON();
      if (body.before === 'older-marker') {
        releaseOlderHistory = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {versions: [{version: 9, commit_ts: '655360000', hash: 'older'}], next_before: null}})});
        olderHistoryStarted(); return;
      }
      if (body.at === '655360001') {
        releaseFirstRevision = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {object: {version: 10, properties: {container: {name: 'first'}}}}})});
        firstRevisionStarted(); return;
      }
      if (body.at === '655360002') return route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {object: {version: 11, properties: {container: {name: 'second'}}}}})});
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {versions: [
        {version: 11, commit_ts: '655360002', hash: 'latest'}, {version: 10, commit_ts: '655360001', hash: 'first'},
      ], next_before: 'older-marker'}})});
    };
    await page.route('**/api/v1/sources/schema-history', schemaRaceRoute);
    await page.click('.source-card [data-click="showSourceSchemaHistory"][data-name="customers"]');
    await page.waitForSelector('#sources-schema-history [data-click="sourceSchemaHistoryPage"]');
    await page.click('#sources-schema-history [data-click="sourceSchemaHistoryPage"]');
    await Promise.race([olderHistoryRequest, sleep(5000).then(() => { throw new Error('older history request did not start'); })]);
    await page.click('.source-card [data-click="showSourceSchemaHistory"][data-name="customers"]');
    await page.waitForSelector('#sources-schema-history [data-at="655360001"]');
    await releaseOlderHistory(); await page.waitForTimeout(200);
    ok('delayed older history cannot overwrite the selected latest page', /Revision 11|>11</.test(await page.innerHTML('#sources-schema-history'))
      && await page.locator('#sources-schema-history [data-at="655360001"]').count() === 1);
    await page.click('.source-card [data-click="showSourceSchemaHistory"][data-name="customers"]');
    await page.waitForSelector('#sources-schema-history [data-at="655360001"]');
    await page.click('#sources-schema-history [data-at="655360001"]');
    await Promise.race([firstRevisionRequest, sleep(5000).then(() => { throw new Error('first revision request did not start'); })]);
    await page.click('#sources-schema-history [data-at="655360002"]');
    await page.waitForFunction(() => /Revision 11/.test(document.querySelector('#sources-schema-version')?.innerText || ''));
    await releaseFirstRevision(); await page.waitForTimeout(200);
    ok('delayed first revision cannot overwrite the selected second revision', /Revision 11/.test(await page.innerText('#sources-schema-version')));
    await page.unroute('**/api/v1/sources/schema-history', schemaRaceRoute);
    let releaseCrossTenantRecord, crossTenantRecordStarted;
    const crossTenantRecordRequest = new Promise(resolve => { crossTenantRecordStarted = resolve; });
    const heldRecordRun = 'e'.repeat(32);
    const holdCrossTenantRecord = route => {
      releaseCrossTenantRecord = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {run: heldRecordRun, proposals: 1}})});
      crossTenantRecordStarted();
    };
    await page.locator('.src-pick[data-name="crm"]').check();
    await page.route('**/api/v1/sources/proposals', holdCrossTenantRecord);
    await page.click('[data-click="recordSourceProposals"]');
    await Promise.race([crossTenantRecordRequest, sleep(5000).then(() => { throw new Error('cross-tenant record request did not start'); })]);
    await page.click('button[data-panel="ontology"]');
    await page.evaluate(() => {
      for (const id of ['tenant-context', 'sources-tenant']) {
        const s = document.getElementById(id);
        if (![...s.options].some(o => o.value === 'acme')) s.add(new Option('acme', 'acme'));
      }
    });
    await page.selectOption('#tenant-context', 'acme');
    await releaseCrossTenantRecord(); await page.waitForTimeout(200);
    ok('recording response cannot attach an old-tenant run after a hidden Sources scope change', await page.inputValue('#ontology-review-run') !== heldRecordRun
      && await page.locator('#sources-msg [data-click="openRecordedReview"]').count() === 0);
    await page.unroute('**/api/v1/sources/proposals', holdCrossTenantRecord);
    await page.selectOption('#tenant-context', '');
    await page.click('button[data-panel="sources"]'); await page.waitForTimeout(300);
    await page.locator('.src-pick[data-name="crm"]').check();
    let releaseFirstRecord, firstRecordStarted, recordCalls = 0;
    const firstRecordRequest = new Promise(resolve => { firstRecordStarted = resolve; });
    const newestRun = 'a'.repeat(32), olderRun = 'f'.repeat(32);
    const outOfOrderRecord = route => {
      recordCalls++;
      if (recordCalls === 1) {
        releaseFirstRecord = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {run: olderRun, proposals: 1}})});
        firstRecordStarted(); return;
      }
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {run: newestRun, proposals: 2}})});
    };
    await page.route('**/api/v1/sources/proposals', outOfOrderRecord);
    await page.click('[data-click="recordSourceProposals"]');
    await Promise.race([firstRecordRequest, sleep(5000).then(() => { throw new Error('first record request did not start'); })]);
    await page.locator('.src-pick[data-name="shop"]').check();
    await page.click('[data-click="recordSourceProposals"]');
    await page.waitForFunction(run => document.querySelector('#ontology-review-run')?.value === run, newestRun);
    await releaseFirstRecord(); await page.waitForTimeout(200);
    ok('late same-tenant recording cannot replace the newer run', await page.inputValue('#ontology-review-run') === newestRun);
    ok('late recorded run remains acknowledged with its origin', /Recorded.*run/.test(await page.innerText('#toasts')) && (await page.innerText('#toasts')).includes(olderRun));
    await page.unroute('**/api/v1/sources/proposals', outOfOrderRecord);
    await tryClick('[data-click="recordSourceProposals"]');
    const recordedRun = await page.locator('#ontology-review-run').inputValue({timeout: 1000}).catch(() => '');
    ok('Discovery Center records proposals and opens a reviewable run', /^[0-9a-f]{32,64}$/.test(recordedRun), recordedRun);
    await tryClick('#sources-msg [data-click="openRecordedReview"]');
    ok('recording proposals opens their review with keyboard focus', await page.locator('#panel-ontology').evaluate(el => el.classList.contains('active'))
      && await page.evaluate(() => document.activeElement?.id === 'ontology-review-list'));
    ok('review workbench pages the run instead of loading every proposal', await page.locator('#ontology-review-list [data-click="viewReviewProposal"]').count() > 0);
    await tryClick('#ontology-review-list [data-click="viewReviewProposal"]');
    const reviewText = await page.innerText('#ontology-review-detail', {timeout: 1000}).catch(() => '');
    ok('review workbench shows the candidate and evidence with versions', /Candidate/.test(reviewText) && /Evidence/.test(reviewText) && /revision/.test(reviewText), reviewText.slice(0, 400));
    await screenshot('pr16-review-run', '#ontology-review-list');
    await screenshot('pr16-evidence-review', '#ontology-review-detail');
    await tryClick('#ontology-review-detail [data-click="decideReviewProposal"][data-kind="approve"]');
    await page.waitForFunction(() => /approved/.test(document.querySelector('#ontology-review-detail')?.innerText || ''), null, {timeout: 4000}).catch(() => {});
    const decidedText = await page.innerText('#ontology-review-detail', {timeout: 1000}).catch(() => '');
    const decidedStatus = await page.innerText('#ontology-review-status', {timeout: 1000}).catch(() => '');
    ok('a version-pinned review decision reports the approved state', /approved/.test(decidedText), decidedStatus+' '+decidedText.slice(0, 250));
    await page.waitForFunction(() => /approved/.test(document.querySelector('#ontology-review-list')?.innerText || ''), null, {timeout: 4000}).catch(() => {});
    ok('a committed decision refreshes its run row', /approved/.test(await page.innerText('#ontology-review-list')));
    const inspectedKoid = await page.locator('#ontology-review-list [data-click="viewReviewProposal"]').first().getAttribute('data-koid');
    const partialEvidence = Array.from({length: 20}, (_, i) => ({koid: i.toString(16).padStart(32, '0'), version: 1, properties: {subject: 'evidence '+i}}));
    const partialReviewRoute = route => {
      const body = route.request().postDataJSON();
      if (body.proposal !== inspectedKoid) return route.continue();
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {
        run: recordedRun, proposal: {koid: inspectedKoid, version: 1, properties: {candidate_definition: {name: 'Customer'}}},
        state: 'pending', evidence_total: 21,
        evidence: body.offset === 20 ? [{koid: 'f'.repeat(32), version: 1, properties: {subject: 'last evidence'}}] : partialEvidence,
        next_offset: body.offset === 20 ? null : 20,
      }})});
    };
    await page.route('**/api/v1/ontology/review-run', partialReviewRoute);
    await tryClick('#ontology-review-list [data-click="viewReviewProposal"]');
    ok('all decisions require every evidence page', await page.locator('#ontology-review-detail [data-kind="approve"]').isDisabled()
      && await page.locator('#ontology-review-detail [data-kind="reject"]').isDisabled()
      && await page.locator('#ontology-review-detail [data-kind="request_review"]').isDisabled());
    await page.fill('#review-rationale', 'Reviewed against the full evidence set');
    await tryClick('#ontology-review-detail [data-click="loadReviewEvidence"]');
    ok('loading the last evidence page keeps the typed review reason', await page.inputValue('#review-rationale') === 'Reviewed against the full evidence set'
      && await page.locator('#ontology-review-detail [data-kind="approve"]').isEnabled());
    await page.unroute('**/api/v1/ontology/review-run', partialReviewRoute);
    let releaseRunPage, runPageStarted;
    const runPageRequest = new Promise(resolve => { runPageStarted = resolve; });
    const pagedRunRoute = route => {
      const body = route.request().postDataJSON();
      if (body.proposal) return route.continue();
      if (body.offset === 20) {
        releaseRunPage = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {total: 21, proposals: [], next_offset: null}})});
        runPageStarted(); return;
      }
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {total: 21, proposals: [{koid: inspectedKoid, kind: 'Class', state: 'pending', score: 0.9, evidence_total: 1, current_run: recordedRun}], next_offset: 20}})});
    };
    await page.route('**/api/v1/ontology/review-run', pagedRunRoute);
    await page.click('[data-click="loadReviewRun"]');
    await page.waitForSelector('#ontology-review-list [data-click="reviewRunPage"]');
    await page.click('#ontology-review-list [data-click="reviewRunPage"]');
    await Promise.race([runPageRequest, sleep(5000).then(() => { throw new Error('next run page did not start'); })]);
    ok('changing pages in one run clears the old proposal decisions immediately', await page.locator('#ontology-review-detail [data-click="decideReviewProposal"]').count() === 0);
    await releaseRunPage(); await page.unroute('**/api/v1/ontology/review-run', pagedRunRoute);
    await page.click('[data-click="loadReviewRun"]');
    await page.waitForSelector('#ontology-review-list [data-click="viewReviewProposal"]');
    await page.click('#ontology-review-list [data-click="viewReviewProposal"]');
    await page.waitForSelector('#ontology-review-detail [data-click="decideReviewProposal"]');
    let releaseDecisionRefresh, decisionRefreshStarted;
    const decisionRefreshRequest = new Promise(resolve => { decisionRefreshStarted = resolve; });
    const stubDecision = route => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {state: 'approved'}})});
    const holdDecisionRefresh = route => {
      if (!route.request().postDataJSON().proposal) return route.continue();
      releaseDecisionRefresh = () => route.continue(); decisionRefreshStarted();
    };
    await page.route('**/api/v1/ontology/review', stubDecision);
    await page.route('**/api/v1/ontology/review-run', holdDecisionRefresh);
    await page.click('#ontology-review-detail [data-kind="approve"]');
    await Promise.race([decisionRefreshRequest, sleep(5000).then(() => { throw new Error('decision refresh did not start'); })]);
    await page.fill('#ontology-review-run', 'd'.repeat(32));
    await releaseDecisionRefresh(); await page.waitForTimeout(200);
    ok('late decision refresh cannot report success under another run', !/Decision recorded/.test(await page.innerText('#ontology-review-status')));
    ok('a decision committed before a run change retains an origin-labelled notice', /Decision.*recorded/.test(await page.innerText('#toasts')));
    await page.unroute('**/api/v1/ontology/review-run', holdDecisionRefresh);
    await page.unroute('**/api/v1/ontology/review', stubDecision);
    const otherProposal = 'e'.repeat(32);
    const sameRunRoute = route => {
      const body = route.request().postDataJSON();
      if (body.proposal) return route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {
        run: recordedRun, proposal: {koid: body.proposal, version: 1, properties: {kind: 'Class', candidate_definition: {name: body.proposal === otherProposal ? 'Orders' : 'Customer'}}},
        state: 'pending', evidence_total: 0, evidence: [], next_offset: null,
      }})});
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {total: 2, next_offset: null, proposals: [inspectedKoid, otherProposal].map(koid => ({
        koid, kind: 'Class', state: 'pending', score: 0.9, evidence_total: 0, current_run: recordedRun,
      }))}})});
    };
    let releaseSameRunPost, sameRunPostStarted;
    const sameRunPost = new Promise(resolve => { sameRunPostStarted = resolve; });
    const holdSameRunPost = route => { releaseSameRunPost = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {state: 'approved'}})}); sameRunPostStarted(); };
    await page.route('**/api/v1/ontology/review-run', sameRunRoute);
    await page.route('**/api/v1/ontology/review', holdSameRunPost);
    await page.click('[data-click="loadReviewRun"]');
    await page.waitForSelector('#ontology-review-list [data-click="viewReviewProposal"]');
    await page.click('#ontology-review-list [data-koid="'+inspectedKoid+'"]');
    await page.waitForSelector('#ontology-review-detail [data-kind="approve"]');
    await page.click('#ontology-review-detail [data-kind="approve"]');
    await Promise.race([sameRunPost, sleep(5000).then(() => { throw new Error('same-run decision did not start'); })]);
    await page.click('#ontology-review-list [data-koid="'+otherProposal+'"]');
    await page.waitForFunction(() => /Orders/.test(document.querySelector('#ontology-review-detail')?.innerText || ''));
    await releaseSameRunPost(); await page.waitForTimeout(200);
    ok('late decision cannot report success beside another proposal in the same run', /Orders/.test(await page.innerText('#ontology-review-detail'))
      && !/Decision recorded/.test(await page.innerText('#ontology-review-status')));
    ok('switching proposals after a committed decision clears the old run row',
      !/pending/.test(await page.innerText('#ontology-review-list')));
    ok('same-run decision retains an origin-labelled notice', (await page.innerText('#toasts')).includes(inspectedKoid));
    await page.unroute('**/api/v1/ontology/review', holdSameRunPost);
    let releaseSecondPost, secondPostStarted, releaseStaleList, staleListStarted;
    const secondPost = new Promise(resolve => { secondPostStarted = resolve; });
    const staleList = new Promise(resolve => { staleListStarted = resolve; });
    const holdSecondPost = route => { releaseSecondPost = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {state: 'approved'}})}); secondPostStarted(); };
    const holdStaleList = route => {
      releaseStaleList = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {total: 2, next_offset: null, proposals: [inspectedKoid, otherProposal].map(koid => ({
        koid, kind: 'Class', state: 'pending', score: 0.9, evidence_total: 0, current_run: recordedRun,
      }))}})}); staleListStarted();
    };
    await page.route('**/api/v1/ontology/review', holdSecondPost);
    await page.click('[data-click="loadReviewRun"]');
    await page.waitForSelector('#ontology-review-list [data-koid="'+inspectedKoid+'"]');
    await page.click('#ontology-review-list [data-koid="'+inspectedKoid+'"]');
    await page.waitForSelector('#ontology-review-detail [data-kind="approve"]');
    await page.click('#ontology-review-detail [data-kind="approve"]');
    await Promise.race([secondPost, sleep(5000).then(() => { throw new Error('second decision did not start'); })]);
    await page.route('**/api/v1/ontology/review-run', holdStaleList);
    await page.click('[data-click="loadReviewRun"]');
    await Promise.race([staleList, sleep(5000).then(() => { throw new Error('stale list did not start'); })]);
    await releaseSecondPost(); await page.waitForTimeout(100);
    await releaseStaleList(); await page.waitForTimeout(100);
    ok('a list requested before the committed decision cannot restore a pending row',
      !/pending/.test(await page.innerText('#ontology-review-list')));
    await page.unroute('**/api/v1/ontology/review-run', holdStaleList);
    await page.unroute('**/api/v1/ontology/review', holdSecondPost);
    await page.unroute('**/api/v1/ontology/review-run', sameRunRoute);
    await page.fill('#ontology-review-run', recordedRun);
    await page.click('[data-click="loadReviewRun"]');
    await page.waitForSelector('#ontology-review-list [data-click="viewReviewProposal"]');
    await page.click('#ontology-review-list [data-click="viewReviewProposal"]');
    await page.waitForSelector('#ontology-review-detail [data-click="decideReviewProposal"]');
    let releaseDetailOnPageChange, detailOnPageChangeStarted;
    const detailOnPageChange = new Promise(resolve => { detailOnPageChangeStarted = resolve; });
    const pageChangeReviewRoute = route => {
      const body = route.request().postDataJSON();
      if (body.proposal) {
        releaseDetailOnPageChange = () => route.continue();
        detailOnPageChangeStarted(); return;
      }
      const last = body.offset === 20;
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {
        total: 21, proposals: [{koid: inspectedKoid, kind: last ? 'PAGE_TWENTY' : 'PAGE_ZERO', state: 'approved', score: 0.9, evidence_total: 1, current_run: recordedRun}],
        next_offset: last ? null : 20,
      }})});
    };
    await page.route('**/api/v1/ontology/review', stubDecision);
    await page.route('**/api/v1/ontology/review-run', pageChangeReviewRoute);
    await page.click('#ontology-review-detail [data-kind="approve"]');
    await Promise.race([detailOnPageChange, sleep(5000).then(() => { throw new Error('decision detail refresh did not start'); })]);
    await page.click('[data-click="loadReviewRun"]');
    await page.waitForSelector('#ontology-review-list [data-click="reviewRunPage"]');
    await page.click('#ontology-review-list [data-click="reviewRunPage"]');
    await page.waitForFunction(() => /PAGE_TWENTY/.test(document.querySelector('#ontology-review-list')?.innerText || ''));
    await releaseDetailOnPageChange(); await page.waitForTimeout(200);
    ok('late decision detail refresh cannot replace a newly selected run page', /PAGE_TWENTY/.test(await page.innerText('#ontology-review-list')));
    await page.unroute('**/api/v1/ontology/review-run', pageChangeReviewRoute);
    await page.unroute('**/api/v1/ontology/review', stubDecision);
    await page.click('[data-click="loadReviewRun"]');
    await page.waitForSelector('#ontology-review-list [data-click="viewReviewProposal"]');
    await page.click('#ontology-review-list [data-click="viewReviewProposal"]');
    await page.waitForSelector('#ontology-review-detail [data-click="decideReviewProposal"]');
    // Recording a new run updates the run input programmatically. The old
    // proposal must disappear before the new run is opened or loaded.
    await tryClick('button[data-panel="sources"]');
    await page.locator('.src-pick[data-name="crm"]').check();
    const newRun = 'c'.repeat(32);
    const stubNewRun = route => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {run: newRun, proposals: 1}})});
    await page.route('**/api/v1/sources/proposals', stubNewRun);
    await page.click('[data-click="recordSourceProposals"]');
    await page.waitForSelector('#sources-msg [data-click="openRecordedReview"]');
    ok('recording another run clears prior actionable proposal immediately', !(await page.innerText('#ontology-review-detail').catch(() => '')).trim());
    let releaseNewRun, newRunStarted;
    const newRunRequest = new Promise(resolve => { newRunStarted = resolve; });
    const holdNewRun = route => {
      if (route.request().postDataJSON().run !== newRun) return route.continue();
      releaseNewRun = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {total: 0, proposals: [], next_offset: null}})});
      newRunStarted();
    };
    await page.route('**/api/v1/ontology/review-run', holdNewRun);
    await page.click('#sources-msg [data-click="openRecordedReview"]');
    await Promise.race([newRunRequest, sleep(5000).then(() => { throw new Error('new run load did not start'); })]);
    ok('new run load has no old decision controls while pending', await page.locator('#ontology-review-detail [data-click="decideReviewProposal"]').count() === 0);
    await releaseNewRun(); await page.waitForTimeout(100);
    await page.unroute('**/api/v1/ontology/review-run', holdNewRun);
    await page.unroute('**/api/v1/sources/proposals', stubNewRun);
    let releaseOldRun, oldRunStarted;
    const oldRunRequest = new Promise(resolve => { oldRunStarted = resolve; });
    const holdOldRun = route => { releaseOldRun = () => route.continue(); oldRunStarted(); };
    await page.route('**/api/v1/ontology/review-run', holdOldRun);
    await tryClick('[data-click="loadReviewRun"]');
    await Promise.race([oldRunRequest, sleep(5000).then(() => { throw new Error('old run load did not start'); })]);
    await page.fill('#ontology-review-run', 'b'.repeat(32));
    ok('editing a run ID immediately clears prior decision controls', !(await page.innerText('#ontology-review-detail').catch(() => '')).trim());
    await releaseOldRun(); await page.waitForTimeout(200);
    ok('a delayed old-run page cannot appear under a newly typed run ID', !(await page.innerText('#ontology-review-list').catch(() => '')).trim());
    await page.unroute('**/api/v1/ontology/review-run', holdOldRun);
    await page.fill('#ontology-review-run', '00000000000000000000000000000000');
    await tryClick('[data-click="loadReviewRun"]');
    ok('loading another run clears the prior proposal even if loading fails', !(await page.innerText('#ontology-review-detail').catch(() => '')).trim());
    await page.fill('#ontology-review-run', recordedRun);
    await tryClick('[data-click="loadReviewRun"]');
    await page.waitForSelector('#ontology-review-list [data-click="viewReviewProposal"]');
    await page.click('#ontology-review-list [data-click="viewReviewProposal"]');
    await page.waitForSelector('#ontology-review-detail [data-click="decideReviewProposal"]');
    let releaseHiddenReview, hiddenReviewStarted;
    const hiddenReviewRequest = new Promise(resolve => { hiddenReviewStarted = resolve; });
    const holdHiddenReview = route => { releaseHiddenReview = () => route.continue(); hiddenReviewStarted(); };
    await page.route('**/api/v1/ontology/review-run', holdHiddenReview);
    await page.click('[data-click="loadReviewRun"]');
    await Promise.race([hiddenReviewRequest, sleep(5000).then(() => { throw new Error('hidden review request did not start'); })]);
    await page.click('button[data-panel="sources"]');
    await page.selectOption('#tenant-context', 't1');
    await releaseHiddenReview(); await page.waitForTimeout(200);
    ok('header tenant change invalidates a hidden review request', await page.inputValue('#ontology-tenant') === 't1'
      && (await page.innerText('#ontology-review-list')).trim() === ''
      && await page.locator('#ontology-review-detail [data-click="decideReviewProposal"]').count() === 0);
    await page.unroute('**/api/v1/ontology/review-run', holdHiddenReview);
    await page.selectOption('#tenant-context', '');
    await page.click('button[data-panel="ontology"]');
    await page.fill('#ontology-review-run', recordedRun);
    await page.click('[data-click="loadReviewRun"]');
    await page.waitForSelector('#ontology-review-list [data-click="viewReviewProposal"]');
    await page.click('#ontology-review-list [data-click="viewReviewProposal"]');
    await page.waitForSelector('#ontology-review-detail [data-click="decideReviewProposal"]');
    const failReviewContextReload = route => route.fulfill({status: 503, contentType: 'application/json', body: JSON.stringify({error: 'review context unavailable'})});
    await page.route('**/api/v1/ontology', failReviewContextReload);
    await page.click('button[data-panel="ontology"]');
    await page.waitForFunction(() => /review context unavailable/.test(document.querySelector('#ontology-status')?.innerText || ''), null, {timeout: 5000});
    ok('failed same-tenant reload removes prior proposal decision controls', await page.locator('#ontology-review-detail [data-click="decideReviewProposal"]').count() === 0
      && (await page.innerText('#ontology-review-list')).trim() === '');
    await page.unroute('**/api/v1/ontology', failReviewContextReload);
    await tryClick('button[data-panel="sources"]');
    ok('the Data Sources intro explains Profile', /Profile<\/b> also reads a bounded sample/.test(await page.innerHTML('#panel-sources').catch(() => '')), 'intro');
    await runMode('weird', 'schema');
    ok('a one-table discovery says "1 container"', /weird: 1 container, /.test(await page.innerText('#sources-result').catch(() => '')), await page.innerText('#sources-result').catch(() => 'no panel'));
    // ---- profiles: what was read, and unknown never shown as a number ----
    await runMode('crm', 'sample');
    await page.waitForTimeout(1500);
    const prof = await page.innerText('#sources-result').catch(() => '');
    ok('a profile shows the method and the rows it read', /method key_order/.test(prof) && /1 rows read/.test(prof) && /tables profiled/.test(prof), prof.slice(0, 400));
    ok('a statistic that was not measured reads unknown, with its reason', /unknown \(private\)/.test(prof), prof.slice(0, 400));
    ok('a profile shows each column\'s type and personal-data candidates', /type \(candidate\)/.test(prof) && /personal data \(candidate\)/.test(prof) && /email 1\/1/.test(prof) && /email \(values\)/.test(prof), prof.slice(0, 600));
    // candidates from a newer server, with hostile names: shown as text (the profiles reply is stubbed)
    const hostileCand = { source: 'crm', profiles: { [HOSTILE]: { profile: { method: 'key_order', rows_read: 1, pii: { [HOSTILE]: [{ class: HOSTILE.replace('__pwned', '__pwned3'), basis: 'name' }] }, unprofiled: { [HOSTILE]: 'excluded' } },
      fields: { c: { samples: 1, unknown: {}, semantic_types: [{ type: HOSTILE.replace('__pwned', '__pwned3'), matched: 1, of: 1, detector: 'x', version: '1' }], pii: [{ class: HOSTILE.replace('__pwned', '__pwned3'), basis: 'values' }] } } } } };
    await page.route('**/api/v1/sources/profiles', r => r.fulfill({ contentType: 'application/json', body: JSON.stringify({ data: hostileCand }) }));
    await runMode('crm', 'sample');
    await page.waitForTimeout(1500);
    await page.unroute('**/api/v1/sources/profiles');
    const candText = await page.textContent('#sources-result').catch(() => '');
    ok('hostile type and personal-data names render as text', (candText.match(/<img src=x onerror=window.__pwned3/g) || []).length >= 3
      && await page.evaluate(() => document.querySelectorAll('#sources-result img, #sources-result [onerror]').length === 0 && !window.__pwned3), candText.slice(0, 400));
    await runMode('weird', 'sample');
    await page.waitForTimeout(1500);
    const hostileProf = await page.textContent('#sources-result').catch(() => '');
    ok('a profile of hostile names and values renders as text', /<img src=x onerror/.test(hostileProf) && /<b>col<\/b>/.test(hostileProf)
      && await page.evaluate(() => document.querySelectorAll('#sources-result img, #sources-result [onerror], #sources-result b').length === 0 && !window.__pwned), hostileProf.slice(0, 300));
    // a source that hid its indexes: the warning and the diff say so, as text (SQLite never does, so the reply is stubbed)
    const stub = { source: 'crm', containers: 1, references: 0, truncated: false, changed: true, fingerprint: 'f', previous_fingerprint: 'e',
      diff: { added_containers: [], removed_containers: [], changed: [{ name: HOSTILE, added_fields: [], removed_fields: [], type_changes: [], indexes_unknown: ['', 'not permitted'] }] },
      warnings: ['indexes of 1 container are unknown (not permitted): ' + HOSTILE.replace('__pwned', '__pwned2')] };
    await page.route('**/api/v1/sources/discover', r => r.fulfill({ contentType: 'application/json', body: JSON.stringify({ data: stub }) }));
    await runMode('crm', 'schema');
    await page.unroute('**/api/v1/sources/discover');
    const warned = await page.textContent('#sources-result').catch(() => '');
    ok('a discovery warning is shown, as text', /indexes of 1 container are unknown \(not permitted\)/.test(warned) && /indexes now unknown \(not permitted\)/.test(warned)
      && await page.evaluate(() => document.querySelectorAll('#sources-result img, #sources-result [onerror]').length === 0 && !window.__pwned2), warned.slice(0, 300));
    await page.locator('.src-pick[data-name="crm"]').check({ timeout: 2000 }).catch(() => {});
    await page.locator('.src-pick[data-name="shop"]').check({ timeout: 2000 }).catch(() => {});
    await tryClick('[data-click="previewSourceOntology"]');
    const preview1 = await page.innerText('#sources-preview').catch(() => '');
    ok('Preview proposes one class per table, as new', /Customer/.test(preview1) && /Order/.test(preview1) && /Client/.test(preview1) && /new/.test(preview1), preview1.slice(0, 200));
    ok('suggestion numbers are labelled as scores, never as percentages', /score \d\.\d\d/.test(preview1) && !/\d%/.test(preview1), preview1.slice(0, 300));
    ok('Preview suggests merging the two customer tables, as advice only', /Suggested merges/.test(preview1) && /crm\.customers/.test(preview1) && /shop\.clients/.test(preview1) && await page.locator('[data-click="applySuggestion"]').count() >= 1, preview1.slice(0, 300));
    let releaseTypingPreview, typingPreviewStarted;
    const typingPreviewRequest = new Promise(resolve => { typingPreviewStarted = resolve; });
    const holdTypingPreview = route => { releaseTypingPreview = () => route.continue(); typingPreviewStarted(); };
    await page.route('**/api/v1/sources/ontology', holdTypingPreview);
    await page.click('[data-click="previewSourceOntology"]');
    await Promise.race([typingPreviewRequest, sleep(5000).then(() => { throw new Error('typing preview did not start'); })]);
    await page.fill('#as-from', 'crm.customers.id');
    await releaseTypingPreview(); await page.waitForTimeout(200);
    ok('typing during a preview is preserved when it redraws', await page.inputValue('#as-from') === 'crm.customers.id');
    await page.unroute('**/api/v1/sources/ontology', holdTypingPreview);
    let releaseOlderPreview, olderPreviewStarted, previewCalls = 0;
    const olderPreviewRequest = new Promise(resolve => { olderPreviewStarted = resolve; });
    const outOfOrderPreview = route => {
      if (!route.request().postDataJSON().preview) return route.continue();
      previewCalls++;
      if (previewCalls === 1) {
        releaseOlderPreview = () => route.continue(); olderPreviewStarted(); return;
      }
      return route.continue();
    };
    await page.locator('.src-pick[data-name="crm"]').uncheck();
    await page.route('**/api/v1/sources/ontology', outOfOrderPreview);
    await page.click('[data-click="previewSourceOntology"]');
    await Promise.race([olderPreviewRequest, sleep(5000).then(() => { throw new Error('older preview did not start'); })]);
    await page.locator('.src-pick[data-name="shop"]').uncheck();
    await page.locator('.src-pick[data-name="crm"]').check();
    await page.click('[data-click="previewSourceOntology"]');
    await page.waitForFunction(() => /crm\.customers/.test(document.querySelector('#sources-preview')?.innerText || ''), null, {timeout: 5000});
    await releaseOlderPreview(); await page.waitForTimeout(200);
    ok('late older preview cannot replace the selected source preview', /crm\.customers/.test(await page.innerText('#sources-preview'))
      && !/shop\.clients/.test(await page.innerText('#sources-preview')));
    await page.unroute('**/api/v1/sources/ontology', outOfOrderPreview);
    await page.locator('.src-pick[data-name="crm"]').uncheck();
    ok('changing source checks makes the previous preview unpublishable immediately', await page.locator('#sources-preview [data-click="applySourceOntology"]').count() === 0);
    await page.locator('.src-pick[data-name="crm"]').check();
    await page.click('[data-click="previewSourceOntology"]');
    await page.waitForSelector('#sources-preview [data-click="applySourceOntology"]');
    let publishedPreviewBody = null;
    const inspectPreviewPublish = route => {
      const body = route.request().postDataJSON();
      if (body.preview) return route.continue();
      publishedPreviewBody = body;
      return route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {saved: false}})});
    };
    await page.route('**/api/v1/sources/ontology', inspectPreviewPublish);
    await page.click('#sources-preview [data-click="applySourceOntology"]'); await page.waitForTimeout(200);
    ok('the publish request uses the latest selected preview', JSON.stringify(publishedPreviewBody?.sources) === '["crm"]', JSON.stringify(publishedPreviewBody));
    await page.unroute('**/api/v1/sources/ontology', inspectPreviewPublish);
    await page.locator('.src-pick[data-name="shop"]').check();
    await page.click('[data-click="previewSourceOntology"]');
    await page.waitForSelector('#sources-preview [data-click="applySourceOntology"]');
    await page.locator('.cls-pick[data-class="Customer"]').check({ timeout: 2000 }).catch(() => {});
    await page.locator('.cls-pick[data-class="Client"]').check({ timeout: 2000 }).catch(() => {});
    await tryClick('[data-click="mergeSelectedClasses"]');
    const preview2 = await page.innerText('#sources-preview').catch(() => '');
    ok('Merging two classes leaves one class with both tables', /Customer/.test(preview2) && !/Client/.test(preview2.replace(/clients/g, '')), preview2.slice(0, 300));
    // ---- the workbench: accept a key, set authority, then publish them with the classes ----
    ok('Preview offers keys, links and authority', /Keys — which rows are the same row/.test(preview2) && /Links — which rows relate/.test(preview2) && /Authority — who is believed/.test(preview2), preview2.slice(0, 200));
    const keyBtn = page.locator('[data-click="toggleIdentity"][data-container="crm.customers"]');
    ok('a proposed key explains itself and can be accepted', await keyBtn.count() === 1 && /declared by the source|score \d\.\d\d/.test(await page.innerText('#sources-preview')), '');
    await keyBtn.click({ timeout: 2000 }).catch(() => {}); await page.waitForTimeout(500);
    ok('an accepted key turns into a Remove button and survives the re-preview', (await page.locator('[data-click="toggleIdentity"][data-container="crm.customers"]').innerText().catch(() => '')) === 'Remove');
    const addAssertion = async (from, cls, props, rank) => {
      await page.fill('#as-from', from); await page.fill('#as-class', cls); await page.fill('#as-props', props); await page.fill('#as-rank', rank);
      await tryClick('[data-click="addAssertion"]');
    };
    await addAssertion('crm.customers.id', 'Customer', 'email=email', '10');
    await addAssertion('shop.clients.id', 'Customer', 'email_address=email', '20');
    const withAuth = await page.innerText('#sources-preview');
    ok('declared authority is listed with its rank', /rank 10/.test(withAuth) && /rank 20/.test(withAuth) && await page.locator('[data-click="removeAssertion"]').count() === 2, withAuth.slice(-300));
    await addAssertion('crm.customers.nope', 'Customer', 'email=email', '5');
    ok('an assertion naming a missing column is refused with the reason, not published', /assertion ignored/.test(await page.innerText('#sources-msg')) && /no column nope/.test(await page.innerText('#sources-msg')), await page.innerText('#sources-msg'));
    ok('a refused assertion is not left listed as declared', await page.locator('[data-click="removeAssertion"]').count() === 2);
    await addAssertion('crm.customers.id', 'Temp', 'email=email', '50');
    ok('a third assertion is listed', await page.locator('[data-click="removeAssertion"]').count() === 3);
    await page.locator('[data-click="removeAssertion"]').last().click({ timeout: 2000 }).catch(() => {}); await page.waitForTimeout(500);
    ok('a pending assertion can be removed', await page.locator('[data-click="removeAssertion"]').count() === 2);
    await addAssertion('crm.customers.id', 'Customer', 'email=email', '');
    ok('a blank rank is refused, not read as the highest authority (0)', /whole-number rank/.test(await page.innerText('#sources-msg')) && await page.locator('[data-click="removeAssertion"]').count() === 2, await page.innerText('#sources-msg'));
    await tryClick('[data-click="applySourceOntology"]');
    ok('Publish saves the ontology', /Published/.test(await page.innerText('#sources-msg').catch(() => '')), await page.innerText('#sources-msg').catch(() => ''));
    const onto = ((await (await fetch(BASE + '/api/v1/ontology', { headers: H })).json()).data || {}).properties || {};
    const classNames = (onto.classes || []).map(c => c.name);
    ok('the published ontology has Customer (not Client) mapped to both tables', classNames.includes('Customer') && !classNames.includes('Client') && (onto.mappings || []).filter(m => m.class === 'Customer').length === 2, JSON.stringify(classNames));
    ok('the published mapping carries the key and the authority', (onto.mappings || []).some(m => m.physical_type === 'crm:customers' && (m.identity || []).join() === 'id' && (m.asserts || []).some(a => a.class === 'Customer' && a.rank === 10)), JSON.stringify(onto.mappings));
    await page.locator('.imp-pick[data-source="crm"][data-name="customers"]').check({ timeout: 2000 }).catch(() => {});
    await runMode('crm', 'ingest');
    await page.locator('.imp-pick[data-source="shop"][data-name="clients"]').check({ timeout: 2000 }).catch(() => {});
    await runMode('shop', 'ingest');
    const matched = await (await fetch(BASE + '/api/aikoql?query=' + encodeURIComponent('MATCH Customer RETURN *'), { headers: H })).text();
    ok('MATCH Customer returns the rows of both sources', (matched.match(/"koid"/g) || []).length >= 2, matched.slice(0, 200));
    // ---- Query panel over a class: canonical columns, the raw toggle, explain names the mappings ----
    await tryClick('button[data-panel="query"]'); await page.waitForTimeout(300);
    await page.evaluate(() => window.__cmSetValue('MATCH Customer RETURN *'));
    if (await page.isChecked('#query-raw').catch(() => false)) await page.uncheck('#query-raw');
    await tryClick('[data-click="runQuery"]'); await page.waitForTimeout(900);
    const heads = async () => (await page.locator('#query-results th').allInnerTexts()).map(t => t.replace(/[▲▼]/g, '').trim());
    const semanticHeads = await heads();
    ok('a class query shows the class and source of each row', semanticHeads.includes('class') && semanticHeads.includes('source'), semanticHeads.join());
    ok('a raw-names toggle is offered', await page.locator('#query-raw').count() === 1);
    await page.check('#query-raw').catch(() => {});
    await tryClick('[data-click="runQuery"]'); await page.waitForTimeout(900);
    const rawHeads = await heads();
    ok('raw names show each source\'s own columns, with no class column', rawHeads.length > 0 && !rawHeads.includes('class'), rawHeads.join());
    await page.uncheck('#query-raw').catch(() => {});
    await tryClick('[data-click="explainQuery"]'); await page.waitForTimeout(800);
    const plan = await page.innerText('#query-results').catch(() => '');
    ok('explain names the ontology version, the class and each mapping it reads', /Ontology v\d+/.test(plan) && /Class: Customer/.test(plan) && /customers/.test(plan) && /clients/.test(plan), plan.slice(0, 400));
    ok('explain shows the operators each source runs, and labels the plan as written', /as written/.test(plan) && /Scan[^\n]*clients/.test(plan) && /Scan[^\n]*customers/.test(plan), plan.slice(0, 800));
    // ---- Ontology panel: the class cards show keys and authority; Resolve reconciles ----
    await tryClick('button[data-panel="ontology"]'); await page.waitForTimeout(700);
    ok('ontology scope is visible before review and edit actions', await page.evaluate(() => {
      const scope = document.querySelector('#ontology-scope'), review = document.querySelector('#ontology-review'), edit = document.querySelector('#ontology-editor');
      return !!scope && !!review && !!edit && !!(scope.compareDocumentPosition(review) & Node.DOCUMENT_POSITION_FOLLOWING)
        && !!(scope.compareDocumentPosition(edit) & Node.DOCUMENT_POSITION_FOLLOWING);
    }));
    await page.fill('#semantic-playground-query', 'MATCH Customer RETURN *').catch(() => {});
    await tryClick('[data-click="runSemanticPlayground"]');
    ok('semantic playground runs a class query in the selected ontology tenant', /Customer/.test(await page.innerText('#semantic-playground-result').catch(() => '')));
    const semanticVersionRoute = route => route.fulfill({contentType: 'application/json', body: JSON.stringify({
      results: [{name: 'Customer'}], provenance: {ontology: {version: 987}},
    })});
    await page.route(/\/api\/aikoql\?/, semanticVersionRoute);
    await tryClick('[data-click="runSemanticPlayground"]');
    ok('semantic playground labels the executed ontology revision', /ontology revision 987/.test(await page.innerText('#semantic-playground-result').catch(() => '')));
    await page.unroute(/\/api\/aikoql\?/, semanticVersionRoute);
    await tryClick('[data-click="explainSemanticPlayground"]');
    ok('semantic playground explains the ontology revision and mappings', /Ontology v/.test(await page.innerText('#semantic-playground-result').catch(() => ''))
      && /Customer/.test(await page.innerText('#semantic-playground-result').catch(() => '')));
    await screenshot('pr16-semantic-playground', '#semantic-playground');
    const playgroundCreate = route => route.fulfill({contentType: 'application/json', body: JSON.stringify({created: 'playground-create', version: 4})});
    await page.route(/\/api\/aikoql\?/, playgroundCreate);
    await page.fill('#semantic-playground-query', 'CREATE Thing name == "playground"');
    await tryClick('[data-click="runSemanticPlayground"]');
    ok('semantic playground acknowledges a committed write rather than zero rows',
      /Created.*playground-create.*v4/.test(await page.innerText('#semantic-playground-result'))
      && !/0 rows/.test(await page.innerText('#semantic-playground-result')));
    await page.unroute(/\/api\/aikoql\?/, playgroundCreate);
    let releasePlaygroundCreate, playgroundCreateStarted;
    const pendingPlaygroundCreate = new Promise(resolve => { playgroundCreateStarted = resolve; });
    const holdPlaygroundCreate = route => {
      releasePlaygroundCreate = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({created: 'held-playground-create', version: 5})});
      playgroundCreateStarted();
    };
    await page.route(/\/api\/aikoql\?/, holdPlaygroundCreate);
    await tryClick('[data-click="runSemanticPlayground"]');
    await Promise.race([pendingPlaygroundCreate, sleep(5000).then(() => { throw new Error('playground write did not start'); })]);
    await page.fill('#semantic-playground-query', 'MATCH Widget RETURN *');
    await releasePlaygroundCreate(); await page.waitForTimeout(150);
    ok('edited semantic query still acknowledges its earlier committed write',
      /held-playground-create/.test(await page.innerText('#toasts'))
      && /Semantic Playground in default tenant/.test(await page.innerText('#toasts'))
      && !/held-playground-create/.test(await page.innerText('#semantic-playground-result')));
    await page.unroute(/\/api\/aikoql\?/, holdPlaygroundCreate);
    const pendingSemantic = async change => {
      let release, started;
      const request = new Promise(resolve => { started = resolve; });
      const hold = route => {
        release = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({results: [{name: 'stale semantic result'}]})});
        started();
      };
      await page.route(/\/api\/aikoql\?/, hold);
      await page.fill('#semantic-playground-query', 'MATCH Customer RETURN *');
      await tryClick('[data-click="runSemanticPlayground"]');
      await Promise.race([request, sleep(5000).then(() => { throw new Error('semantic request did not start'); })]);
      await change();
      await release(); await page.waitForTimeout(150);
      const visible = await page.innerText('#semantic-playground-result').catch(() => '');
      await page.unroute(/\/api\/aikoql\?/, hold);
      return visible;
    };
    const afterQueryEdit = await pendingSemantic(() => page.fill('#semantic-playground-query', 'MATCH Widget RETURN *'));
    ok('editing a pending semantic query invalidates its old result', !/stale semantic result/.test(afterQueryEdit), afterQueryEdit);
    const afterRawToggle = await pendingSemantic(() => page.check('#semantic-playground-raw'));
    ok('changing semantic mode invalidates its old result', !/stale semantic result/.test(afterRawToggle), afterRawToggle);
    const afterOntologyReload = await pendingSemantic(() => page.click('button[data-panel="ontology"]'));
    ok('same-tenant ontology reload invalidates a held playground result', !/stale semantic result/.test(afterOntologyReload), afterOntologyReload);
    await page.uncheck('#semantic-playground-raw');
    await page.fill('#semantic-playground-query', 'MATCH Customer RETURN *');
    const ontoText = await page.innerText('#ontology-mappings').catch(() => '');
    ok('the mapping table shows key, links and authority', /Key/.test(ontoText) && /Authority/.test(ontoText) && /Customer \(rank 10\)/.test(ontoText), ontoText.slice(0, 300));
    ok('a class card shows its source key', /key: id/.test(await page.innerText('#ontology-classes').catch(() => '')));
    ok('Resolve is offered for the class that has authority', (await page.locator('#reconcile-class option').allInnerTexts()).includes('Customer') && await page.locator('#reconcile-run').isEnabled());
    await tryClick('#reconcile-run'); await page.waitForTimeout(800);
    const rec = await page.innerText('#reconcile-result').catch(() => '');
    ok('Resolve reports entities and claims', /2 entities from 3 claims/.test(rec) && /1 disagreements settled by authority, 0 open/.test(rec), rec.slice(0, 300));
    const row = page.locator('#reconcile-result tbody tr');
    ok('the disagreement is a row naming both values, the winner and the rule', await row.count() === 1 && /a@x\.test/.test(await row.innerText()) && /changed@y\.test/.test(await row.innerText()) && /resolved/.test(await row.innerText()) && /crm\.customers/.test(await row.innerText()) && /rank/.test(await row.innerText()), await row.first().innerText().catch(() => 'no row'));
    await tryClick('#reconcile-result [data-click="openInInspector"]'); await page.waitForTimeout(800);
    ok('Inspect opens the contradiction in the Inspector', /aikoql:contradiction/.test(await page.innerText('#inspector-detail').catch(() => '')) || /KOID/.test(await page.innerText('#inspector-detail').catch(() => '')), (await page.innerText('#inspector-detail').catch(() => '')).slice(0, 200));
    ok('a reload of the preview reports published keys and authority as published, with no Remove', await (async () => {
      await tryClick('button[data-panel="sources"]');
      await page.locator('.src-pick[data-name="crm"]').check({ timeout: 2000 }).catch(() => {});
      await page.locator('.src-pick[data-name="shop"]').check({ timeout: 2000 }).catch(() => {});
      await tryClick('[data-click="previewSourceOntology"]');
      const t = await page.innerText('#sources-preview');
      return /published/.test(t) && /rank 10/.test(t) && await page.locator('[data-click="removeAssertion"]').count() === 0 && await page.locator('[data-click="toggleIdentity"][data-container="crm.customers"]').count() === 0;
    })());
    await tryClick('button[data-panel="sources"]');
    // a preview over hostile names: keys, evidence and warnings all carry them
    await page.locator('.src-pick[data-name="weird"]').check({ timeout: 2000 }).catch(() => {});
    await page.locator('.src-pick[data-name="crm"]').check({ timeout: 2000 }).catch(() => {});
    await tryClick('[data-click="previewSourceOntology"]');
    ok('a preview over hostile names shows them as text', /weird\.<img src=x onerror/.test(await page.innerText('#sources-preview').catch(() => '')), (await page.innerText('#sources-preview').catch(() => '')).slice(0, 300));
    ok('hostile table and column names are rendered inertly',
      await page.evaluate(() => document.querySelectorAll('#panel-sources [onerror], #panel-sources img').length === 0 && !window.__pwned) && /<img src=x onerror/.test(await page.textContent('#sources-list').catch(() => '')));
    ok('no CSP violation and no console error on the Data Sources panel',
      (await page.evaluate(() => window.__csp)).length === 0 && consoleErrors.filter(e => !/Failed to load resource/.test(e)).length === 0, consoleErrors.join(' || '));
    // ---- lifecycle tests + Ask fixture -----------
    const askOntology = await fetch(BASE + '/api/v1/ontology', { method: 'POST', headers: H,
      body: JSON.stringify({ tenant: 't1', definition: { namespace: 'ask-test', version: '1',
        classes: [{name: 'Company', properties: ['name']}, {name: 'Person', properties: ['name']}],
        property_defs: [{name: 'name', type: 'Text'}], relationships: [], mappings: [] } }) });
    ok('Ask fixture publishes a tenant ontology', askOntology.ok, askOntology.status);
    await page.evaluate(() => { const s = document.getElementById('sources-tenant'); s.add(new Option('acme', 'acme')); });
    await page.selectOption('#sources-tenant', 'acme'); await page.waitForTimeout(600);
    ok('changing source tenant clears the pending preview and its Publish action',
      (await page.innerText('#sources-preview')).trim() === '' && await page.locator('#sources-preview [data-click="applySourceOntology"]').count() === 0);
    await page.selectOption('#sources-tenant', ''); await page.waitForTimeout(600);
    // The same published source ontology can now be certified and rolled back.
    await tryClick('button[data-panel="ontology"]');
    await page.selectOption('#cert-section', 'classes');
    await page.selectOption('#cert-element', 'Customer');
    await tryClick('[data-click="certifyElement"]');
    ok('the discovered, reviewed and published Customer class can be certified', /Customer: certified/.test(await page.innerText('#cert-msg').catch(() => '')));
    const beforeRollback = Number(((await (await fetch(BASE + '/api/v1/ontology', {headers: H})).json()).data || {}).version);
    page.removeAllListeners('dialog');
    page.on('dialog', dialog => { dialogs++; dialog.accept().catch(() => {}); });
    await tryClick('#ontology-history [data-click="rollbackOntology"][data-version="1"]');
    page.removeAllListeners('dialog');
    page.on('dialog', dialog => { dialogs++; dialog.dismiss().catch(() => {}); });
    const afterRollback = ((await (await fetch(BASE + '/api/v1/ontology', {headers: H})).json()).data || {});
    ok('the full lifecycle ends in a new rollback revision', afterRollback.version === beforeRollback + 1
      && (afterRollback.properties?.classes || []).some(c => c.name === 'Widget')
      && !(afterRollback.properties?.classes || []).some(c => c.name === 'Customer'));
    ok('Resolve is hidden when the rolled-back ontology declares no authority', await page.locator('#reconcile-run').isHidden());
    // ---- structured ontology editing: one selected element, server validation, CAS ----
    await page.selectOption('#ontology-tenant', 'acme'); await page.waitForTimeout(700);
    const hasStructuredEditor = await page.locator('#ontology-edit-section').count() === 1;
    ok('Ontology offers structured class, relationship, mapping and metric editors', hasStructuredEditor);
    if (hasStructuredEditor) {
      const sections = await page.locator('#ontology-edit-section option').evaluateAll(options => options.map(o => o.value));
      ok('the editor covers all four semantic sections', JSON.stringify(sections) === '["classes","relationships","mappings","metrics"]', sections.join(','));
      await page.selectOption('#ontology-edit-section', 'classes');
      await page.selectOption('#ontology-edit-item', '0');
      ok('an existing class keeps its permanent name', await page.inputValue('#ontology-edit-class-name') === 'Widget' && await page.locator('#ontology-edit-class-name').isDisabled());
      await page.fill('#ontology-edit-class-description', 'Edited in the structured workbench');
      await tryClick('[data-click="validateOntologyDraft"]');
      ok('a structured class edit receives server validation before saving', /Valid/.test(await page.innerText('#ontology-edit-result')));
      await screenshot('pr16-structured-editor', '#ontology-editor');
      await tryClick('[data-click="publishOntologyDraft"]');
      ok('the class edit saves under the loaded revision', /Edited in the structured workbench/.test(await page.innerText('#ontology-classes')));
      ok('structured publish keeps a committed-write acknowledgement after its refresh', /structured draft published revision/i.test(await page.innerText('#ontology-write-status')));
      await page.fill('#ontology-edit-class-description', 'Single flight structured publish');
      await tryClick('[data-click="validateOntologyDraft"]');
      let structuredPosts = 0, releaseStructuredPublish, structuredPublishStarted;
      let otherTenantPosts = 0, releaseOtherTenantPublish, otherTenantPublishStarted;
      const structuredPublishRequest = new Promise(resolve => { structuredPublishStarted = resolve; });
      const otherTenantPublishRequest = new Promise(resolve => { otherTenantPublishStarted = resolve; });
      const holdStructuredPublish = route => {
        if (route.request().method() !== 'POST') return route.continue();
        if (route.request().postDataJSON().tenant === 'acme') {
          structuredPosts++;
          if (structuredPosts === 1) {
            releaseStructuredPublish = () => route.continue();
            structuredPublishStarted();
          } else {
            route.fulfill({status: 409, contentType: 'application/json', body: JSON.stringify({error: 'duplicate publish'})});
          }
        } else {
          otherTenantPosts++;
          if (otherTenantPosts === 1) {
            releaseOtherTenantPublish = () => route.fulfill({status: 503, contentType: 'application/json', body: JSON.stringify({error: 'scripted failure'})});
            otherTenantPublishStarted();
          } else {
            route.fulfill({status: 409, contentType: 'application/json', body: JSON.stringify({error: 'duplicate publish'})});
          }
        }
      };
      await page.route('**/api/v1/ontology', holdStructuredPublish);
      const previousWriteStatus = await page.innerText('#ontology-write-status');
      await tryClick('[data-click="publishOntologyDraft"]');
      await Promise.race([structuredPublishRequest, sleep(5000).then(() => { throw new Error('structured publish request did not start'); })]);
      ok('Check draft stays disabled during a structured publish', await page.locator('[data-click="validateOntologyDraft"]').isDisabled());
      await page.evaluate(() => validateOntologyDraft());
      await page.evaluate(() => { publishOntologyDraft(); });
      await page.waitForTimeout(200);
      ok('a pending structured publish cannot be resubmitted after validation', structuredPosts === 1
        && await page.locator('#ontology-edit-publish').isDisabled());
      page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.accept().catch(() => {}); });
      await page.selectOption('#ontology-tenant', '');
      await page.waitForFunction(() => editorState.scope === '' && !!editorState.base, null, {timeout: 10000});
      await page.selectOption('#ontology-edit-section', 'classes');
      await page.selectOption('#ontology-edit-item', '0');
      await page.fill('#ontology-edit-class-description', 'Another tenant can keep working');
      const otherTenantCanCheck = !(await page.locator('[data-click="validateOntologyDraft"]').isDisabled());
      await page.evaluate(() => validateOntologyDraft());
      ok('another tenant can validate while the first tenant publishes', otherTenantCanCheck
        && /Valid draft/.test(await page.innerText('#ontology-edit-result')));
      await tryClick('[data-click="publishOntologyDraft"]');
      await Promise.race([otherTenantPublishRequest, sleep(5000).then(() => { throw new Error('other tenant publish request did not start'); })]);
      ok('another tenant can start its own held publish', otherTenantPosts === 1
        && await page.locator('[data-click="validateOntologyDraft"]').isDisabled());
      await page.selectOption('#ontology-tenant', 'acme');
      await page.waitForFunction(() => editorState.scope === 'acme' && !!editorState.base, null, {timeout: 10000});
      page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.dismiss().catch(() => {}); });
      ok('returning to the publishing tenant keeps Check draft disabled', await page.locator('[data-click="validateOntologyDraft"]').isDisabled());
      await releaseStructuredPublish();
      await page.waitForFunction(previous => {
        const status = document.querySelector('#ontology-write-status')?.textContent || '';
        return status !== previous && /structured draft published revision/i.test(status);
      }, previousWriteStatus, {timeout: 10000});
      page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.accept().catch(() => {}); });
      await page.selectOption('#ontology-tenant', '');
      await page.waitForFunction(() => editorState.scope === '' && !!editorState.base, null, {timeout: 10000});
      ok('first tenant completion does not unlock another pending publish', await page.locator('[data-click="validateOntologyDraft"]').isDisabled());
      await releaseOtherTenantPublish();
      await page.waitForFunction(() => !document.querySelector('[data-click="validateOntologyDraft"]').disabled, null, {timeout: 10000});
      await page.selectOption('#ontology-tenant', 'acme');
      await page.waitForFunction(() => editorState.scope === 'acme' && !!editorState.base, null, {timeout: 10000});
      page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.dismiss().catch(() => {}); });
      await page.unroute('**/api/v1/ontology', holdStructuredPublish);
      await page.evaluate(() => loadOntologyPanel(true, true));
      ok('held structured publish leaves one saved class edit', /Single flight structured publish/.test(await page.innerText('#ontology-classes')));
      await page.selectOption('#ontology-edit-item', 'new');
      await page.fill('#ontology-edit-class-name', 'Discarded draft');
      let releaseValidation, validationStarted;
      const validationRequest = new Promise(resolve => { validationStarted = resolve; });
      const holdValidation = route => {
        releaseValidation = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {valid: true, diagnostics: []}})});
        validationStarted();
      };
      await page.route('**/api/v1/ontology/validate', holdValidation);
      await tryClick('[data-click="validateOntologyDraft"]');
      await Promise.race([validationRequest, sleep(5000).then(() => { throw new Error('draft validation request did not start'); })]);
      page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.accept().catch(() => {}); });
      await page.selectOption('#ontology-edit-item', '0');
      page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.dismiss().catch(() => {}); });
      await releaseValidation(); await page.waitForTimeout(200);
      ok('late validation cannot publish a discarded item', await page.locator('#ontology-edit-publish').isDisabled()
        && await page.inputValue('#ontology-edit-class-name') === 'Widget');
      await page.unroute('**/api/v1/ontology/validate', holdValidation);
      await page.fill('#ontology-edit-class-description', 'Unpublished keyboard draft');
      const structuredNamespace = await page.inputValue('#ontology-edit-namespace');
      const structuredVersion = await page.inputValue('#ontology-edit-version');
      await page.fill('#ontology-edit-namespace', 'discarded-namespace');
      await page.fill('#ontology-edit-version', 'discarded-version');
      await page.selectOption('#ontology-tenant', '');
      ok('declining tenant switch preserves the structured draft and its scope', await page.inputValue('#ontology-tenant') === 'acme'
        && await page.inputValue('#ontology-edit-class-description') === 'Unpublished keyboard draft');
      if (await page.inputValue('#ontology-tenant') !== 'acme') {
        await page.selectOption('#ontology-tenant', 'acme'); await page.waitForTimeout(300);
        await page.selectOption('#ontology-edit-item', '0');
        await page.fill('#ontology-edit-class-description', 'Unpublished keyboard draft');
      }
      const currentAcmeOntology = (await (await fetch(BASE + '/api/v1/ontology?tenant=acme', {headers: H})).json()).data;
      let releaseStructuredRefresh, structuredRefreshStarted;
      const structuredRefreshRequest = new Promise(resolve => { structuredRefreshStarted = resolve; });
      const holdStructuredRefresh = route => {
        releaseStructuredRefresh = () => route.fulfill({contentType: 'application/json', body: JSON.stringify({data: {...currentAcmeOntology, version: currentAcmeOntology.version + 1}})});
        structuredRefreshStarted();
      };
      await page.route(/\/api\/v1\/ontology\?tenant=acme$/, holdStructuredRefresh);
      await page.click('button[data-panel="ontology"]');
      await Promise.race([structuredRefreshRequest, sleep(5000).then(() => { throw new Error('structured draft refresh did not start'); })]);
      await releaseStructuredRefresh(); await page.waitForTimeout(300);
      ok('declining a newer revision preserves the structured text but blocks publication', await page.inputValue('#ontology-edit-class-description') === 'Unpublished keyboard draft'
        && await page.locator('#ontology-edit-publish').isDisabled());
      await page.unroute(/\/api\/v1\/ontology\?tenant=acme$/, holdStructuredRefresh);
      // The suite's normal dialog handler dismisses this discard request.
      await page.selectOption('#ontology-edit-section', 'metrics');
      ok('switching editor sections cannot silently discard typed changes', await page.inputValue('#ontology-edit-section') === 'classes'
        && await page.inputValue('#ontology-edit-class-description') === 'Unpublished keyboard draft');
      page.removeAllListeners('dialog');
      page.on('dialog', dialog => { dialogs++; dialog.accept().catch(() => {}); });
      await page.selectOption('#ontology-edit-section', 'metrics');
      page.removeAllListeners('dialog');
      page.on('dialog', dialog => { dialogs++; dialog.dismiss().catch(() => {}); });
      ok('metric editing exposes a typed expression field', await page.locator('#ontology-edit-metric-expression').count() === 1);
      ok('discarding a structured edit restores shared namespace and version fields', await page.inputValue('#ontology-edit-namespace') === structuredNamespace
        && await page.inputValue('#ontology-edit-version') === structuredVersion);
    }
    page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.accept().catch(() => {}); });
    await page.selectOption('#ontology-tenant', ''); await page.waitForTimeout(700);
    page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.dismiss().catch(() => {}); });
    // ---- Ask: a grounded answer, a refusal, a koid link, a hostile answer ---
    const askSubmit = async q => {
      await page.fill('#ask-question', q, { timeout: 1500 }).catch(() => {});
      await page.press('#ask-question', 'Control+Enter', { timeout: 1500 }).catch(() => {});
      await page.waitForSelector('#ask-result .card', { timeout: 8000 }).catch(() => {});
      await page.waitForTimeout(300);
    };
    await page.locator('button[data-panel="ask"]').click({ timeout: 2000 }).catch(() => {});
    await page.click('#ask-mode-knowledge');
    await page.waitForTimeout(900);
    await page.selectOption('#ask-tenant', 't1', { timeout: 1500 }).catch(() => {});
    await askSubmit('Which companies exist?');
    ok('Ask displays the database record', /AikoQL query results[\s\S]*Acme/.test(await page.innerText('#ask-result')), await page.innerText('#ask-result'));
    const citation = page.locator('#ask-result [data-click="openAskSource"]').first();
    ok('the evidence link comes from the executed row',
      (await citation.getAttribute('data-koid')) === chatState.companyKoid);
    await citation.click();
    ok('a citation opens the source while keeping Ask active',
      (await page.locator('#ask-source:visible').count()) === 1 && (await page.innerText('#ask-source-id')) === chatState.companyKoid);
    await askSubmit('an unknowable thing');
    await page.click('#ask-result [data-click="askInDocuments"]');
    ok('the suggested mode preserves the question without sharing results',
      (await page.inputValue('#ask-question')) === 'an unknowable thing'
      && (await page.locator('#ask-result #ask-answer').count()) === 0);
    await page.click('#ask-mode-knowledge');
    ok('Knowledge keeps its question history', /Which companies exist/.test(await page.innerText('#ask-history')));
    await askSubmit('hostile companies');
    ok('a hostile answer string is rendered inertly',
      await page.evaluate(() => { const r = document.getElementById('ask-result'); return !!r && r.querySelectorAll('img,[onerror]').length === 0 && !window.__pwned && r.textContent.includes('<img src=x'); }));
    await page.fill('#ask-question', 'slow companies', { timeout: 1500 }).catch(() => {});
    await page.click('#ask-submit', { timeout: 1500 }).catch(() => {});
    const inFlight = await page.evaluate(() => { const b = document.getElementById('ask-submit'); return !!b && b.disabled; });
    await page.waitForTimeout(2500);
    ok('the Ask button is disabled while a request is in flight and enabled after',
      inFlight && await page.evaluate(() => !document.getElementById('ask-submit').disabled));
    ok('Ask did not call the model to compose answer text', chatState.synthesisCalls === 0, chatState.synthesisCalls);
    ok('no CSP violation and no console error on the Ask panel',
      (await page.evaluate(() => window.__csp)).length === 0 && consoleErrors.filter(e => !/Failed to load resource/.test(e)).length === 0, consoleErrors.join(' || '));

    // ---- sweep: every delegated control, in every panel, must REACT -------
    // downloads stall page.click (a file save is not a DOM change); downloadResults has its own explicit check
    const SKIP = new Set(['logout', 'signInSso', 'downloadAuditExport', 'downloadResults', 'saveDocument', 'removeDocumentKnowledge']); // the last two write/delete data: explicit checks below
    const panels = await page.$$eval('#sidebar nav button[data-panel]', b => b.map(x => x.dataset.panel));
    const reactions = [], unclickable = [];
    for (const name of panels) {
      await page.click(`button[data-panel="${name}"]`); await page.waitForTimeout(1800); // panels load their data on activation
      const actions = await page.$$eval(`#panel-${name} [data-click]`, els => els.filter(e => e.offsetParent !== null).map(e => e.getAttribute('data-click')));
      for (const a of [...new Set(actions)].filter(a => !SKIP.has(a))) {
        const mut0 = await page.evaluate(() => window.__mut), req0 = requests.length, dlg0 = dialogs;
        // an earlier click may have re-rendered this panel (e.g. a tenant drill-down
        // swaps the KOID-link table): a control that no longer exists is not dead
        if ((await page.locator(`#panel-${name} [data-click="${a}"]:visible`).count()) === 0) continue;
        let clickError = null;
        await page.locator(`#panel-${name} [data-click="${a}"]:visible`).first().click({ timeout: 3000 }).catch(e => { clickError = String(e.message).split('\n').filter(l => /intercepts|not visible|outside|detached|covered|waiting/.test(l)).slice(0, 3).join(' | ').trim() || String(e.message).split('\n')[0]; });
        await page.waitForTimeout(500);
        const mut1 = await page.evaluate(() => window.__mut);
        // an unclickable element is not a dead handler: report them apart
        if (clickError) unclickable.push(name + ':' + a + ' (' + clickError + ')');
        else reactions.push([name + ':' + a, mut1 > mut0 || requests.length > req0 || dialogs > dlg0]);
      }
    }
    ok(`every visible delegated control reacts (${reactions.length} clicked)`, reactions.length >= 15 && reactions.every(r => r[1]), 'dead: ' + reactions.filter(r => !r[1]).map(r => r[0]).join(', ') + ` (clicked ${reactions.length})`);
    ok('no control was visible but unclickable', unclickable.length === 0, unclickable.join(' ; '));

    // ---- documents: a real PNG with known text — the visible OCR outcome ---
    // The server inherits this PATH, so the branch asserted is the one it takes.
    const hasTess = (process.env.PATH || '').split(path.delimiter).some(d => d && fs.existsSync(path.join(d, 'tesseract')));
    await page.click('button[data-panel="documents"]'); await page.waitForTimeout(700);
    await page.setInputFiles('#doc-file-input', { name: 'scan.png', mimeType: 'image/png', buffer: fs.readFileSync(path.join(ROOT, 'crates/ingestion/tests/fixtures/ocr-text.png')) });
    await page.click('[data-click="ingestDocument"]'); await page.waitForTimeout(3000);
    const ingestMsg = await page.innerText('#doc-ingest-result');
    ok('ingested document is listed with a rendered status badge', await page.evaluate(() => !!document.querySelector('#documents-list td .badge') && !/<span/.test(document.getElementById('documents-list').innerText)), await page.innerText('#documents-list'));
    ok(hasTess ? 'image ingest reports the text OCR read' : 'image ingest says OCR is unavailable', hasTess ? /ocr_complete/.test(ingestMsg) && /characters of text read by OCR/.test(ingestMsg) : /OCR is not available/.test(ingestMsg), ingestMsg);
    await page.click('[data-click="compileDocument"]'); await page.waitForTimeout(3000);
    // textContent: the IR sits in collapsed <details>, which innerText omits
    const compiled = await page.textContent('#doc-compile-result');
    ok('an uploaded image compiles', /Compilation Results/.test(compiled) && !/Compile failed/.test(compiled), compiled);
    ok(hasTess ? 'the OCR text reaches the compiled result' : 'the compiled result says OCR is unavailable', hasTess ? /Utrecht/.test(compiled) : /OCR is not available/.test(compiled), compiled);

    // ---- saving a document into the knowledge base: whole, verified n-of-n, browsable, removable ---
    page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.accept().catch(() => {}); });
    const story = Array.from({ length: 60 }, (_, i) => `Chapter ${i + 1}. Alice Johnson met Bob Smith at Acme Corporation in Paris. They discussed the Beta Labs merger. `).join('');
    await page.setInputFiles('#doc-file-input', { name: 'story.txt', mimeType: 'text/plain', buffer: Buffer.from(story) });
    await page.click('[data-click="ingestDocument"]'); await page.waitForTimeout(2000);
    const storyRow = () => page.locator('#documents-list tr', { hasText: 'story.txt' });
    ok('an ingested document says it is not saved and offers Save', /not saved/.test(await storyRow().innerText()) && await storyRow().locator('[data-click="saveDocument"]').count() === 1, await storyRow().innerText());
    await page.click('[data-click="compileDocument"]'); await page.waitForTimeout(2500);
    ok('Compile says it is a preview and that nothing is stored', /Preview — nothing is stored/.test(await page.textContent('#doc-compile-result')));
    ok('the ontology a document compiles to is labelled experimental, with its code', /Ontology Proposals[\s\S]*experimental, not evaluated[\s\S]*ONT-GOV-001/.test(await page.textContent('#doc-compile-result')), await page.textContent('#doc-compile-result'));
    await storyRow().locator('[data-click="saveDocument"]').click();
    for (let i = 0; i < 80 && !/complete|incomplete/.test(await storyRow().innerText()); i++) await sleep(500);
    const savedText = await storyRow().innerText();
    const pairs = [...savedText.matchAll(/(\w+) (\d+)\/(\d+)/g)].map(m => [m[1], +m[2], +m[3]]);
    ok('Save stores the document and shows a verified, complete n-of-n for every kind', /✓ complete/.test(savedText) && pairs.length >= 5 && pairs.every(p => p[1] === p[2]) && ['pages', 'chunks', 'fragments', 'entities'].every(k => pairs.some(p => p[0] === k && p[2] > 0)), savedText.replace(/\\s+/g, ' '));
    // the global graph does not draw the document's objects, and says they exist
    await page.click('button[data-panel="graph"]'); await page.waitForTimeout(600);
    await page.click('[data-click="loadGraphAll"]'); await page.waitForTimeout(1500);
    ok('the global graph hides saved document objects and says how many', /saved document objects are in the knowledge base/.test(await page.innerText('#graph-banner')), await page.innerText('#graph-banner').catch(() => 'no banner'));
    await page.selectOption('#graph-tenant', 't1');
    await page.click('button[data-panel="documents"]'); await page.waitForTimeout(800);
    await storyRow().locator('[data-click="viewDocumentGraph"]').click(); await page.waitForTimeout(2000);
    ok('opening a document from Documents aligns the Graph tenant selector', await page.inputValue('#graph-tenant') === '');
    const banner = await page.innerText('#graph-banner');
    ok('the document graph states completeness and which page it draws', /complete in the knowledge base/.test(banner) && /Drawing 1–\d+ of \d+ entities/.test(banner) && /Browse all as a table/.test(banner), banner);
    ok('the graph offers a picker of saved documents, with this one selected', await page.evaluate(() => { const sel = document.getElementById('graph-document'); return sel.style.display !== 'none' && [...sel.options].some(o => /story[.]txt/.test(o.text) && o.selected); }));
    const savedDocumentKoid = await page.inputValue('#graph-document');
    const wrongGraphScope = await page.evaluate(async koid => {
      const response = await fetch('/api/graph?detail=1&document=' + encodeURIComponent(koid) + '&tenant=t1', {headers:authHeaders()});
      return {status:response.status, body:await response.text()};
    }, savedDocumentKoid);
    ok('document graph rejects a mismatched tenant filter at the public API', wrongGraphScope.status === 404, JSON.stringify(wrongGraphScope));
    // "Browse all as a table" on the graph must take the user to the table (it lives on the Documents page)
    await page.click('#graph-banner [data-click="browseDocument"]'); await page.waitForTimeout(1500);
    ok('Browse all from the graph opens the Documents page with the table showing', await page.evaluate(() => document.getElementById('panel-documents').classList.contains('active') && /Everything saved for this document/.test(document.getElementById('doc-browse').innerText)), await page.evaluate(() => location.hash));
    await page.click('button[data-panel="documents"]'); await page.waitForTimeout(800);
    await storyRow().locator('[data-click="browseDocument"]').click(); await page.waitForTimeout(1500);
    await page.click('#doc-browse [data-click="browseKind"][data-kind="chunk"]'); await page.waitForTimeout(1200);
    const totalChunks = +/of (\d+) chunks/.exec(await page.innerText('#doc-browse'))[1];
    let counted = 0, rowsOnPage = 0;
    for (let guard = 0; guard < 400; guard++) {
      rowsOnPage = (await page.$$('#doc-browse tbody tr')).length; counted += rowsOnPage;
      if (await page.locator('#doc-browse [data-click="browsePage"][data-dir="1"]').isDisabled()) break;
      await page.click('#doc-browse [data-click="browsePage"][data-dir="1"]'); await page.waitForTimeout(500);
    }
    ok('Browse all pages through every saved chunk exactly once', totalChunks >= 1 && counted === totalChunks, `${counted} rows of ${totalChunks}`);
    await page.fill('#browse-q', 'Chapter 60'); await page.click('#doc-browse [data-click="browseSearch"]'); await page.waitForTimeout(1000);
    ok('Browse search finds the last chapter of the document', /Chapter 60/.test(await page.innerText('#doc-browse')) && /matching/.test(await page.innerText('#doc-browse')), (await page.innerText('#doc-browse')).slice(0, 200));
    await page.click('#doc-browse [data-click="browseClose"]');
    await storyRow().locator('[data-click="removeDocumentKnowledge"]').click(); await page.waitForTimeout(1500);
    ok('Remove takes the knowledge out and the row says not saved again', /not saved/.test(await storyRow().innerText()) && /Removed \d+ objects/.test(await page.innerText('#doc-ingest-result')), await storyRow().innerText());
    page.removeAllListeners('dialog'); page.on('dialog', d => { dialogs++; d.dismiss().catch(() => {}); });

    await page.setInputFiles('#doc-file-input', { name: 'IMG_0001.heic', mimeType: 'image/heic', buffer: Buffer.from('ftypheic') });
    await page.click('[data-click="ingestDocument"]'); await page.waitForTimeout(1200);
    ok('an unsupported image type is refused at upload with a way forward', /convert the image to PNG or JPEG/.test(await page.innerText('#doc-ingest-result')), await page.innerText('#doc-ingest-result'));

    // ---- an over-limit document is read in batches, with visible progress --
    const statusCalls = () => requests.filter(u => /\/api\/v1\/documents\/[0-9a-f]+\/status$/.test(u)).length;
    await page.setInputFiles('#doc-file-input', { name: 'deck.pptx', mimeType: 'application/vnd.openxmlformats-officedocument.presentationml.presentation', buffer: fs.readFileSync(path.join(ROOT, 'crates/ingestion/tests/fixtures/office/deck.pptx')) });
    await page.click('[data-click="ingestDocument"]');
    await page.waitForSelector('#doc-ingest-result [data-batch-status]', { timeout: 10000 }).catch(() => {});
    ok('an over-limit upload shows the batch notice with a progress bar', await page.evaluate(() => !!document.querySelector('#doc-ingest-result [data-batch-status] [role="progressbar"]') && /batches/.test(document.getElementById('doc-ingest-result').innerText)), await page.innerText('#doc-ingest-result'));
    // a bounded poll (waitForFunction evaluates a string, which the page CSP reports)
    for (let i = 0; i < 60 && !(await page.evaluate(() => { const n = document.querySelector('#doc-ingest-result [data-batch-status]'); return !!n && n.dataset.batchStatus !== 'processing'; })); i++) await sleep(500);
    const batchDone = await page.innerText('#doc-ingest-result');
    ok('the batch notice ends with a clear success message and every batch result', /Done — all 2 batches processed/.test(batchDone) && /You can compile it now/.test(batchDone) && (await page.$$('#doc-ingest-result tbody tr')).length === 2, batchDone);
    await page.waitForTimeout(1200);
    ok('Compile is enabled once every batch has finished', await page.evaluate(() => [...document.querySelectorAll('#documents-list tr')].some(r => /deck\.pptx/.test(r.innerText) && !r.querySelector('[data-click="compileDocument"]').disabled)), await page.innerText('#documents-list'));
    const polledDone = statusCalls(); await page.waitForTimeout(4500);
    ok('status polling stops when the document is done', statusCalls() === polledDone, `${polledDone} -> ${statusCalls()}`);
    // a namespaced type (aikoql:document) must list its objects, not "No objects"
    await page.click('button[data-panel="explorer"]'); await page.waitForTimeout(900);
    await page.click('#explorer-tree-content .tree-item.type-node[data-type="aikoql:document"]'); await page.waitForTimeout(900);
    const docObjs = await page.innerText('#explorer-detail');
    ok('Explorer lists the objects of a namespaced type (aikoql:document)', !/No objects of type/.test(docObjs) && /objects\)/.test(docObjs), docObjs.slice(0, 200));
    await page.click('button[data-panel="documents"]'); await page.waitForTimeout(600);

    // mid-flight, made deterministic: the server answers "batch 1 of 3"
    const FAKE = 'ff00000000000000000000000000beef';
    const fakeDoc = { koid: FAKE, filename: 'huge.pdf', mime_type: 'application/pdf', sha256: 'f'.repeat(64), size_bytes: 9e6, char_count: 10, status: 'processing', page_count: 6, batches_total: 3, batches_done: 1, pages_done: 2, message: 'This document is large (6 pages). It is being processed in 3 batches of up to 2 pages: 1 of 3 done (2 of 6 pages). Please wait until it finishes before compiling.' };
    await page.route('**/api/v1/list-documents', r => r.fulfill({ contentType: 'application/json', body: JSON.stringify({ data: { documents: [fakeDoc] } }) }));
    await page.route(`**/api/v1/documents/${FAKE}/status`, r => r.fulfill({ contentType: 'application/json', body: JSON.stringify({ data: { ...fakeDoc, batches: [{ first_page: 1, last_page: 2, status: 'extracted', char_count: 10, images: 0, tables: 0 }] } }) }));
    await page.click('button[data-panel="graph"]'); await page.waitForTimeout(300);
    await page.click('button[data-panel="documents"]'); await page.waitForTimeout(1500);
    const fakeBtn = await page.$('#documents-list [data-click="compileDocument"]');
    ok('Compile is disabled with an explanation while a document is processing', !!fakeBtn && await fakeBtn.isDisabled() && /Still processing/.test(await fakeBtn.getAttribute('title')), await page.innerText('#documents-list'));
    ok('a processing document shows "keep this page open" and its progress', /keep this page open/.test(await page.innerText('#doc-ingest-result')) && await page.evaluate(() => document.querySelector('#doc-ingest-result [role="progressbar"]')?.getAttribute('aria-valuenow') === '1'), await page.innerText('#doc-ingest-result'));
    await page.waitForTimeout(2300);
    const polling = statusCalls();
    await page.click('button[data-panel="graph"]'); await page.waitForTimeout(4500);
    ok('status polling continues every ~2s and stops when the user leaves the panel', polling > polledDone + 1 && statusCalls() <= polling + 1, `${polledDone} -> ${polling} -> ${statusCalls()}`);
    await page.unroute('**/api/v1/list-documents'); await page.unroute(`**/api/v1/documents/${FAKE}/status`);

    // ---- admin buttons that need a licence/side effect ---------------------
    await page.click('button[data-panel="admin"]'); await page.waitForTimeout(900);
    await page.click('[data-click="adminCreateBackup"]'); await page.waitForTimeout(900);
    ok('Create Backup shows a result', /Backup created|backup/i.test(await page.innerText('#admin-backup-result')), await page.innerText('#admin-backup-result'));
    await page.waitForTimeout(2200); // past the panel's own 1.5s reload
    ok('Create Backup message survives the panel reload', /Backup created/.test(await page.innerText('#admin-backup-result')), await page.innerText('#admin-backup-result'));
    const verify = await page.$('[data-click="adminVerifyBackup"]');
    if (verify) {
      await verify.click(); await page.waitForTimeout(1500);
      ok('Verify backup (data-name) reacts', /Backup .*:/.test(await page.innerText('#admin-backup-result')), await page.innerText('#admin-backup-result'));
    }

    // ---- security properties of the whole run ------------------------------
    ok('hostile record rendered inertly everywhere', (await page.evaluate(() => document.querySelectorAll('[onerror]').length)) === 0 && (await page.evaluate(() => window.__pwned || 0)) === 0);
    ok('no request carried ?token=', !requests.some(u => /[?&]token=/.test(u)), requests.filter(u => /token=/.test(u)).join(','));
    ok('no third-party request', requests.every(u => u.startsWith(BASE) || /^(data|blob):/.test(u)), requests.filter(u => !u.startsWith(BASE) && !/^(data|blob):/.test(u)).join(','));
    const violations = await page.evaluate(() => window.__csp);
    ok('no CSP violations (a violation = a handler/script CSP blocked)', violations.length === 0, violations.join(' ; '));
    const realErrors = consoleErrors.filter(e => !/Failed to load resource/.test(e));
    ok('no page/console errors', realErrors.length === 0, realErrors.slice(0, 4).join(' || '));

    // ---- a reload resumes the session from the cookie ----------------------
    await page.reload(); await page.waitForTimeout(1500);
    ok('reload resumes the signed-in session', await page.isHidden('#login-overlay') && /admin/.test(await page.innerText('#user-badge')), await page.innerText('#login-error').catch(() => ''));
    // ---- E1: panels have addresses; navigation is labelled and keyboard-reachable ----
    const hash = () => page.evaluate(() => location.hash);
    const panel = () => page.evaluate(() => activePanel);
    await page.click('button[data-panel="ontology"]'); await page.waitForTimeout(500);
    ok('navigating writes the address (#/ontology)', (await hash()) === '#/ontology', await hash());
    ok('the current destination is announced (aria-current, exactly one)', (await page.getAttribute('button[data-panel="ontology"]', 'aria-current')) === 'page' && (await page.locator('#sidebar nav [aria-current]').count()) === 1);
    ok('the page title names the panel', /Ontology/.test(await page.title()), await page.title());
    await page.reload(); await page.waitForTimeout(1500);
    ok('reload lands on the same panel', (await panel()) === 'ontology' && await page.isVisible('#panel-ontology') && (await hash()) === '#/ontology', await panel() + ' ' + await hash());
    await page.click('button[data-panel="sources"]'); await page.waitForTimeout(400);
    await page.goBack(); await page.waitForTimeout(600);
    ok('Back returns to the previous panel', (await panel()) === 'ontology' && (await hash()) === '#/ontology', await panel());
    await page.goForward(); await page.waitForTimeout(600);
    ok('Forward returns to the next panel', (await panel()) === 'sources', await panel());
    await page.evaluate(() => { location.hash = '#/inspector'; }); await page.waitForTimeout(500);
    ok('a pasted #/panel link opens that panel', (await panel()) === 'inspector' && await page.isVisible('#panel-inspector'));
    await page.evaluate(() => { location.hash = '#/no-such-panel'; }); await page.waitForTimeout(400);
    ok('an unknown address is ignored, not an error', (await panel()) === 'inspector' && await page.isVisible('#panel-inspector'));
    ok('every nav entry has a text label and is a focusable button', await page.evaluate(() => [...document.querySelectorAll('#sidebar nav button')].every(b => b.querySelector('.lbl').textContent.trim() !== '' && b.tabIndex === 0)));
    ok('nav entries are grouped under headings', (await page.locator('#sidebar .nav-group').count()) >= 3);
    ok('labels are visible without hovering on a wide screen', (await page.evaluate(() => getComputedStyle(document.querySelector('#sidebar nav button .lbl')).opacity)) === '1');
    await page.setViewportSize({ width: 800, height: 700 }); await page.mouse.move(700, 400); await page.waitForTimeout(300);
    ok('on a narrow screen the rail is icons at rest', (await page.evaluate(() => getComputedStyle(document.querySelector('#sidebar nav button .lbl')).opacity)) === '0');
    await page.focus('.skip'); await page.keyboard.press('Tab'); await page.waitForTimeout(300); // a real key press: focus-visible
    ok('...and its labels appear on keyboard focus, not only on hover', (await page.evaluate(() => getComputedStyle(document.querySelector('#sidebar nav button .lbl')).opacity)) === '1');
    await page.setViewportSize({ width: 1280, height: 720 }); await page.waitForTimeout(200);
    await page.focus('.skip'); await page.keyboard.press('Enter'); await page.waitForTimeout(200);
    ok('the skip link moves focus to the content', (await page.evaluate(() => document.activeElement && document.activeElement.id)) === 'panel-content');
    await page.focus('button[data-panel="query"]');
    ok('keyboard focus is visible on a nav entry', (await page.evaluate(() => getComputedStyle(document.activeElement).outlineStyle)) !== 'none');
    await page.click('button[data-panel="query"]'); await page.waitForTimeout(300);
    // ---- E3: toasts are announced; a write after the session died returns to sign-in ----
    await page.evaluate(() => { toast('success', 'Saved the thing'); toast('error', 'It failed'); });
    ok('a success toast is a polite status', (await page.locator('#toasts [role=status]').innerText()).includes('Saved the thing'));
    ok('an error toast is an assertive alert', (await page.locator('#toasts [role=alert]').innerText()).includes('It failed'));
    await page.click('#toasts [role=status] button'); await page.waitForTimeout(200);
    ok('a toast can be dismissed with its named control', (await page.locator('#toasts [role=status]').count()) === 0 && (await page.getAttribute('#toasts [role=alert] button', 'aria-label')) !== null);
    await page.context().clearCookies();
    const expired = await page.evaluate(async () => { try { await apiPost('/api/v1/ontology', {}); return 'no error'; } catch (e) { return e.message; } });
    ok('a POST after the session died reports session expiry', expired === 'session expired', expired);
    ok('...and returns to the sign-in form with the reason', await page.isVisible('#login-overlay') && /Session expired/.test(await page.innerText('#login-error')), await page.innerText('#login-error'));
    await page.fill('#login-user', 'admin'); await page.fill('#login-pass', PW);
    await page.click('[data-click="doLogin"]'); await page.waitForSelector('#login-overlay', { state: 'hidden', timeout: 10000 }).catch(() => {});
    ok('signing in again resumes the same panel', await page.isHidden('#login-overlay') && (await panel()) === 'query', await panel());
    // ---- E2/E6: a draft survives a reload; named queries and history are real ----
    const cm = () => page.evaluate(() => window.__cmGetValue());
    await page.evaluate(() => window.__cmSetValue('')); await page.click('#query-editor .cm-content');
    await page.keyboard.type('MATCH Company RETURN *'); await page.waitForTimeout(900);
    await page.reload(); await page.waitForTimeout(1800);
    ok('the query draft survives a reload', (await cm()) === 'MATCH Company RETURN *', await cm());
    await page.fill('#query-save-name', 'all companies'); await page.click('[data-click="saveQuery"]'); await page.waitForTimeout(300);
    ok('Save puts the query in the Saved list', /all companies/.test(await page.innerText('#query-saved')), await page.innerText('#query-saved'));
    ok('saving is announced', /all companies/.test(await page.locator('#toasts [role=status]').last().innerText()));
    await page.evaluate(() => window.__cmSetValue('MATCH Person RETURN *')); await page.click('[data-click="runQuery"]'); await page.waitForTimeout(900);
    await page.evaluate(() => window.__cmSetValue('MATCH Company RETURN *')); await page.click('[data-click="runQuery"]'); await page.waitForTimeout(900);
    const recent = await page.innerText('#query-history');
    ok('Recent lists what ran, newest first', recent.indexOf('Company') !== -1 && recent.indexOf('Person') > recent.indexOf('Company'), recent);
    await page.evaluate(() => window.__cmSetValue('')); await page.click('#query-saved [data-click="loadQuery"]'); await page.waitForTimeout(300);
    ok('clicking a saved query loads it into the editor', (await cm()) === 'MATCH Company RETURN *', await cm());
    await page.reload(); await page.waitForTimeout(1800);
    ok('saved queries and history survive a reload', /all companies/.test(await page.innerText('#query-saved')) && /Person/.test(await page.innerText('#query-history')));
    await page.evaluate(() => window.__cmSetValue('MATCH Person RETURN *')); await page.click('#query-editor .cm-content');
    await page.keyboard.press('Control+s'); await page.waitForTimeout(300);
    ok('Ctrl+S with no name asks for one instead of pretending to save', (await page.evaluate(() => document.activeElement && document.activeElement.id)) === 'query-save-name');
    await page.click('#query-saved [data-click="deleteSaved"]'); await page.waitForTimeout(300);
    ok('a saved query can be deleted', !/all companies/.test(await page.innerText('#query-saved')));
    await page.evaluate(() => { Storage.prototype.setItem = function () { throw new Error('quota'); }; });
    await page.fill('#query-save-name', 'blocked'); await page.click('[data-click="saveQuery"]'); await page.waitForTimeout(300);
    ok('when the browser refuses storage the person is told, not lied to', /Could not save/.test(await page.locator('#toasts [role=alert]').last().innerText().catch(() => '')));
    await page.reload(); await page.waitForTimeout(1500);
    // ---- E4: the results table is sortable, copyable, exportable and linked ----
    await page.context().grantPermissions(['clipboard-read', 'clipboard-write'], { origin: BASE });
    await page.evaluate(() => window.__cmSetValue('MATCH Person RETURN *'));
    await page.click('[data-click="runQuery"]'); await page.waitForTimeout(1200);
    const rowCount = await page.locator('#query-results tbody tr').count();
    ok('the footer states the row count and the elapsed time', /^\d+ rows? · \d+ ms$/.test((await page.innerText('#query-results .res-count')).trim()), await page.innerText('#query-results .res-count').catch(() => ''));
    const col = async name => page.evaluate(n => {
      const ths = [...document.querySelectorAll('#query-results thead th')];
      const i = ths.findIndex(th => th.textContent.replace(/[▲▼]/g, '').trim() === n);
      return [...document.querySelectorAll('#query-results tbody tr')].map(tr => tr.children[i].textContent);
    }, name);
    const nameBefore = await col('name');
    await page.click('#query-results th button[data-colname="name"]'); await page.waitForTimeout(200);
    const asc = await col('name');
    ok('clicking a header sorts ascending and announces it', JSON.stringify(asc) === JSON.stringify([...nameBefore].sort((a, b) => a.localeCompare(b, undefined, { numeric: true }))) && (await page.getAttribute('#query-results th:has(button[data-colname="name"])', 'aria-sort')) === 'ascending', JSON.stringify(asc));
    await page.click('#query-results th button[data-colname="name"]'); await page.waitForTimeout(200);
    ok('clicking again sorts descending', JSON.stringify(await col('name')) === JSON.stringify([...asc].reverse()) && (await page.getAttribute('#query-results th:has(button[data-colname="name"])', 'aria-sort')) === 'descending');
    await page.click('[data-click="copyResults"][data-kind="json"]'); await page.waitForTimeout(300);
    const clip = await page.evaluate(() => navigator.clipboard.readText());
    ok('Copy JSON puts every row on the clipboard, in the current order', Array.isArray(JSON.parse(clip)) && JSON.parse(clip).length === rowCount && JSON.parse(clip)[0].properties.name === (await col('name'))[0], clip.slice(0, 120));
    ok('copying is announced', /Copied/.test(await page.locator('#toasts [role=status]').last().innerText()));
    await page.click('[data-click="copyResults"][data-kind="csv"]'); await page.waitForTimeout(300);
    const csv = await page.evaluate(() => navigator.clipboard.readText());
    ok('Copy CSV has a header and one line per row', csv.split('\r\n').filter(Boolean).length === rowCount + 1 && /^koid,/.test(csv), csv.slice(0, 120));
    const [dl] = await Promise.all([page.waitForEvent('download', { timeout: 5000 }).catch(() => null), page.click('[data-click="downloadResults"][data-kind="csv"]')]);
    const dlText = dl ? fs.readFileSync(await dl.path(), 'utf8') : '';
    ok('Download CSV saves a file with the same rows', !!dl && /\.csv$/.test(dl.suggestedFilename()) && dlText.split('\r\n').filter(Boolean).length === rowCount + 1, dl ? dl.suggestedFilename() : 'no download');
    ok('CSV quoting is exact and a spreadsheet formula is defused', (await page.evaluate(() => resultsToCsv(['a', 'b'], [['=1+1', 'x,y'], ['"q"\nz', null], [-5, '@cmd']]))) === 'a,b\r\n\'=1+1,"x,y"\r\n"""q""\nz",\r\n-5,\'@cmd\r\n');
    ok('a nested value shows as JSON, not [object Object]', (await page.evaluate(() => cellText({ a: [1, { b: 2 }] }))) === '{"a":[1,{"b":2}]}');
    await page.click('#query-results a[data-click="openInInspector"]'); await page.waitForTimeout(600);
    ok('a row links to its object in the Inspector', (await panel()) === 'inspector' && (await page.inputValue('#inspector-search-input')).length > 8, await panel());
    await page.click('button[data-panel="query"]'); await page.waitForTimeout(300);
    // ---- E5: the command palette ----
    await page.fill('#query-save-name', 'palette query'); await page.evaluate(() => window.__cmSetValue('MATCH Company RETURN *')); await page.click('[data-click="saveQuery"]'); await page.waitForTimeout(300);
    await page.evaluate(() => window.__cmSetValue('MATCH Person RETURN *'));
    await page.focus('button[data-panel="query"]');
    await page.keyboard.press('Control+k'); await page.waitForTimeout(300);
    ok('Ctrl+K opens the palette with focus in its input', await page.isVisible('#palette') && (await page.evaluate(() => document.activeElement.id)) === 'palette-input');
    ok('the palette is an announced modal combobox', (await page.getAttribute('#palette', 'role')) === 'dialog' && (await page.getAttribute('#palette-input', 'role')) === 'combobox');
    ok('an empty palette lists every panel and the actions', (await page.locator('#palette-list [role=option]').count()) >= 20);
    await page.keyboard.type('onto'); await page.waitForTimeout(200);
    ok('typing ranks the best match first', /Ontology/.test(await page.locator('#palette-list [role=option]').first().innerText()), await page.locator('#palette-list [role=option]').first().innerText());
    ok('the first match is the active descendant', (await page.getAttribute('#palette-input', 'aria-activedescendant')) === (await page.locator('#palette-list [role=option]').first().getAttribute('id')));
    await page.keyboard.press('Enter'); await page.waitForTimeout(500);
    ok('Enter goes there and closes the palette', (await panel()) === 'ontology' && await page.isHidden('#palette'), await panel());
    await page.keyboard.press('Control+k'); await page.keyboard.press('Escape'); await page.waitForTimeout(200);
    ok('Escape closes it and returns focus to where it was', await page.isHidden('#palette') && (await page.evaluate(() => document.activeElement.tagName)) !== 'BODY');
    await page.click('button[data-panel="query"]'); await page.waitForTimeout(300);
    await page.keyboard.press('Control+k'); await page.keyboard.type('palette q'); await page.waitForTimeout(200);
    ok('saved queries are in the palette', /palette query/.test(await page.locator('#palette-list [role=option]').first().innerText()));
    await page.keyboard.press('Enter'); await page.waitForTimeout(300);
    ok('choosing one loads it into the editor', (await cm()) === 'MATCH Company RETURN *', await cm());
    await page.keyboard.press('Control+k'); await page.keyboard.type('run'); await page.waitForTimeout(200);
    await page.keyboard.press('Enter'); await page.waitForTimeout(1200);
    ok('"Run query" runs the query from anywhere', /\d+ rows? · \d+ ms/.test(await page.innerText('#query-results')), await page.innerText('#query-results'));
    await page.keyboard.press('Control+k'); await page.keyboard.type('zzzqqq'); await page.waitForTimeout(200);
    ok('no match says so, politely', /No matching commands/.test(await page.innerText('#palette-list')) && (await page.locator('#palette-list [role=option]').count()) === 0);
    await page.keyboard.press('Escape');
    await page.keyboard.press('Control+k'); await page.keyboard.press('ArrowDown'); await page.keyboard.press('ArrowDown'); await page.waitForTimeout(100);
    ok('arrow keys move the selection', (await page.locator('#palette-list [role=option][aria-selected=true]').count()) === 1 && (await page.locator('#palette-list [role=option]').nth(2).getAttribute('aria-selected')) === 'true');
    await page.click('#palette-backdrop', { position: { x: 5, y: 5 } }); await page.waitForTimeout(200);
    ok('clicking outside closes it', await page.isHidden('#palette'));
    ok('fuzzy ranking: a prefix beats a scattered match, a miss is rejected', await page.evaluate(() => fuzzyScore('onto', 'Ontology') > fuzzyScore('onto', 'Go to Ontology panel...x') && fuzzyScore('onto', 'Ontology') > fuzzyScore('onty', 'Ontology') && fuzzyScore('zzz', 'Ontology') === -1 && fuzzyScore('', 'anything') === 0));
    await page.evaluate(() => { const o = Object.keys(localStorage).filter(k => k.includes('.saved')); o.forEach(k => localStorage.setItem(k, '[]')); });
    // ---- P1: one working tenant, applied everywhere and remembered ----
    const TENANT_IDS = ['query', 'ontology', 'sources', 'ask', 'graph'];
    const tenantValues = () => page.evaluate(ids => ids.map(i => document.getElementById(i + '-tenant').value), TENANT_IDS);
    await page.selectOption('#tenant-context', 't1'); await page.waitForTimeout(500);
    ok('choosing a tenant in the header applies it to every panel', (await tenantValues()).every(v => v === 't1'), JSON.stringify(await tenantValues()));
    const reqBeforeTenant = requests.length;
    await page.evaluate(() => window.__cmSetValue('MATCH Company RETURN *')); await page.click('[data-click="runQuery"]'); await page.waitForTimeout(900);
    ok('queries run in the working tenant', requests.slice(reqBeforeTenant).some(u => /api\/aikoql\?.*tenant=t1/.test(u)), requests.slice(reqBeforeTenant).join(' '));
    await page.reload(); await page.waitForTimeout(1800);
    ok('the working tenant survives a reload', (await page.inputValue('#tenant-context')) === 't1' && (await tenantValues()).every(v => v === 't1'), JSON.stringify(await tenantValues()));
    await page.click('button[data-panel="ontology"]'); await page.waitForTimeout(400);
    await page.selectOption('#ontology-tenant', ''); await page.waitForTimeout(500);
    ok('a panel override stays local: the header and the other panels do not move', (await page.inputValue('#tenant-context')) === 't1' && (await page.inputValue('#query-tenant')) === 't1' && (await page.inputValue('#sources-tenant')) === 't1', await page.inputValue('#tenant-context'));
    await page.selectOption('#tenant-context', ''); await page.waitForTimeout(300);
    await page.keyboard.press('Control+k'); await page.keyboard.type('tenant t1'); await page.waitForTimeout(200);
    ok('the palette can switch tenant', /Switch tenant: t1/.test(await page.locator('#palette-list [role=option]').first().innerText().catch(() => '')));
    await page.keyboard.press('Enter'); await page.waitForTimeout(500);
    ok('...and does', (await page.inputValue('#tenant-context')) === 't1');
    await page.selectOption('#tenant-context', ''); await page.click('button[data-panel="query"]'); await page.waitForTimeout(300);
    // A tenant selector may change while another panel is visible. Held replies
    // must not repaint the old tenant under the new selector on return.
    const holdReply = async (pattern, body, start, change) => {
      let release, began;
      const pending = new Promise(resolve => { began = resolve; });
      const handler = route => { release = () => route.fulfill({ contentType: 'application/json', body: JSON.stringify(body) }); began(); };
      await page.route(pattern, handler);
      try {
        await start();
        await Promise.race([pending, sleep(5000).then(() => { throw new Error('held request did not start'); })]);
        await change();
        await release();
        await page.waitForTimeout(200);
      } finally { await page.unroute(pattern, handler); }
    };
    await page.evaluate(() => window.__cmSetValue('MATCH Company RETURN *'));
    await holdReply(/\/api\/aikoql\?/, { results: [{ koid: 'stale-query', type_name: 'Thing', properties: { name: 'stale tenant result' } }] },
      () => page.click('[data-click="runQuery"]'), async () => {
        await page.click('button[data-panel="sources"]');
        await page.selectOption('#tenant-context', 't1');
      });
    ok('hidden Query rejects an old-tenant reply and export state', await page.evaluate(() =>
      document.getElementById('query-tenant').value === 't1' && document.getElementById('query-results').textContent === '' && lastResult === null));
    await page.selectOption('#tenant-context', '');
    await page.click('button[data-panel="graph"]'); await page.waitForTimeout(350);
    await holdReply(/\/api\/graph\?/, { nodes: [{ koid: 'stale-graph', type_name: 'Thing', label: 'stale tenant graph' }], edges: [] },
      () => page.click('[data-click="loadGraph"]'), async () => {
        await page.click('button[data-panel="sources"]');
        await page.selectOption('#tenant-context', 't1');
      });
    ok('hidden Graph rejects an old-tenant reply and clears node data', await page.evaluate(() =>
      document.getElementById('graph-tenant').value === 't1' && graphRawData === null && graphNodes.get().length === 0));
    await page.selectOption('#tenant-context', '');
    await page.click('button[data-panel="ask"]'); await page.waitForTimeout(250);
    await page.fill('#ask-question', 'What is Acme?');
    await holdReply('**/api/v1/chat', { data: { answer: 'stale tenant answer', grounded: true, retrieved: [] } },
      () => page.click('#ask-submit'), async () => {
        await page.click('button[data-panel="sources"]');
        await page.selectOption('#tenant-context', 't1');
      });
    ok('hidden Ask rejects an old-tenant reply and remains usable', await page.evaluate(() =>
      document.getElementById('ask-tenant').value === 't1' && document.getElementById('ask-result').textContent === '' && !document.getElementById('ask-submit').disabled));
    await page.selectOption('#tenant-context', '');
    await page.click('button[data-panel="ontology"]'); await page.waitForTimeout(300);
    await page.fill('#semantic-playground-query', 'MATCH Company RETURN *');
    await holdReply(/\/api\/aikoql\?/, { results: [{ koid: 'stale-semantic', type_name: 'Thing' }] },
      () => page.click('[data-click="runSemanticPlayground"]'), async () => {
        await page.click('button[data-panel="sources"]');
        await page.selectOption('#tenant-context', 't1');
      });
    ok('hidden Ontology rejects an old-tenant playground reply and clears results', await page.evaluate(() =>
      document.getElementById('ontology-tenant').value === 't1'
      && document.getElementById('semantic-playground-result').textContent === ''
      && document.getElementById('ontology-edit-result').textContent === ''));
    await page.selectOption('#tenant-context', '');
    await page.click('button[data-panel="ontology"]'); await page.waitForTimeout(300);
    await page.fill('#interchange-document', '{}');
    await holdReply('**/api/v1/ontology/interchange/import', { report: { losses: [{ reason_code:'OLD', path:'old', disposition:'ignored' }] } },
      () => page.click('[data-click="interchangePreview"]'), async () => {
        await page.click('button[data-panel="sources"]');
        await page.selectOption('#tenant-context', 't1');
      });
    ok('hidden Ontology rejects an old interchange preview', await page.evaluate(() =>
      document.getElementById('interchange-report').textContent === '' && document.getElementById('interchange-loss-detail').textContent === ''));
    await page.selectOption('#tenant-context', '');
    await page.click('button[data-panel="query"]'); await page.waitForTimeout(200);
    await holdReply(/\/api\/aikoql\?/, { results: [{ koid: 'stale-direct-query', type_name: 'Thing' }] },
      () => page.click('[data-click="runQuery"]'), () => page.selectOption('#query-tenant', 't1'));
    ok('direct Query tenant edit rejects a held reply', await page.evaluate(() =>
      document.getElementById('query-results').textContent === '' && lastResult === null));
    await page.selectOption('#query-tenant', '');
    await page.evaluate(() => {
      store.set('saved', [{name:'other query', q:'MATCH Widget RETURN *', at:Date.now()}]);
      renderLibrary();
      window.__cmSetValue('MATCH Company RETURN *');
    });
    await holdReply(/\/api\/aikoql\?/, { results: [{ koid: 'stale-saved-query', type_name: 'Thing' }] },
      () => page.click('[data-click="runQuery"]'), () => page.click('#query-saved [data-click="loadQuery"]'));
    ok('loading a saved query invalidates a held prior query', await page.evaluate(() =>
      document.getElementById('query-results').textContent === '' && lastResult === null));
    await page.evaluate(() => { store.set('saved', []); renderLibrary(); });
    await page.click('button[data-panel="ask"]');
    await page.fill('#ask-question', 'What is Acme?');
    await holdReply('**/api/v1/chat', { data: { answer: 'stale direct answer', grounded: true, retrieved: [] } },
      () => page.click('#ask-submit'), () => page.selectOption('#ask-tenant', 't1'));
    ok('direct Ask tenant edit rejects a held reply', await page.evaluate(() =>
      document.getElementById('ask-result').textContent === '' && !document.getElementById('ask-submit').disabled));
    await page.selectOption('#ask-tenant', '');
    await page.fill('#ask-question', 'old question');
    await holdReply('**/api/v1/chat', { data: { answer: 'stale answer', grounded: true, retrieved: [] } },
      () => page.click('#ask-submit'), () => page.fill('#ask-question', 'new question'));
    ok('editing a pending Ask question rejects its old answer', await page.evaluate(() =>
      document.getElementById('ask-result').textContent === '' && !document.getElementById('ask-submit').disabled));
    await page.click('button[data-panel="graph"]'); await page.waitForTimeout(250);
    let releaseOldGraph, startedOldGraph;
    const oldGraphPending = new Promise(resolve => { startedOldGraph = resolve; });
    const directGraphRoute = route => {
      if (route.request().url().includes('tenant=t1')) return route.fulfill({contentType:'application/json', body:JSON.stringify({nodes:[], edges:[]})});
      releaseOldGraph = () => route.fulfill({contentType:'application/json', body:JSON.stringify({nodes:[{koid:'stale-direct-graph', type_name:'Thing'}], edges:[]})});
      startedOldGraph();
    };
    await page.route(/\/api\/graph\?/, directGraphRoute);
    await page.click('[data-click="loadGraph"]');
    await Promise.race([oldGraphPending, sleep(5000).then(() => { throw new Error('held graph did not start'); })]);
    await page.selectOption('#graph-tenant', 't1');
    await releaseOldGraph(); await page.waitForTimeout(200);
    ok('direct Graph tenant edit rejects a held reply', await page.evaluate(() =>
      document.getElementById('graph-tenant').value === 't1' && !graphNodes.get().some(n => n.id === 'stale-direct-graph')));
    await page.unroute(/\/api\/graph\?/, directGraphRoute);
    const crossTenantDocs = route => route.fulfill({contentType:'application/json', body:JSON.stringify({data:{documents:[
      {koid:'11111111111111111111111111111111', filename:'one.txt', tenant:'t1', graph:{status:'saved'}},
      {koid:'22222222222222222222222222222222', filename:'two.txt', tenant:'t2', graph:{status:'saved'}}
    ]}})});
    await page.route('**/api/v1/list-documents', crossTenantDocs);
    await page.click('[data-click="loadGraph"]'); await page.waitForTimeout(300);
    ok('Graph document picker includes only the selected tenant', await page.evaluate(() =>
      [...document.getElementById('graph-document').options].filter(o => o.value).map(o => o.value).join(',') === '11111111111111111111111111111111'));
    await page.unroute('**/api/v1/list-documents', crossTenantDocs);
    await page.selectOption('#graph-tenant', '');
    await page.click('button[data-panel="query"]');
    const copyRows = route => route.fulfill({contentType:'application/json', body:JSON.stringify({results:[
      {koid:'11111111111111111111111111111111', type_name:'Thing', properties:{name:'copied'}}
    ]})});
    await page.route(/\/api\/aikoql\?/, copyRows);
    await page.evaluate(() => window.__cmSetValue('MATCH Thing RETURN *'));
    await page.click('[data-click="runQuery"]'); await page.waitForTimeout(100);
    await page.unroute(/\/api\/aikoql\?/, copyRows);
    await page.evaluate(() => {
      const original = Object.getOwnPropertyDescriptor(navigator, 'clipboard');
      window.__restoreClipboard = () => original ? Object.defineProperty(navigator, 'clipboard', original) : delete navigator.clipboard;
      Object.defineProperty(navigator, 'clipboard', {configurable:true, value:{writeText:() => new Promise(resolve => { window.__releaseCopy = resolve; })}});
    });
    const copyErrors = consoleErrors.length;
    await page.click('#query-results [data-click="copyResults"][data-kind="json"]');
    await page.waitForFunction(() => typeof window.__releaseCopy === 'function');
    await page.selectOption('#query-tenant', 't1');
    await page.evaluate(() => { window.__releaseCopy(); window.__restoreClipboard(); });
    await page.waitForTimeout(100);
    ok('an in-flight Copy survives result invalidation without a stale success', consoleErrors.length === copyErrors
      && !/Copied/.test((await page.locator('#toasts [role=status]').last().innerText().catch(() => ''))));
    await page.selectOption('#query-tenant', '');
    await page.evaluate(() => window.__cmSetValue('CREATE Thing name == "chunked-created-e2e"'));
    await page.click('[data-click="streamQuery"]');
    await page.waitForFunction(() => /Created|0 results/.test(document.getElementById('query-results').textContent), null, {timeout:5000});
    ok('Chunked acknowledges a committed CREATE instead of reporting zero rows',
      /Created/.test(await page.innerText('#query-results')) && !/0 results/.test(await page.innerText('#query-results')),
      await page.innerText('#query-results'));
    let releaseChunkedCreate, chunkedStarted, createdByChunked;
    const pendingChunkedCreate = new Promise(resolve => { chunkedStarted = resolve; });
    const holdChunkedCreate = async route => {
      const response = await route.fetch();
      createdByChunked = await response.json();
      releaseChunkedCreate = () => route.fulfill({response});
      chunkedStarted();
    };
    await page.route(/\/api\/aikoql\?/, holdChunkedCreate);
    await page.evaluate(() => window.__cmSetValue('CREATE Thing name == "chunked-held-e2e"'));
    await page.click('[data-click="streamQuery"]');
    await Promise.race([pendingChunkedCreate, sleep(5000).then(() => { throw new Error('held Chunked CREATE did not commit'); })]);
    await page.selectOption('#query-tenant', 't1');
    await releaseChunkedCreate(); await page.waitForTimeout(150);
    ok('a held Chunked CREATE acknowledges its original tenant after selection changes', await page.evaluate(koid =>
      document.getElementById('query-results').textContent === '' && document.getElementById('toasts').textContent.includes(koid)
      && /default tenant/.test(document.getElementById('toasts').textContent), createdByChunked.created), JSON.stringify(createdByChunked));
    await page.unroute(/\/api\/aikoql\?/, holdChunkedCreate);
    await page.selectOption('#query-tenant', '');
    await page.evaluate(() => window.__cmSetValue('CREATE Thing { name: "ack-race" }'));
    await holdReply(/\/api\/aikoql\?/, {created:'000000000000000000000000000000aa', version:1},
      () => page.click('[data-click="runQuery"]'), () => page.selectOption('#query-tenant', 't1'));
    ok('a committed CREATE still acknowledges its original tenant after a selector change', await page.evaluate(() =>
      document.getElementById('query-results').textContent === ''
      && /000000000000000000000000000000aa/.test(document.getElementById('toasts').textContent)
      && /default tenant/.test(document.getElementById('toasts').textContent)));
    await page.selectOption('#query-tenant', '');
    await page.click('button[data-panel="ontology"]');
    let releaseTenants, tenantsStarted;
    const pendingTenants = new Promise(resolve => { tenantsStarted = resolve; });
    const holdTenants = route => { releaseTenants = () => route.continue(); tenantsStarted(); };
    await page.route('**/api/v1/tenants', holdTenants);
    await page.evaluate(() => { loadTenants(); });
    await Promise.race([pendingTenants, sleep(5000).then(() => { throw new Error('tenant refresh did not start'); })]);
    await page.selectOption('#ontology-tenant', 't1');
    await page.fill('#ontology-review-run', 'a'.repeat(32));
    await releaseTenants(); await page.waitForTimeout(300);
    ok('late tenant-list refresh preserves a local Ontology review scope and run', await page.evaluate(() =>
      document.getElementById('ontology-tenant').value === 't1'
      && document.getElementById('ontology-review-run').value === 'a'.repeat(32)));
    await page.unroute('**/api/v1/tenants', holdTenants);
    await page.selectOption('#ontology-tenant', '');
    await page.click('button[data-panel="query"]');
    // ---- P1: light and dark, by system preference or by choice ----
    const lum = rgb => { const [r, g, b] = rgb.match(/[\d.]+/g).slice(0, 3).map(Number).map(v => { v /= 255; return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); }); return 0.2126 * r + 0.7152 * g + 0.0722 * b; };
    const ratio = (a, b) => { const [x, y] = [lum(a), lum(b)].sort((p, q) => q - p); return (x + 0.05) / (y + 0.05); };
    const css = (sel, prop) => page.evaluate(([s, p]) => getComputedStyle(document.querySelector(s))[p], [sel, prop]);
    const themeAttr = () => page.evaluate(() => document.documentElement.dataset.theme || '');
    await page.evaluate(() => localStorage.removeItem('aikoql.studio.theme')); await page.reload(); await page.waitForTimeout(1500);
    await page.emulateMedia({ colorScheme: 'light' }); await page.waitForTimeout(200);
    ok('with no choice a light system gets the light theme', (await themeAttr()) === '' && lum(await css('body', 'backgroundColor')) > 0.7, await css('body', 'backgroundColor'));
    await page.emulateMedia({ colorScheme: 'dark' }); await page.waitForTimeout(200);
    ok('...and a dark system gets the dark theme', lum(await css('body', 'backgroundColor')) < 0.05, await css('body', 'backgroundColor'));
    await page.click('#theme-toggle'); await page.waitForTimeout(250);
    ok('the toggle makes light explicit, beating a dark system', (await themeAttr()) === 'light' && lum(await css('body', 'backgroundColor')) > 0.7 && /Light/.test(await page.innerText('#theme-toggle')));
    ok('the control announces its state', /Theme: light/.test(await page.getAttribute('#theme-toggle', 'aria-label')));
    await page.reload(); await page.waitForTimeout(1500);
    ok('the choice survives a reload (applied before first paint)', (await themeAttr()) === 'light' && lum(await css('body', 'backgroundColor')) > 0.7);
    ok('light: secondary text is readable on the page and on cards (WCAG AA)', ratio(await css('#panel-title', 'color'), await css('#panel-header', 'backgroundColor')) >= 4.5 && ratio(await css('.panel.active .query-editor-label', 'color'), await css('.panel.active .card', 'backgroundColor')) >= 4.5, await css('.panel.active .query-editor-label', 'color') + ' on ' + await css('.panel.active .card', 'backgroundColor'));
    ok('light: the editor follows the theme (light surface, readable text)', lum(await css('#query-editor .cm-editor', 'backgroundColor')) > 0.8 && ratio(await css('#query-editor .cm-content', 'color'), await css('#query-editor .cm-editor', 'backgroundColor')) >= 7, await css('#query-editor .cm-editor', 'backgroundColor'));
    await page.click('button[data-panel="graph"]'); await page.waitForTimeout(1200);
    ok('the graph draws in the light theme without errors', await page.isVisible('#graph-viz') && realErrors.length === 0, realErrors.slice(0, 2).join(' | '));
    await page.click('button[data-panel="query"]'); await page.waitForTimeout(300);
    await page.click('#theme-toggle'); await page.waitForTimeout(250);
    ok('the next press makes dark explicit, beating a light system', (await themeAttr()) === 'dark' && lum(await css('body', 'backgroundColor')) < 0.05);
    await page.emulateMedia({ colorScheme: 'light' }); await page.waitForTimeout(200);
    ok('dark stays dark when the system is light', lum(await css('body', 'backgroundColor')) < 0.05);
    ok('dark: the editor is dark again', lum(await css('#query-editor .cm-editor', 'backgroundColor')) < 0.05 && ratio(await css('#query-editor .cm-content', 'color'), await css('#query-editor .cm-editor', 'backgroundColor')) >= 7);
    ok('dark: secondary text meets WCAG AA', ratio(await css('.panel.active .query-editor-label', 'color'), await css('.panel.active .card', 'backgroundColor')) >= 4.5);
    await page.keyboard.press('Control+k'); await page.keyboard.type('theme: auto'); await page.waitForTimeout(200); await page.keyboard.press('Enter'); await page.waitForTimeout(300);
    ok('the palette can set the theme, and auto follows the system again', (await themeAttr()) === '' && lum(await css('body', 'backgroundColor')) > 0.7 && /Auto/.test(await page.innerText('#theme-toggle')));
    await page.emulateMedia({ colorScheme: 'dark' }); await page.waitForTimeout(200);
    ok('auto tracks a system change live', lum(await css('body', 'backgroundColor')) < 0.05);
    await page.emulateMedia({ colorScheme: null });
    // ---- P1: a phone ----
    await page.setViewportSize({ width: 390, height: 844 }); await page.waitForTimeout(300);
    ok('on a phone the navigation toggle is shown and the drawer is closed', await page.isVisible('#nav-toggle') && await page.isHidden('#sidebar') && (await page.getAttribute('#nav-toggle', 'aria-expanded')) === 'false');
    await page.click('#nav-toggle'); await page.waitForTimeout(350);
    ok('the toggle opens the drawer, labelled, with a backdrop', await page.isVisible('#sidebar') && (await page.getAttribute('#nav-toggle', 'aria-expanded')) === 'true' && await page.isVisible('#nav-backdrop') && (await css('#sidebar nav button .lbl', 'opacity')) === '1');
    await page.click('button[data-panel="graph"]'); await page.waitForTimeout(500);
    ok('choosing a panel closes the drawer and goes there', (await panel()) === 'graph' && await page.isHidden('#sidebar') && (await page.getAttribute('#nav-toggle', 'aria-expanded')) === 'false', await panel());
    await page.click('#nav-toggle'); await page.waitForTimeout(300); await page.keyboard.press('Escape'); await page.waitForTimeout(300);
    ok('Escape closes it and returns focus to the toggle', await page.isHidden('#sidebar') && (await page.evaluate(() => document.activeElement.id)) === 'nav-toggle');
    await page.click('#nav-toggle'); await page.waitForTimeout(300); await page.click('#nav-backdrop', { position: { x: 380, y: 400 } }); await page.waitForTimeout(300);
    ok('tapping outside closes it', await page.isHidden('#sidebar'));
    const overflowing = [];
    for (const name of await page.$$eval('#sidebar nav button[data-panel]', b => b.map(x => x.dataset.panel))) {
      await page.evaluate(n => { location.hash = '#/' + n; }, name); await page.waitForTimeout(1300);
      const w = await page.evaluate(() => ({ doc: document.scrollingElement.scrollWidth, view: window.innerWidth, content: document.getElementById('panel-content').scrollWidth, contentView: document.getElementById('panel-content').clientWidth, main: document.getElementById('main').getBoundingClientRect().width }));
      if (w.doc > w.view + 1 || w.content > w.contentView + 1 || w.main > w.view + 1) overflowing.push(name + ' ' + JSON.stringify(w));
    }
    ok('no panel makes the page scroll sideways on a phone', overflowing.length === 0, overflowing.join(' ; '));
    await page.evaluate(() => { location.hash = '#/query'; }); await page.waitForTimeout(500);
    const runBox = await page.locator('[data-click="runQuery"]').boundingBox();
    ok('buttons are touch-sized on a phone (>= 40px tall)', runBox && runBox.height >= 40, JSON.stringify(runBox));
    ok('form inputs are 16px so the phone does not zoom on focus', (await css('#query-save-name', 'fontSize')) === '16px', await css('#query-save-name', 'fontSize'));
    await page.setViewportSize({ width: 900, height: 700 }); await page.waitForTimeout(300);
    ok('a tablet keeps the compact rail and no toggle', await page.isHidden('#nav-toggle') && await page.isVisible('#sidebar'));
    await page.setViewportSize({ width: 1280, height: 720 }); await page.waitForTimeout(300);
    ok('on a desktop there is no toggle and the sidebar is open', await page.isHidden('#nav-toggle') && await page.isVisible('#sidebar'));
    await page.evaluate(() => { location.hash = '#/query'; });
    // ---- polish from screenshots ----
    await page.setViewportSize({ width: 1280, height: 560 }); await page.waitForTimeout(300);
    const navScroll = await page.evaluate(() => { const n = document.querySelector('#sidebar nav'); n.scrollTop = n.scrollHeight; const last = [...n.querySelectorAll('button')].pop().getBoundingClientRect(), box = n.getBoundingClientRect(); return { overflowY: getComputedStyle(n).overflowY, scrolls: n.scrollHeight > n.clientHeight, lastInside: last.bottom <= box.bottom + 1 && last.top >= box.top }; });
    ok('on a short window the navigation scrolls and its last entry is reachable', navScroll.overflowY === 'auto' && navScroll.scrolls && navScroll.lastInside, JSON.stringify(navScroll));
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.keyboard.press('Control+k'); await page.keyboard.type('o'); await page.waitForTimeout(200);
    ok('one letter in the palette never offers Sign out first', !/Sign out/.test(await page.locator('#palette-list [role=option]').first().innerText()) && !/Sign out/.test(await page.innerText('#palette-list')));
    await page.keyboard.press('Escape'); await page.keyboard.press('Control+k'); await page.keyboard.type('sign'); await page.waitForTimeout(200);
    ok('...but typing "sign" finds it', /Sign out/.test(await page.locator('#palette-list [role=option]').first().innerText()));
    await page.keyboard.press('Escape');
    ok('bare selects follow the theme (a bordered, themed control)', (await css('#sources-tenant', 'borderTopWidth')) !== '0px' && lum(await css('#sources-tenant', 'backgroundColor')) < 0.05);
    await page.setViewportSize({ width: 390, height: 844 }); await page.evaluate(() => { location.hash = '#/query'; }); await page.waitForTimeout(500);
    const labelBoxes = await page.evaluate(() => [...document.querySelectorAll('.panel.active .query-editor-label span')].filter(e => e.offsetParent !== null).map(e => { const r = e.getBoundingClientRect(); return [r.left, r.top, r.right, r.bottom]; }));
    const overlap = labelBoxes.some((a, i) => labelBoxes.some((b, j) => i < j && a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]));
    ok('on a phone the editor label and its hint never overlap', !overlap, JSON.stringify(labelBoxes));
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.evaluate(() => { location.hash = '#/sources'; }); await page.waitForTimeout(1200);
    ok('a one-table source says "1 container", not "1 containers"', !/\b1 containers\b/.test(await page.innerText('#sources-list')), (await page.innerText('#sources-list')).slice(0, 200));
    await page.evaluate(() => { location.hash = '#/query'; }); await page.waitForTimeout(300);
    // ---- a dead cookie falls back to the form; signing in must still work ---
    await page.context().addCookies([{ name: 'aikoql_session', value: 'dead', url: BASE, httpOnly: true, sameSite: 'Strict' }]);
    await page.reload(); await page.waitForSelector('#login-overlay', { state: 'visible', timeout: 10000 });
    await page.fill('#login-user', 'admin'); await page.fill('#login-pass', PW);
    await page.click('[data-click="doLogin"]'); await page.waitForSelector('#login-overlay', { state: 'hidden', timeout: 10000 }).catch(() => {});
    ok('sign in again over a stale session cookie', await page.isHidden('#login-overlay'), await page.innerText('#login-error').catch(() => ''));
    await page.click('button[data-panel="query"]');
    await page.evaluate(() => window.__cmSetValue('MATCH Company RETURN *'));
    const priorSessionRows = route => route.fulfill({contentType:'application/json', body:JSON.stringify({results:[
      {koid:'11111111111111111111111111111111', type_name:'Company', properties:{name:'prior session'}}
    ]})});
    await page.route(/\/api\/aikoql\?/, priorSessionRows);
    await page.click('[data-click="runQuery"]'); await page.waitForTimeout(500);
    await page.unroute(/\/api\/aikoql\?/, priorSessionRows);
    ok('a result exists before signing out', (await page.locator('#query-results tbody tr').count()) > 0);
    const signedOut = page.waitForResponse(r => r.url().endsWith('/api/logout'));
    const signedOutReload = page.waitForNavigation({waitUntil:'domcontentloaded', timeout:3000}).catch(() => null);
    await page.click('#user-badge');
    await signedOut; await signedOutReload;
    await page.waitForSelector('#login-overlay', {state:'visible', timeout:10000});
    ok('signing out clears the login credentials', await page.inputValue('#login-pass') === '' && await page.inputValue('#login-user') === '');
    await page.fill('#login-user', 'admin'); await page.fill('#login-pass', PW);
    await page.click('[data-click="doLogin"]');
    await page.waitForSelector('#login-overlay', {state:'hidden', timeout:10000});
    ok('a new session cannot see or export prior-session query rows', await page.evaluate(() =>
      document.getElementById('query-results').textContent === '' && lastResult === null));
    const startupGraphPage = await page.context().newPage();
    let releaseGraphTenants;
    await startupGraphPage.route('**/api/v1/tenants', route => { releaseGraphTenants = () => route.continue(); });
    await startupGraphPage.route('**/api/v1/list-documents', route => route.fulfill({contentType:'application/json', body:JSON.stringify({data:{documents:[{
      koid:'33333333333333333333333333333333', filename:'tenant-one.txt', tenant:'t1', mime_type:'text/plain',
      size_bytes:1, sha256:'a'.repeat(64), status:'extracted', graph:{status:'saved', manifest:{complete:true,kinds:{},gaps:[]}}
    }]}})}));
    await startupGraphPage.route(/\/api\/graph\?/, route => route.fulfill({contentType:'application/json', body:JSON.stringify({nodes:[],edges:[]})}));
    const startupGraphRequests = [];
    startupGraphPage.on('request', request => { if (/\/api\/graph\?/.test(request.url())) startupGraphRequests.push(request.url()); });
    await startupGraphPage.goto(BASE + '/studio#/documents');
    await startupGraphPage.waitForSelector('#documents-list [data-click="viewDocumentGraph"]', {timeout:10000});
    await startupGraphPage.click('#documents-list [data-click="viewDocumentGraph"]');
    ok('document Graph keeps its tenant before tenant-list bootstrap completes',
      await startupGraphPage.inputValue('#graph-tenant') === 't1'
      && startupGraphRequests.some(url => /[?&]document=33333333333333333333333333333333/.test(url) && /[?&]tenant=t1/.test(url)),
      JSON.stringify(startupGraphRequests));
    if (releaseGraphTenants) await releaseGraphTenants();
    await startupGraphPage.close();
    const staleOntologyPage = await page.context().newPage();
    staleOntologyPage.on('dialog', dialog => dialog.dismiss().catch(() => {}));
    await staleOntologyPage.goto(BASE + '/studio#/ontology');
    await staleOntologyPage.waitForSelector('#ontology-tenant option[value="acme"]', {state:'attached', timeout: 10000});
    await staleOntologyPage.selectOption('#ontology-tenant', 'acme');
    await staleOntologyPage.waitForFunction(() => /Ontology loaded/.test(document.querySelector('#ontology-status')?.innerText || ''));
    await staleOntologyPage.selectOption('#ontology-edit-item', '0');
    await staleOntologyPage.fill('#ontology-edit-class-description', 'Preserved draft after another write');
    const advancedForWrite = JSON.parse(await staleOntologyPage.inputValue('#ontology-yaml-input'));
    advancedForWrite.version += '-new-head';
    await staleOntologyPage.click('details:has(#ontology-yaml-input) summary');
    await staleOntologyPage.fill('#ontology-yaml-input', JSON.stringify(advancedForWrite));
    await staleOntologyPage.click('[data-click="saveOntology"]');
    await staleOntologyPage.waitForFunction(() => /Ontology changed/.test(document.querySelector('#ontology-status')?.innerText || ''), null, {timeout: 8000})
      .catch(async () => { throw new Error('post-write state: '+JSON.stringify({
        status: await staleOntologyPage.innerText('#ontology-status'),
        save: await staleOntologyPage.innerText('#ontology-save-msg'),
        write: await staleOntologyPage.innerText('#ontology-write-status'),
      })); });
    ok('declining post-write refresh clears stale ontology details while retaining the typed draft',
      await staleOntologyPage.inputValue('#ontology-edit-class-description') === 'Preserved draft after another write'
      && await staleOntologyPage.locator('#ontology-edit-publish').isDisabled()
      && (await staleOntologyPage.innerText('#ontology-classes')).trim() === ''
      && (await staleOntologyPage.innerText('#ontology-history')).trim() === ''
      && (await staleOntologyPage.innerText('#ontology-review-detail')).trim() === '');
    await staleOntologyPage.close();
    // Fabric uses the same Studio session and delegated controls. A newer catalog/query context
    // must win over a held response, and an HTTP 200 with bad JSON is never shown as executed.
    const fabricCatalog = {generated_at:'2026-01-01T00:00:00Z', counts:{total:1,usable:1},
      principal:{id:'admin',verified:true}, datasets:[{dataset_id:'LGD_DISTRICTS',manifest_status:'LOADED',usable:true}]};
    let releaseOldFabricCatalog, oldFabricCatalogStarted;
    const oldFabricCatalog = new Promise(resolve => { oldFabricCatalogStarted = resolve; });
    let fabricCatalogCalls = 0;
    const catalogRoute = route => {
      fabricCatalogCalls++;
      if (fabricCatalogCalls === 1) {
        releaseOldFabricCatalog = () => route.fulfill({contentType:'application/json', body:JSON.stringify({...fabricCatalog, note:'stale catalog'})});
        oldFabricCatalogStarted();
      } else route.fulfill({contentType:'application/json', body:JSON.stringify({...fabricCatalog, note:'current catalog'})});
    };
    await page.route('**/fabric/v1/catalog', catalogRoute);
    await page.click('button[data-panel="fabric"]');
    await Promise.race([oldFabricCatalog, sleep(10000).then(() => { throw new Error('Fabric catalog request never started'); })]);
    await page.click('[data-click="fabricLoadCatalog"]');
    await page.waitForFunction(() => document.getElementById('fabric-catalog').textContent.includes('current catalog'));
    await releaseOldFabricCatalog();
    await page.waitForTimeout(100);
    ok('Fabric catalog ignores a held older response', (await page.innerText('#fabric-catalog')).includes('current catalog') && !(await page.innerText('#fabric-catalog')).includes('stale catalog'));
    await screenshot('pr90-fabric-catalog', '#panel-fabric');
    await page.click('#fabric-catalog [data-click="fabricOpen"]');
    const refusedFabricPreview = route => route.fulfill({status:401, headers:{'X-Aikoql-Fabric-Upstream':'1','Content-Type':'application/json'}, body:JSON.stringify({error:'preview policy refused'})});
    await page.route('**/fabric/v1/sources/LGD_DISTRICTS/rows/stream*', refusedFabricPreview);
    await page.click('[data-click="fabricPreview"]');
    await page.waitForFunction(() => document.getElementById('fabric-preview').textContent.includes('Preview failed'));
    ok('Fabric preview upstream 401 does not end the Studio session', await page.isHidden('#login-overlay'));
    await page.unroute('**/fabric/v1/sources/LGD_DISTRICTS/rows/stream*', refusedFabricPreview);
    await page.unroute('**/fabric/v1/catalog', catalogRoute);
    const refusedFabricCatalog = route => route.fulfill({status:401, headers:{'X-Aikoql-Fabric-Upstream':'1','Content-Type':'application/json'}, body:JSON.stringify({error:'bridge assertion refused'})});
    await page.route('**/fabric/v1/catalog', refusedFabricCatalog);
    await page.click('[data-click="fabricLoadCatalog"]');
    await page.waitForFunction(() => document.getElementById('fabric-msg').textContent.includes('Unavailable'));
    ok('Fabric upstream 401 shows a bridge error without ending the Studio session',
      await page.isHidden('#login-overlay') && (await page.innerText('#fabric-catalog')).includes('bridge assertion refused'));
    await page.unroute('**/fabric/v1/catalog', refusedFabricCatalog);
    await page.route('**/fabric/v1/catalog', catalogRoute);
    await page.click('button[data-panel="fabric-query"]');
    await page.fill('#fabric-entity', 'District');
    await page.selectOption('#fabric-datasets', 'LGD_DISTRICTS');
    const malformedFabricQuery = route => route.fulfill({contentType:'application/json', body:'{broken'});
    await page.route('**/fabric/v1/query', malformedFabricQuery);
    await page.click('[data-click="fabricRunQuery"]');
    await page.waitForFunction(() => document.getElementById('fabric-query-msg').textContent.includes('Refused'));
    ok('Fabric malformed success response is refused, never shown as executed',
      !(await page.innerText('#fabric-query-msg')).includes('Executed') && (await page.innerText('#fabric-plan')).trim() === '');
    await page.unroute('**/fabric/v1/query', malformedFabricQuery);
    let releaseOldFabricQuery, oldFabricQueryStarted;
    const oldFabricQuery = new Promise(resolve => { oldFabricQueryStarted = resolve; });
    const heldFabricQuery = route => {
      releaseOldFabricQuery = () => route.fulfill({contentType:'application/json', body:JSON.stringify({policy:'stale',plan:{text:'stale plan'},result:{results:[]}})});
      oldFabricQueryStarted();
    };
    await page.route('**/fabric/v1/query', heldFabricQuery);
    await page.click('[data-click="fabricRunQuery"]');
    await Promise.race([oldFabricQuery, sleep(10000).then(() => { throw new Error('Fabric query request never started'); })]);
    await page.fill('#fabric-entity', 'NewDistrict');
    await releaseOldFabricQuery();
    await page.waitForTimeout(100);
    ok('editing a Fabric query invalidates its held response', !(await page.innerText('#fabric-query-msg')).includes('Executed') && !(await page.innerText('#fabric-plan')).includes('stale plan'));
    await page.unroute('**/fabric/v1/query', heldFabricQuery);
    await page.unroute('**/fabric/v1/catalog', catalogRoute);
    let releaseCatalogQuery, catalogQueryStarted;
    const catalogQuery = new Promise(resolve => { catalogQueryStarted = resolve; });
    const heldCatalogQuery = route => {
      releaseCatalogQuery = () => route.fulfill({contentType:'application/json', body:JSON.stringify({policy:'stale',plan:{text:'old dataset plan'},result:{results:[]}})});
      catalogQueryStarted();
    };
    await page.route('**/fabric/v1/query', heldCatalogQuery);
    await page.fill('#fabric-entity', 'District');
    await page.selectOption('#fabric-datasets', 'LGD_DISTRICTS');
    await page.click('[data-click="fabricRunQuery"]');
    await Promise.race([catalogQuery, sleep(10000).then(() => { throw new Error('Fabric query before catalog refresh never started'); })]);
    const changedCatalog = route => route.fulfill({contentType:'application/json', body:JSON.stringify({...fabricCatalog,
      datasets:[{dataset_id:'NEW_DATASET',manifest_status:'LOADED',usable:true}]})});
    await page.route('**/fabric/v1/catalog', changedCatalog);
    await page.evaluate(() => loadFabricCatalog());
    await page.waitForFunction(() => document.getElementById('fabric-datasets').textContent.includes('NEW_DATASET'));
    await releaseCatalogQuery();
    await page.waitForTimeout(100);
    ok('Fabric catalog refresh clears detail and invalidates a held query for the old dataset',
      (await page.innerText('#fabric-detail')).trim() === ''
      && !(await page.innerText('#fabric-query-msg')).includes('Executed')
      && !(await page.innerText('#fabric-plan')).includes('old dataset plan'));
    await page.unroute('**/fabric/v1/query', heldCatalogQuery);
    await page.unroute('**/fabric/v1/catalog', changedCatalog);
    const malformedCatalog = route => route.fulfill({contentType:'application/json', body:'{"datasets":[null]}'});
    await page.route('**/fabric/v1/catalog', malformedCatalog);
    await page.evaluate(() => { loadFabricCatalog(); });
    await page.waitForFunction(() => document.getElementById('fabric-msg').textContent.includes('Unavailable'));
    await page.click('[data-click="fabricRunQuery"]');
    ok('malformed Fabric catalog clears the cache and blocks a query',
      (await page.locator('#fabric-datasets option').count()) === 0
      && (await page.innerText('#fabric-query-msg')).includes('Load the Fabric catalog first'));
    await page.unroute('**/fabric/v1/catalog', malformedCatalog);
    await page.route('**/fabric/v1/catalog', changedCatalog);
    await page.evaluate(() => { loadFabricCatalog(); });
    await page.waitForFunction(() => document.getElementById('fabric-datasets').textContent.includes('NEW_DATASET'));
    await page.selectOption('#fabric-datasets', 'NEW_DATASET');
    const manyReasons = route => route.fulfill({status:403, contentType:'application/json',
      body:JSON.stringify({error:'refused', reasons:Array(5000).fill('one control failed'), unenforced:Array(5000).fill('one control')})});
    await page.route('**/fabric/v1/query', manyReasons);
    await page.click('[data-click="fabricRunQuery"]');
    await page.waitForFunction(() => document.getElementById('fabric-query-msg').textContent.includes('Refused'));
    ok('Fabric refusal caps repeated reasons and controls before DOM rendering',
      (await page.locator('#fabric-result .muted').count()) <= 45
      && (await page.innerText('#fabric-result')).length < 10000);
    await page.unroute('**/fabric/v1/query', manyReasons);
    await page.unroute('**/fabric/v1/catalog', changedCatalog);
    let releaseFirstRefresh, releaseSecondRefresh, firstRefreshStarted, secondRefreshStarted;
    const firstRefresh = new Promise(resolve => { firstRefreshStarted = resolve; });
    const secondRefresh = new Promise(resolve => { secondRefreshStarted = resolve; });
    let refreshCalls = 0;
    const heldRefresh = route => {
      refreshCalls++;
      const release = () => route.fulfill({contentType:'application/json', body:JSON.stringify({...fabricCatalog,
        datasets:[{dataset_id:'NEW_DATASET',manifest_status:'LOADED',usable:true}]})});
      if (refreshCalls === 1) { releaseFirstRefresh = release; firstRefreshStarted(); }
      else { releaseSecondRefresh = release; secondRefreshStarted(); }
    };
    await page.route('**/fabric/v1/catalog', heldRefresh);
    await page.selectOption('#fabric-datasets', 'NEW_DATASET');
    await page.evaluate(() => { loadFabricCatalog(); });
    await Promise.race([firstRefresh, sleep(10000).then(() => { throw new Error('first Fabric refresh never started'); })]);
    await page.evaluate(() => { loadFabricCatalog(); });
    await Promise.race([secondRefresh, sleep(10000).then(() => { throw new Error('second Fabric refresh never started'); })]);
    await page.click('[data-click="fabricRunQuery"]');
    ok('Fabric query is unavailable while a catalog refresh is held',
      (await page.innerText('#fabric-query-msg')).includes('Load the Fabric catalog first'));
    await releaseSecondRefresh();
    await page.waitForFunction(() => document.getElementById('fabric-datasets').options.length === 1);
    await releaseFirstRefresh();
    ok('overlapping Fabric refreshes retain a selected dataset',
      await page.locator('#fabric-datasets option:checked').count() === 1);
    await page.unroute('**/fabric/v1/catalog', heldRefresh);
    const malformedRows = route => route.fulfill({contentType:'application/json', body:JSON.stringify({plan:'bad',result:{results:[null]},unenforced:[]})});
    await page.route('**/fabric/v1/query', malformedRows);
    await page.click('[data-click="fabricRunQuery"]');
    await page.waitForFunction(() => document.getElementById('fabric-query-msg').textContent.includes('Refused'));
    ok('Fabric malformed plan and row are refused before Executed',
      !(await page.innerText('#fabric-query-msg')).includes('Executed'));
    await page.unroute('**/fabric/v1/query', malformedRows);
    const wideRows = Array.from({length:201}, (_, i) => {
      const row = {row_id:i};
      for (let c = 0; c < 101; c++) row['column_' + c] = c;
      return row;
    });
    const wideQuery = route => route.fulfill({contentType:'application/json',
      body:JSON.stringify({policy:'allowed',plan:{text:'bounded display'},result:{results:wideRows},unenforced:[]})});
    await page.route('**/fabric/v1/query', wideQuery);
    await page.click('[data-click="fabricRunQuery"]');
    await page.waitForFunction(() => document.getElementById('fabric-query-msg').textContent.includes('Executed'));
    ok('Fabric accepts a valid large answer while capping displayed rows and columns',
      (await page.innerText('#fabric-result')).includes('201 row(s)')
      && (await page.locator('#fabric-result table thead th').count()) <= 100
      && (await page.locator('#fabric-result table tbody tr').count()) === 200);
    await page.unroute('**/fabric/v1/query', wideQuery);
    await page.route('**/fabric/v1/catalog', changedCatalog);
    await page.click('button[data-panel="fabric"]');
    await page.click('#fabric-catalog [data-click="fabricOpen"]');
    const newlinePreview = route => route.fulfill({contentType:'text/plain',
      body:JSON.stringify({event:'source', snapshot_id:'bounded'}) + '\n' + '\n'.repeat(1000000)});
    await page.route('**/fabric/v1/sources/NEW_DATASET/rows/stream*', newlinePreview);
    await page.click('[data-click="fabricPreview"]');
    await page.waitForFunction(() => document.getElementById('fabric-preview').textContent.includes('Preview failed'));
    ok('Fabric preview refuses a stream beyond its bounded parser budget',
      (await page.innerText('#fabric-preview')).includes('display budget'));
    await page.unroute('**/fabric/v1/sources/NEW_DATASET/rows/stream*', newlinePreview);
    const malformedPreview = route => route.fulfill({contentType:'text/plain', body:'garbage\n'});
    await page.route('**/fabric/v1/sources/NEW_DATASET/rows/stream*', malformedPreview);
    await page.click('[data-click="fabricPreview"]');
    await page.waitForFunction(() => document.getElementById('fabric-preview').textContent.includes('Preview failed'));
    ok('Fabric malformed preview is an error rather than an empty result',
      !(await page.innerText('#fabric-preview')).includes('0 row(s)'));
    await page.unroute('**/fabric/v1/sources/NEW_DATASET/rows/stream*', malformedPreview);
    const emptySourcePreview = route => route.fulfill({contentType:'text/plain', body:'{"event":"source"}\n'});
    await page.route('**/fabric/v1/sources/NEW_DATASET/rows/stream*', emptySourcePreview);
    await page.click('[data-click="fabricPreview"]');
    await page.waitForFunction(() => document.getElementById('fabric-preview').textContent.includes('Preview failed'));
    ok('Fabric source envelope without a snapshot is refused',
      !(await page.innerText('#fabric-preview')).includes('0 row(s)'));
    await page.unroute('**/fabric/v1/sources/NEW_DATASET/rows/stream*', emptySourcePreview);
    const emptyErrorPreview = route => route.fulfill({contentType:'text/plain', body:'{"event":"error"}\n'});
    await page.route('**/fabric/v1/sources/NEW_DATASET/rows/stream*', emptyErrorPreview);
    await page.click('[data-click="fabricPreview"]');
    await page.waitForFunction(() => document.getElementById('fabric-preview').textContent.includes('Source preview refused'));
    ok('Fabric error event without a message is still a refusal',
      !(await page.innerText('#fabric-preview')).includes('0 row(s)'));
    await page.unroute('**/fabric/v1/sources/NEW_DATASET/rows/stream*', emptyErrorPreview);
    await page.unroute('**/fabric/v1/catalog', changedCatalog);
    const ssoPage = await page.context().newPage();
    await ssoPage.goto(BASE + '/studio');
    const handoff = await ssoPage.evaluate(() => {
      const marker = document.createElement('button'); marker.dataset.ssoButton = '1'; document.body.append(marker);
      history.replaceState(null, '', '?token=old-query-token&user=old-user#token=handoff-secret&user=sso-user');
      window.dispatchEvent(new Event('load'));
      return {hash: location.hash, search: location.search, token: authToken};
    });
    ok('SSO hand-off removes replayable URL credentials before opening Studio',
      handoff.hash === '#/query' && !/token|user/.test(handoff.search) && handoff.token === 'handoff-secret', JSON.stringify(handoff));
    await ssoPage.close();
  } finally {
    await cleanup();
  }
}

main().then(() => {
  const failed = results.filter(r => r[0] === 'FAIL');
  for (const r of results) console.log(r[0], '-', r[1], r[2] ? `  [${r[2].slice(0, 220)}]` : '');
  console.log(`\n${results.length - failed.length}/${results.length} passed`);
  process.exit(failed.length ? 1 : 0);
}).catch(e => {
  for (const r of results.slice(-20)) console.error(r[0], '-', r[1], r[2] ? ` [${r[2].slice(0, 220)}]` : '');
  console.error('HARNESS ERROR:', e); process.exit(1);
});
