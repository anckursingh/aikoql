#!/usr/bin/env node
'use strict';

const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs/promises');
const { existsSync } = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { setTimeout: sleep } = require('node:timers/promises');

const root = path.resolve(__dirname, '../../..');
const binary = process.env.AIKOQL_BIN || path.join(root, 'target/debug/aikoql');
const chrome = [
  process.env.CHROME_BIN,
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  '/usr/bin/google-chrome',
  '/usr/bin/chromium',
  '/usr/bin/chromium-browser',
].find(candidate => candidate && existsSync(candidate));

function skip(reason) {
  console.log(`SKIP: ${reason}`);
  process.exit(77);
}

if (!existsSync(binary)) skip(`no server binary at ${binary} (cargo build -p aikoql)`);
if (!chrome) skip('no Chrome/Chromium found (set CHROME_BIN)');

let chromium;
try {
  ({ chromium } = require('playwright-core'));
} catch (error) {
  if (error.code !== 'MODULE_NOT_FOUND') throw error;
  skip('playwright-core not installed (cd tests/e2e/studio && npm ci)');
}

async function freePort() {
  const listener = net.createServer();
  listener.listen(0, '127.0.0.1');
  await once(listener, 'listening');
  const { port } = listener.address();
  listener.close();
  await once(listener, 'close');
  return port;
}

async function assertAppearance(page, scheme) {
  const expectedAccent = scheme === 'light' ? '#07683c' : '#3ecf8e';
  await page.waitForFunction(({ scheme, expectedAccent }) => {
    const styles = getComputedStyle(document.documentElement);
    return styles.colorScheme === scheme &&
      styles.getPropertyValue('--accent').trim() === expectedAccent;
  }, { scheme, expectedAccent });
}

async function main() {
  const port = await freePort();
  const base = `http://127.0.0.1:${port}`;
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'aikoql-studio-next-e2e-'));
  const password = 'studio-next-e2e-password';
  const server = spawn(binary, ['serve', '--metrics-addr', `127.0.0.1:${port}`, path.join(dir, 'db')], {
    env: { ...process.env, AIKOQL_ADMIN_PASSWORD: password, AIKOQL_MODEL_DIR: path.join(dir, 'no-models'), AIKOQL_PROJECT_ORG: 'studio-test' },
    stdio: 'ignore',
  });
  const serverExited = once(server, 'exit');
  let browser;
  try {
    let ready = false;
    for (let attempt = 0; attempt < 120; attempt++) {
      if (await fetch(base + '/health').then(response => response.ok, () => false)) {
        ready = true;
        break;
      }
      if (server.exitCode !== null) break;
      await sleep(500);
    }
    assert.ok(ready, 'local Studio server did not become healthy');

    browser = await chromium.launch({ executablePath: chrome, headless: true });
    const page = await browser.newPage({ colorScheme: 'dark', viewport: { width: 1440, height: 900 } });
    await page.addInitScript(() => {
      window.studioCspViolations = [];
      document.addEventListener('securitypolicyviolation', event => {
        window.studioCspViolations.push(event.violatedDirective);
      });
    });

    const response = await page.goto(base + '/studio');
    assert.equal(response.status(), 200);
    assert.match(response.headers()['content-security-policy'], /script-src 'self';/);
    await assertAppearance(page, 'dark');
    await page.emulateMedia({ colorScheme: 'light' });
    await assertAppearance(page, 'light');

    await page.getByLabel('Username').fill('admin');
    await page.getByLabel('Password').fill(password);
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await page.getByRole('button', { name: 'Run', exact: true }).waitFor();
    assert.equal(await page.getByLabel('Active tenant').locator('option:checked').innerText(), 'studio-test');

    await page.getByTitle('Theme: auto').click();
    await page.emulateMedia({ colorScheme: 'dark' });
    await assertAppearance(page, 'light');
    await page.reload();
    await page.getByTitle('Theme: light').waitFor();
    await assertAppearance(page, 'light');

    await page.getByRole('button', { name: 'Agent Memory', exact: true }).click();
    const benchmark = page.locator('details').filter({ hasText: 'Cloud memory benchmark' });
    const benchmarkSummary = benchmark.locator('summary');
    await benchmarkSummary.waitFor();
    await benchmarkSummary.getByText('75% fewer total input tokens').waitFor();
    assert.match(await benchmarkSummary.innerText(), /75% fewer total input tokens.*on-demand AIKOQL MCP/);
    await benchmarkSummary.press('Enter');
    const benchmarkTable = benchmark.getByRole('table', { name: 'Codex recall benchmark results' });
    await benchmarkTable.waitFor();
    assert.equal(await benchmarkTable.getByRole('row').count(), 6);
    assert.match(await benchmarkTable.getByRole('row', { name: /Cloud memory prefetched/ }).innerText(), /151,346\s+90,162/);
    const manifestLink = benchmark.getByRole('link', { name: 'Benchmark manifest (JSON)' });
    assert.equal(await manifestLink.count(), 1);
    const href = await manifestLink.getAttribute('href');
    const manifestResponse = await fetch(new URL(href, base));
    assert.equal(manifestResponse.status, 200);
    assert.match(manifestResponse.headers.get('content-type'), /application\/json/);
    const manifest = await manifestResponse.json();
    assert.equal(manifest.version, 1);
    assert.equal(manifest.corpus.length, 20);
    assert.equal(manifest.questions.held_out.length, 9);
    const completeAttempts = manifest.attempts.filter(({ exit }) => exit === 0);
    assert.equal(completeAttempts.length, 45);
    assert.equal(manifest.attempts.filter(({ exit }) => exit === 124).length, 1);
    for (const [arm, label] of Object.entries(manifest.arms)) {
      const completed = completeAttempts.filter(row => row.arm === arm);
      assert.equal(completed.length, 9);
      const scored = completed.filter(row => row.answer_correct &&
        row.expected.sources.every(source => row.actual.sources.includes(source))).length;
      const input = completed.reduce((sum, row) => sum + row.usage.input_tokens, 0);
      const uncached = completed.reduce((sum, row) => sum + row.usage.input_tokens - row.usage.cached_input_tokens, 0);
      const elapsed = completed.map(row => row.seconds).sort((a, b) => a - b)[4];
      const display = benchmarkTable.getByRole('row', { name: new RegExp(label) });
      assert.deepEqual(await display.getByRole('cell').allTextContents(), [
        `${scored}/9`, input.toLocaleString('en-US'), uncached.toLocaleString('en-US'), `${elapsed.toFixed(2)} s`,
      ]);
    }
    await benchmarkSummary.press('Space');
    assert.equal(await benchmarkTable.isVisible(), false);

    const alternate = structuredClone(manifest);
    for (const row of alternate.attempts) {
      if (row.arm === 'cloud_prefetch') row.usage.input_tokens *= 2;
    }
    await page.route('**/studio-next/agent-memory-benchmark-2026-12-31.json', route =>
      route.fulfill({ json: alternate }));
    await page.reload();
    await page.getByRole('button', { name: 'Agent Memory', exact: true }).click();
    await benchmarkSummary.getByText('49% fewer total input tokens').waitFor();

    const date = page.getByLabel('AS_OF date and time (UTC)');
    await date.waitFor();
    assert.equal(await date.evaluate(input => getComputedStyle(input).colorScheme), 'light');

    await page.emulateMedia({ colorScheme: 'light' });
    await page.getByTitle('Theme: light').click();
    await assertAppearance(page, 'dark');
    assert.equal(await date.evaluate(input => getComputedStyle(input).colorScheme), 'dark');

    await page.getByTitle('Theme: dark').click();
    await assertAppearance(page, 'light');
    assert.deepEqual(await page.evaluate(() => window.studioCspViolations), []);

    console.log('PASS: Studio Next sign-in, system appearance, saved overrides, native date controls, and CSP');
  } finally {
    try {
      await browser?.close();
    } finally {
      server.kill();
      await serverExited;
      await fs.rm(dir, { recursive: true, force: true });
    }
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
