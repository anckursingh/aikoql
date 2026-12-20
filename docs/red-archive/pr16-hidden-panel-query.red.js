#!/usr/bin/env node
// Historical RED replay of the committed Studio function before tenant invalidation.
// The production Chrome regression is in tests/e2e/studio/run.js.
const assert = require('assert');
const { execFileSync } = require('child_process');
const vm = require('vm');
const source = execFileSync('git', ['show', '0ea25ff7:crates/services/api/mcp/assets/studio/app.js'], {encoding: 'utf8'});
const queryUrl = source.slice(source.indexOf('function queryUrl('), source.indexOf('// S-8 (POC-4)'));
const runQuery = source.slice(source.indexOf('async function runQuery()'), source.indexOf('window.runQuery ='));
const elements = {
  'query-tenant': {value: 'tenant-a'},
  'query-raw': {checked: false},
  'query-results': {innerHTML: ''},
};
let release;
const context = {
  document: {getElementById: id => elements[id]},
  window: {__cmGetValue: () => 'MATCH Thing RETURN *'},
  api: () => new Promise(resolve => { release = resolve; }),
  performance: {now: () => 0},
  pushHistory: () => {},
  queryErrorHtml: () => '',
  esc: x => String(x),
};
vm.runInNewContext(queryUrl + runQuery + '; globalThis.runQuery = runQuery;', context);
(async () => {
  const pending = context.runQuery();
  elements['query-tenant'].value = 'tenant-b';
  release({results: []});
  await pending;
  assert.strictEqual(elements['query-results'].innerHTML, '', 'the old tenant response repainted Query under the new tenant');
})().catch(error => { console.error(error); process.exitCode = 1; });
