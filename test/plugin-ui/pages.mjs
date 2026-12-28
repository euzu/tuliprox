// Exercises the converted plugin pages (template, Sports Enricher, Matchday)
// in headless Chrome against a fake host: the bridge handshake and rpc
// answers with realistic data. Checks behaviour, not only presence.
// Usage: node test/plugin-ui/pages.mjs [web dir] [screenshot dir] [plugins dir] [--screenshots-only]
// With --screenshots-only it only takes the pictures, so it can run against
// the old pages from another checkout passed as the plugins dir.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { check, openBrowser, sleep, until } from '../browser/browser.mjs';
import { applyTheme, readTheme, startFrameServer } from './server.mjs';

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(scriptDir, '../..');
const screenshotsOnly = process.argv.includes('--screenshots-only');
const positional = process.argv.slice(2).filter((arg) => arg !== '--screenshots-only');
const webDir = path.resolve(positional[0] ?? path.join(repoRoot, 'frontend/dist'));
const shotDir = positional[1]
  ? path.resolve(positional[1])
  : (screenshotsOnly ? path.resolve(process.cwd(), 'screenshots/plugin-pages') : undefined);
const pluginsDir = path.resolve(positional[2] ?? path.join(repoRoot, 'plugins'));

const NOW = Math.floor(Date.now() / 1000);
const TREES = {
  template: 'examples/template',
  sports: 'examples/sports-enricher',
  matchday: 'integrations/matchday',
  // The EPG overlay gets its own prefix, so its bridge stub can carry the
  // slot context the guide stub does not have.
  overlay: 'examples/sports-enricher',
};
const CTYPES = {
  html: 'text/html; charset=utf-8', css: 'text/css; charset=utf-8',
  js: 'text/javascript; charset=utf-8', json: 'application/json',
  woff: 'font/woff', woff2: 'font/woff2', svg: 'image/svg+xml',
  png: 'image/png', jpg: 'image/jpeg', gif: 'image/gif', txt: 'text/plain; charset=utf-8',
};

function readLocale(tree, lang) {
  const file = path.join(pluginsDir, TREES[tree], 'ui/locales', `${lang}.json`);
  return fs.existsSync(file) ? JSON.parse(fs.readFileSync(file, 'utf8')) : {};
}

function sportsData() {
  const fixture = (extra) => Object.assign({
    duration_min: 120, venue: '', round: '', broadcasters: [], home_logo: '', away_logo: '', stats: {},
  }, extra);
  return {
    'get-fixtures': {
      now: NOW, configured: true, refreshed_at: NOW - 3600, calls_today: 7,
      leagues: [
        { id: 'epl', name: 'Premier League', sport: 'football', fixtures: 2 },
        { id: 'nba', name: 'NBA', sport: 'basketball', fixtures: 1 },
      ],
      fixtures: [
        fixture({ id: 'f2', league: 'nba', sport: 'basketball', home: 'Lakers', away: 'Celtics', kickoff: NOW + 3600, venue: 'Crypto.com Arena', league_name: 'NBA', title: 'Lakers vs Celtics' }),
        fixture({ id: 'f1', league: 'epl', sport: 'football', home: 'Liverpool', away: 'Arsenal', kickoff: NOW + 7200, venue: 'Anfield', broadcasters: ['sky.pl'], stats: { home_form: 'W W D', away_form: 'W L W' }, league_name: 'Premier League', title: 'Liverpool vs Arsenal' }),
        fixture({ id: 'f3', league: 'epl', sport: 'football', home: 'Chelsea', away: 'Tottenham', kickoff: NOW - 1800, duration_min: 180, venue: 'Stamford Bridge', league_name: 'Premier League', title: 'Chelsea vs Tottenham' }),
      ],
      last_update: { at: NOW - 600, state: 'ok', channels: 10, sport_channels: 12, regrouped: 8, programmes_added: 5, vod_enriched: 2 },
    },
  };
}

function sportsEmpty() {
  const data = sportsData()['get-fixtures'];
  return { 'get-fixtures': Object.assign({}, data, { fixtures: [], leagues: data.leagues.map((l) => Object.assign({}, l, { fixtures: 0 })) }) };
}

function matchdayData() {
  const team = (id, name, league) => ({ id: id, provider: 'espn', name: name, league: league });
  return {
    'get-match-report': {
      now: NOW, truncated: false,
      inputs: [{
        input: 'provider-a', generated_at: NOW - 300,
        counts: { total: 3, matched: 1, failed: 1, filtered: 0, excluded: 1 },
        streams: [
          { stream_key: 'k1', stream_name: 'Liverpool vs Arsenal', group: 'Live Sport', category: 'matched', event: { id: 'ev1', league: 'eng.1', name: 'Liverpool vs Arsenal', start_unix: NOW + 7200 }, confidence: 0.95 },
          { stream_key: 'k2', stream_name: 'Unknown Match XYZ', group: 'Live Sport', category: 'failed', reason: 'no matching event', confidence: 0 },
          { stream_key: 'k3', stream_name: 'Old Game Replay', group: 'Live Sport', category: 'excluded', reason: 'event finished', confidence: 0 },
        ],
      }],
    },
    'get-events': {
      now: NOW, timezone: 'Europe/Berlin', from: '2026-12-27', to: '2026-12-29',
      leagues: ['eng.1', 'nfl'], truncated: false, missing_days: [],
      events: [
        { id: 'ev1', league: 'eng.1', league_name: 'Premier League', sport: 'soccer', name: 'Liverpool vs Arsenal', short_name: 'LIV ARS', start_unix: NOW + 7200, stop_unix: NOW + 14400, home: team('h1', 'Liverpool', 'eng.1'), away: team('a1', 'Arsenal', 'eng.1'), status: { state: 'scheduled' }, venue: { name: 'Anfield' }, broadcasts: [{ name: 'Sky Sports' }] },
        { id: 'ev2', league: 'nfl', league_name: 'NFL', sport: 'american-football', name: 'Lions vs Bears', short_name: 'DET CHI', start_unix: NOW + 5400, stop_unix: NOW + 16200, home: team('h2', 'Bears', 'nfl'), away: team('a2', 'Lions', 'nfl'), status: { state: 'live' }, venue: { name: 'Ford Field' }, broadcasts: [{ name: 'FOX' }] },
      ],
    },
    'get-channels': {
      now: NOW, truncated: false,
      bindings: [{
        kind: 'target', name: 'Main TV', updated_at: NOW - 600, total: 1,
        channels: [{
          id: 'ch1', event_id: 'ev1', name: 'Liverpool vs Arsenal', group: 'Football | Premier League',
          number: 401, create_at_unix: NOW - 3600, delete_at_unix: NOW + 18000,
          members: [{ stream_key: 'k1', input: 'provider-a', name: 'Liverpool vs Arsenal', url: 'http://example.invalid/k1' }],
        }],
      }],
    },
    'list-aliases': { count: 1, truncated: false, aliases: [{ alias: 'Lpool', team_name: 'Liverpool', league: 'eng.1' }] },
  };
}

function matchdayEmpty() {
  const data = matchdayData();
  return {
    'get-match-report': { now: NOW, truncated: false, inputs: [] },
    'get-events': Object.assign({}, data['get-events'], { events: [] }),
    'get-channels': { now: NOW, truncated: false, bindings: [] },
    'list-aliases': { count: 0, truncated: false, aliases: [] },
  };
}

// The bridge stub: ready at once, rpc answered from the data above. The test
// switches `window.__rpcMode` between full, empty and error, and reads the
// recorded calls and toasts back.
function bridgeStub(config) {
  return `(function () {
  'use strict';
  var DATA = ${JSON.stringify(config.data)};
  var EMPTY = ${JSON.stringify(config.empty)};
  var READS = ${JSON.stringify(config.reads)};
  var state = {
    pluginId: ${JSON.stringify(config.pluginId)}, slot: ${JSON.stringify(config.slot)},
    locale: ${JSON.stringify(config.locale || 'en')}, dir: 'ltr',
    strings: ${JSON.stringify(config.strings)}, context: ${JSON.stringify(config.context ?? null)},
  };
  var listeners = { init: [], locale: [], theme: [], context: [] };
  window.__rpcCalls = [];
  window.__toasts = [];
  window.__rpcMode = new URLSearchParams(location.search).get('mode') || 'full';
  window.__fakeLocale = function (locale, strings, dir) {
    state.locale = locale; state.strings = strings; state.dir = dir;
    document.documentElement.setAttribute('lang', locale);
    document.documentElement.setAttribute('dir', dir);
    listeners.locale.slice().forEach(function (cb) { cb(); });
  };
  function t(key, params) {
    var text = Object.prototype.hasOwnProperty.call(state.strings, key) ? state.strings[key] : key;
    if (!params) return text;
    return text.replace(/\\{([A-Za-z0-9_.-]+)\\}/g, function (whole, name) {
      return Object.prototype.hasOwnProperty.call(params, name) ? String(params[name]) : whole;
    });
  }
  var api = {
    ready: Promise.resolve(),
    get pluginId() { return state.pluginId; },
    get slot() { return state.slot; },
    get locale() { return state.locale; },
    get dir() { return state.dir; },
    get theme() { return {}; },
    get context() { return state.context; },
    rpc: function (method, payload) {
      window.__rpcCalls.push({ method: method, payload: payload === undefined ? null : payload });
      if (window.__rpcMode === 'error' && READS.indexOf(method) >= 0) {
        return Promise.reject({ status: 502, error: 'fake rpc failure' });
      }
      var table = window.__rpcMode === 'empty' ? EMPTY : DATA;
      return Promise.resolve(Object.prototype.hasOwnProperty.call(table, method) ? table[method] : {});
    },
    toast: function (severity, message) { window.__toasts.push({ severity: severity, message: String(message) }); },
    t: t,
    resize: function () {},
    on: function (event, callback) {
      if (!listeners[event]) return function () {};
      listeners[event].push(callback);
      return function () {
        var at = listeners[event].indexOf(callback);
        if (at >= 0) listeners[event].splice(at, 1);
      };
    },
  };
  document.documentElement.setAttribute('lang', state.locale);
  Object.defineProperty(window, 'tuliprox', { value: Object.freeze(api), enumerable: true });
})();`;
}

const stubs = {
  template: bridgeStub({
    pluginId: 'demo-plugin', slot: 'menu', strings: readLocale('template', 'en'),
    data: {}, empty: {}, reads: [],
  }),
  sports: bridgeStub({
    pluginId: 'sports-enricher', slot: 'menu', strings: readLocale('sports', 'en'),
    data: sportsData(), empty: sportsEmpty(), reads: ['get-fixtures'],
  }),
  matchday: bridgeStub({
    pluginId: 'matchday', slot: 'menu', strings: readLocale('matchday', 'en'),
    data: matchdayData(), empty: matchdayEmpty(),
    reads: ['get-match-report', 'get-events', 'get-channels', 'list-aliases'],
  }),
};
// The overlay page gets its own context: a focused programme of the fixture.
stubs.overlay = bridgeStub({
  pluginId: 'sports-enricher', slot: 'epg-overlay', strings: readLocale('sports', 'en'),
  data: sportsData(), empty: sportsEmpty(), reads: ['get-fixtures'],
  context: {
    channel: { virtualId: 42, name: 'Sky Sports', title: '', group: '', itemType: 'live', epgChannelId: 'sky.pl' },
    programme: { title: 'Liverpool vs Arsenal', start: NOW + 7200, stop: NOW + 14400 },
  },
});

function startPagesServer() {
  let styles = null;
  try {
    styles = fs.readdirSync(webDir).find((name) => /^main-.*\.css$/.test(name)) ?? null;
  } catch (ignored) {
    styles = null;
  }
  check(styles || screenshotsOnly, `no styles of the web UI in ${webDir}`);
  const pages = new Map([
    ['/theme.html', '<!doctype html><html><head><link rel="stylesheet" href="main.css"></head><body></body></html>'],
  ]);
  const fileFor = (pathname) => {
    if (pathname === '/main.css' && styles) return [path.join(webDir, styles), CTYPES.css];
    const match = /^\/(template|sports|matchday|overlay)\/ui\/(.+)$/.exec(pathname);
    if (!match) return null;
    const rel = match[2];
    if (rel.startsWith('_sdk/')) {
      const sdk = {
        'ui.css': [path.join(repoRoot, 'backend/app/src/api/endpoints/plugin_ui.css'), CTYPES.css],
        'ui.js': [path.join(repoRoot, 'backend/app/src/api/endpoints/plugin_ui.js'), CTYPES.js],
        'montserrat-regular.woff': [path.join(repoRoot, 'frontend/public/assets/fonts/montserrat-regular.woff'), CTYPES.woff],
      };
      return sdk[rel.slice(5)] ?? null;
    }
    if (rel.split('/').includes('..')) return null;
    const ext = path.extname(rel).slice(1).toLowerCase();
    return [path.join(pluginsDir, TREES[match[1]], 'ui', rel), CTYPES[ext] ?? 'application/octet-stream'];
  };
  const bridgeFor = (pathname) => {
    const match = /^\/(template|sports|matchday|overlay)\/ui\/_sdk\/bridge\.js$/.exec(pathname);
    return match ? stubs[match[1]] : null;
  };
  return startFrameServer(repoRoot, { pages, bridgeFor, fileFor });
}

const URLS = {
  template: '/template/ui/menu.html',
  guide: '/sports/ui/sports-guide.html',
  tile: '/sports/ui/sports-tile.html',
  overlay: '/overlay/ui/epg-overlay.html',
  matchday: '/matchday/ui/menu.html',
};

function snapshot(page, server) {
  return { errors: page.errors.length, missing: server.missing.length, console: page.consoleLog.length };
}

function checkClean(page, server, snap, label) {
  const errors = page.errors.slice(snap.errors);
  check(errors.length === 0, `${label}: errors on the page: ${errors.join(', ')}`);
  const missing = server.missing.slice(snap.missing);
  check(missing.length === 0, `${label}: failed requests: ${missing.join(', ')}`);
  const policy = page.consoleLog.slice(snap.console)
    .filter((line) => /Content Security Policy|Refused to|violates|Failed to load resource/i.test(line));
  check(policy.length === 0, `${label}: policy violations in the console: ${policy.join(', ')}`);
}

async function goto(page, server, url) {
  const snap = snapshot(page, server);
  await page.send('Page.navigate', { url });
  await until('the page loads', () => page.run(`document.readyState === 'complete'`));
  return snap;
}

async function textNow(page, selector) {
  return page.run(`document.querySelector(${JSON.stringify(selector)})?.textContent ?? ''`);
}

async function waitText(page, selector, needle) {
  await until(`"${needle}" shows on ${selector}`, async () => (await textNow(page, selector)).includes(needle));
}

async function rpcCount(page, method) {
  return page.run(`window.__rpcCalls.filter((call) => call.method === ${JSON.stringify(method)}).length`);
}

async function emitLocale(page, tree, lang) {
  await page.run(`window.__fakeLocale(${JSON.stringify(lang)}, ${JSON.stringify(readLocale(tree, lang))}, 'ltr')`);
  await sleep(300);
}

async function clickElement(page, expression) {
  const at = await page.run(`(() => { const node = ${expression};
    node.scrollIntoView({ block: 'center' }); const r = node.getBoundingClientRect();
    return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; })()`);
  await page.mouseClick(at.x, at.y);
}

async function clickHostButton(page, hostId) {
  await clickElement(page, `document.getElementById(${JSON.stringify(hostId)}).querySelector('button') ?? document.getElementById(${JSON.stringify(hostId)})`);
}

// Opens a tp-select by keyboard and picks the option whose text matches.
async function pickOption(page, hostId, labelIncludes) {
  await page.run(`document.getElementById(${JSON.stringify(hostId)}).focus()`);
  await page.key('ArrowDown');
  await sleep(200);
  for (let step = 0; step < 6; step += 1) {
    const focused = await page.run(`document.activeElement.textContent || ''`);
    if (focused.includes(labelIncludes)) break;
    await page.key('ArrowDown');
    await sleep(100);
  }
  await page.key('Enter');
  await sleep(250);
  return page.run(`document.getElementById(${JSON.stringify(hostId)}).value`);
}

async function checkNativeScan(page, label) {
  const offenders = await page.run(`[...document.querySelectorAll('button, input, select, textarea')]
    .filter((node) => !node.closest('tp-button, tp-icon-button, tp-input, tp-select, tp-checkbox, tp-tabs, tp-dialog'))
    .map((node) => node.tagName + (node.id ? '#' + node.id : ''))`);
  check(offenders.length === 0, `${label}: native controls outside the kit elements: ${offenders.join(', ')}`);
}

async function checkTemplate(page, server) {
  const snap = await goto(page, server, `${server.url}${URLS.template}`);
  await waitText(page, '#title', 'My plugin');
  await emitLocale(page, 'template', 'de');
  const deLabel = await page.run(`document.getElementById('toast').getAttribute('label')`);
  check(deLabel === readLocale('template', 'de')['menu.show_toast'],
    `template: a locale change updates the button label, got ${deLabel}`);
  await emitLocale(page, 'template', 'en');
  await clickHostButton(page, 'toast');
  await until('the toast is sent', async () => (await page.run(`window.__toasts.length`)) === 1);
  const toast = await page.run(`window.__toasts[0]`);
  check(toast.severity === 'success' && toast.message === 'Hello from my plugin',
    `template: the button sends the toast, got ${JSON.stringify(toast)}`);
  await checkNativeScan(page, 'template');
  checkClean(page, server, snap, 'template');
}

async function checkGuide(page, server) {
  const snap = await goto(page, server, `${server.url}${URLS.guide}`);
  await waitText(page, '#body', 'Liverpool vs Arsenal');
  check(await page.run(`!!document.querySelector('#table.tp__table__table')
    && !!document.querySelector('#table-wrap .tp__table__container table')`),
  'sports guide: the table sits in tp-table');
  await checkNativeScan(page, 'sports guide');
  await emitLocale(page, 'sports', 'de');
  const deLeague = await page.run(`document.getElementById('league').getAttribute('label')`);
  check(deLeague === readLocale('sports', 'de')['guide.league'],
    `sports guide: a locale change updates the select label, got ${deLeague}`);
  const deSelected = await page.run(`document.querySelector('#league .tp__select__selected').textContent`);
  check(deSelected === readLocale('sports', 'de')['guide.all_leagues'],
    `sports guide: a locale change updates the shown option, got ${deSelected}`);
  await emitLocale(page, 'sports', 'en');
  const value = await pickOption(page, 'league', 'NBA');
  check(value === 'nba', `sports guide: the league pick sets the value, got ${value}`);
  const filtered = await textNow(page, '#body');
  check(filtered.includes('Lakers vs Celtics') && !filtered.includes('Liverpool vs Arsenal'),
    'sports guide: the league select filters the rows');
  // With the list open, a poll must keep the list, the focus and the choice.
  await page.run(`document.getElementById('league').focus()`);
  await page.key('ArrowDown');
  await sleep(200);
  const before = await rpcCount(page, 'get-fixtures');
  await until('the poll asks again', async () => (await rpcCount(page, 'get-fixtures')) > before, 20);
  await sleep(300);
  const pollState = await page.run(`({
    expanded: document.querySelector('#league [role="combobox"]').getAttribute('aria-expanded'),
    focusRole: document.activeElement.getAttribute('role'),
    value: document.getElementById('league').value,
  })`);
  check(pollState.expanded === 'true' && pollState.focusRole === 'option' && pollState.value === 'nba',
    `sports guide: a poll keeps the open list, its focus and the choice: ${JSON.stringify(pollState)}`);
  await page.key('Escape');
  await sleep(200);
  const kept = await textNow(page, '#body');
  check(kept.includes('Lakers vs Celtics') && !kept.includes('Liverpool vs Arsenal'),
    'sports guide: a poll keeps the filtered rows');
  const reloads = await rpcCount(page, 'get-fixtures');
  await clickHostButton(page, 'reload');
  await until('reload asks again', async () => (await rpcCount(page, 'get-fixtures')) > reloads);
  await page.run(`window.__rpcMode = 'empty'`);
  await clickHostButton(page, 'reload');
  await waitText(page, '#message', 'No upcoming fixtures are cached yet.');
  check(await page.run(`document.getElementById('table-wrap').hidden`) === true,
    'sports guide: the empty state hides the table');
  await page.run(`window.__rpcMode = 'full'`);
  await clickHostButton(page, 'reload');
  await waitText(page, '#body', 'Lakers vs Celtics');
  checkClean(page, server, snap, 'sports guide');

  // The first load fails: the league list still names its empty choice.
  await goto(page, server, `${server.url}${URLS.guide}?mode=error`);
  await until('the guide shows the error', () => page.run(`!document.getElementById('message').hidden`));
  const shown = await page.run(`document.querySelector('#league .tp__select__selected').textContent`);
  check(shown === 'All leagues', `sports guide: a failed first load shows All leagues, got ${shown}`);
}

async function checkTile(page, server) {
  const snap = await goto(page, server, `${server.url}${URLS.tile}`);
  await waitText(page, '#facts', 'Premier League');
  await checkNativeScan(page, 'sports tile');
  const before = await rpcCount(page, 'get-fixtures');
  await clickHostButton(page, 'reload');
  await until('reload asks again', async () => (await rpcCount(page, 'get-fixtures')) > before);
  checkClean(page, server, snap, 'sports tile');
}

async function checkOverlay(page, server) {
  const snap = await goto(page, server, `${server.url}${URLS.overlay}`);
  await waitText(page, '#facts', 'Liverpool vs Arsenal');
  await checkNativeScan(page, 'epg overlay');
  checkClean(page, server, snap, 'epg overlay');
}

async function panelVisible(page, name) {
  return page.run(`(() => { const panel = document.getElementById('panel-${name}');
    return !!panel && !panel.hidden && panel.getBoundingClientRect().height > 0; })()`);
}

async function selectTabByButton(page, name) {
  await clickElement(page, `document.querySelector('#tab-${name}') ?? document.querySelector('[role="tab"][aria-controls="panel-${name}"]')`);
  await until(`the ${name} tab shows`, () => panelVisible(page, name));
}

async function checkMatchday(page, server) {
  const snap = await goto(page, server, `${server.url}${URLS.matchday}`);
  await waitText(page, '#report-body', 'Liverpool vs Arsenal');
  check(await page.run(`!!document.querySelector('#report-body table.tp__table__table')`),
    'matchday: the report table sits in tp-table');
  await checkNativeScan(page, 'matchday report');
  await emitLocale(page, 'matchday', 'de');
  const de = readLocale('matchday', 'de');
  const tabTexts = await page.run(`[...document.querySelectorAll('#tabs [role="tab"]')]
    .map((node) => node.querySelector('span')?.textContent ?? '')`);
  check(JSON.stringify(tabTexts) === JSON.stringify([de['tab.report'], de['tab.channels'], de['tab.events'], de['tab.aliases']]),
    `matchday: a locale change updates the tab labels, got ${JSON.stringify(tabTexts)}`);
  const deFilter = await page.run(`document.getElementById('report-filter').getAttribute('label')`);
  check(deFilter === de['report.filter'],
    `matchday: a locale change updates the filter label, got ${deFilter}`);
  await emitLocale(page, 'matchday', 'en');

  // The report filter narrows the rows; clearing it brings them back.
  await page.run(`document.getElementById('report-filter').focus()`);
  await page.type('Unknown');
  await sleep(300);
  let body = await textNow(page, '#report-body');
  check(body.includes('Unknown Match XYZ') && !body.includes('Liverpool vs Arsenal'),
    'matchday: the report filter narrows the rows');
  await page.run(`(() => { const input = document.querySelector('#report-filter input');
    input.value = ''; input.dispatchEvent(new Event('input', { bubbles: true })); })()`);
  await sleep(300);
  body = await textNow(page, '#report-body');
  check(body.includes('Liverpool vs Arsenal'), 'matchday: a cleared filter shows every row');

  // Tabs by keyboard: Right, End and Home move and activate.
  await page.run(`document.querySelector('#tabs [role="tab"]').focus()`);
  await page.key('ArrowRight');
  await until('the channels tab shows', () => panelVisible(page, 'channels'));
  await waitText(page, '#channels-body', 'Main TV');
  await page.key('End');
  await until('the aliases tab shows', () => panelVisible(page, 'aliases'));
  await waitText(page, '#aliases-body', 'Lpool');
  await page.key('Home');
  await until('the report tab shows', () => panelVisible(page, 'report'));

  // Events tab: Escape closes the list without a pick, Enter picks.
  await selectTabByButton(page, 'events');
  await waitText(page, '#events-body', 'Liverpool vs Arsenal');
  await page.run(`document.getElementById('events-league').focus()`);
  await page.key('ArrowDown');
  await sleep(200);
  await page.key('Escape');
  await sleep(200);
  const expanded = await page.run(`document.querySelector('#events-league [role="combobox"]').getAttribute('aria-expanded')`);
  check(expanded === 'false', 'matchday: Escape closes the league list');
  check(await page.run(`document.getElementById('events-league').value`) === '',
    'matchday: Escape keeps the league value');
  await checkNativeScan(page, 'matchday events');
  const league = await pickOption(page, 'events-league', 'NFL');
  check(league === 'nfl', `matchday: the league pick sets the value, got ${league}`);
  body = await textNow(page, '#events-body');
  check(body.includes('Lions vs Bears') && !body.includes('Liverpool vs Arsenal'),
    'matchday: the events league select filters the events');
  await page.run(`window.__rpcMode = 'error'`);
  await clickHostButton(page, 'events-refresh');
  await waitText(page, '#events-body', 'Could not load the events');
  const errLeague = await page.run(`({
    value: document.getElementById('events-league').value,
    shown: document.querySelector('#events-league .tp__select__selected').textContent,
  })`);
  check(errLeague.value === '' && errLeague.shown === 'All leagues',
    `matchday: events error shows All leagues, got ${JSON.stringify(errLeague)}`);
  await page.run(`window.__rpcMode = 'full'`);
  await clickHostButton(page, 'events-refresh');
  await waitText(page, '#events-body', 'Lions vs Bears');
  const restoredLeague = await page.run(`document.getElementById('events-league').value`);
  check(restoredLeague === 'nfl',
    `matchday: reloading events restores the chosen league, got ${restoredLeague}`);

  // Aliases tab: the form saves through the kit, a row deletes through it.
  await selectTabByButton(page, 'aliases');
  await waitText(page, '#aliases-body', 'Team aliases');
  const aliasCalls = await rpcCount(page, 'set-alias');
  await clickHostButton(page, 'alias-add');
  await sleep(300);
  check((await rpcCount(page, 'set-alias')) === aliasCalls,
    'matchday: an empty alias submit sends nothing');
  check(await page.run(`document.querySelector('#aliases-body form').checkValidity()`) === false,
    'matchday: the required alias fields block an empty submit');
  await page.run(`document.getElementById('alias-alias').focus()`);
  await page.type('Lpool2');
  await page.run(`document.getElementById('alias-team').focus()`);
  await page.type('Liverpool');
  await page.key('Enter');
  await until('set-alias is called', async () => (await rpcCount(page, 'set-alias')) >= 1);
  const saved = await page.run(`window.__rpcCalls.find((call) => call.method === 'set-alias')`);
  check(saved.payload.alias === 'Lpool2' && saved.payload.team_name === 'Liverpool',
    `matchday: the alias form sends the typed values, got ${JSON.stringify(saved.payload)}`);
  await waitText(page, '#aliases-body', 'Lpool');
  await clickElement(page, `document.querySelector('#aliases-body tp-icon-button button') ?? document.querySelector('#aliases-body tp-icon-button')`);
  await until('delete-alias is called', async () => (await rpcCount(page, 'delete-alias')) >= 1);
  const deleted = await page.run(`window.__rpcCalls.find((call) => call.method === 'delete-alias')`);
  check(deleted.payload.alias === 'Lpool',
    `matchday: the row delete sends its alias, got ${JSON.stringify(deleted.payload)}`);

  // Corrections: pick the stream in the kit select, rebuild the form, then save.
  const stream = await pickOption(page, 'correction-stream', 'Liverpool vs Arsenal');
  check(stream === 'k1', `matchday: the stream pick sets the value, got ${stream}`);
  await page.run(`window.__streamBeforeRebuild = document.getElementById('correction-stream')`);
  await emitLocale(page, 'matchday', 'de');
  const rebuiltFocus = await page.run(`(() => {
    const current = document.getElementById('correction-stream');
    const active = document.activeElement;
    return {
      rebuilt: !!current && current !== window.__streamBeforeRebuild,
      inBody: !!active?.closest('#aliases-body'),
      focusedId: active?.closest('tp-select')?.id ?? null,
    };
  })()`);
  check(rebuiltFocus.rebuilt && rebuiltFocus.inBody && rebuiltFocus.focusedId === 'correction-stream',
    `matchday: rebuilding aliases keeps the focus on the same control: ${JSON.stringify(rebuiltFocus)}`);
  await emitLocale(page, 'matchday', 'en');
  await clickElement(page, `(() => { const host = [...document.querySelectorAll('#aliases-body tp-button')]
    .find((node) => (node.textContent || '').includes('Save correction'));
    return host ? (host.querySelector('button') ?? host) : null; })()`);
  await until('set-correction is called', async () => (await rpcCount(page, 'set-correction')) >= 1);
  const pinned = await page.run(`window.__rpcCalls.find((call) => call.method === 'set-correction')`);
  check(pinned.payload.input === 'provider-a' && pinned.payload.stream_key === 'k1' && pinned.payload.event_id === 'ignore',
    `matchday: saving a correction sends the picked stream, got ${JSON.stringify(pinned.payload)}`);
  await sleep(500);
  await clickElement(page, `(() => { const host = [...document.querySelectorAll('#aliases-body tp-button')]
    .find((node) => (node.textContent || '').includes('Remove correction'));
    return host ? (host.querySelector('button') ?? host) : null; })()`);
  await until('delete-correction is called', async () => (await rpcCount(page, 'delete-correction')) >= 1);
  const cleared = await page.run(`window.__rpcCalls.find((call) => call.method === 'delete-correction')`);
  check(cleared.payload.input === 'provider-a' && cleared.payload.stream_key === 'k1',
    `matchday: clearing a correction sends the picked stream, got ${JSON.stringify(cleared.payload)}`);

  // Every refresh button asks its rpc again.
  const refreshes = [
    ['report', 'get-match-report', 'report-refresh'],
    ['channels', 'get-channels', 'channels-refresh'],
    ['events', 'get-events', 'events-refresh'],
  ];
  for (const [tab, method, button] of refreshes) {
    await selectTabByButton(page, tab);
    const before = await rpcCount(page, method);
    await clickHostButton(page, button);
    await until(`${method} is asked again`, async () => (await rpcCount(page, method)) > before);
  }

  // An rpc error shows its message; empty data shows the empty message.
  await selectTabByButton(page, 'report');
  await page.run(`window.__rpcMode = 'error'`);
  await clickHostButton(page, 'report-refresh');
  await waitText(page, '#report-body', 'Could not load the match report');
  await page.run(`window.__rpcMode = 'empty'`);
  await clickHostButton(page, 'report-refresh');
  await waitText(page, '#report-body', 'No input has a match report yet.');
  await page.run(`window.__rpcMode = 'full'`);
  await clickHostButton(page, 'report-refresh');
  await waitText(page, '#report-body', 'Liverpool vs Arsenal');
  await checkNativeScan(page, 'matchday');
  checkClean(page, server, snap, 'matchday');
}

async function waitFor(page, probe, seconds = 10) {
  try {
    await until('the page data shows', probe, seconds);
    return true;
  } catch (ignored) {
    return false;
  }
}

// Every page and every Matchday tab, dark and bright; shot() also takes the
// 400 px variant. One picture runs right-to-left with the Arabic strings.
async function shootAll(page, server, themes) {
  if (!shotDir) return;
  const simple = [
    ['template', URLS.template, () => waitFor(page, () => page.run(`document.querySelector('#title')?.textContent.includes('My plugin')`))],
    ['sports-guide', URLS.guide, () => waitFor(page, () => page.run(`document.querySelector('#body')?.textContent.includes('Liverpool')`))],
    ['sports-tile', URLS.tile, () => waitFor(page, () => page.run(`document.querySelector('#facts')?.textContent.includes('Premier League')`))],
    ['sports-overlay', URLS.overlay, () => waitFor(page, () => page.run(`document.querySelector('#facts')?.textContent.includes('Liverpool')`))],
  ];
  for (const [name, url, ready] of simple) {
    await goto(page, server, `${server.url}${url}`);
    await ready();
    for (const themeName of ['dark', 'bright']) {
      await applyTheme(page, themes[themeName]);
      await page.shot(`${name}-${themeName}`);
    }
  }
  await goto(page, server, `${server.url}${URLS.matchday}`);
  await waitFor(page, () => page.run(`document.querySelector('#report-body')?.textContent.includes('Liverpool')`));
  for (const tab of ['report', 'channels', 'events', 'aliases']) {
    await page.run(`(() => { const button = document.querySelector('#tab-${tab}')
      ?? document.querySelector('[role="tab"][aria-controls="panel-${tab}"]');
      if (button) button.click(); })()`);
    await sleep(600);
    for (const themeName of ['dark', 'bright']) {
      await applyTheme(page, themes[themeName]);
      await page.shot(`matchday-${tab}-${themeName}`);
    }
  }
  await applyTheme(page, themes.dark);
  await page.run(`window.__fakeLocale('ar', ${JSON.stringify(readLocale('matchday', 'ar'))}, 'rtl')`);
  await sleep(500);
  await page.shot('matchday-report-dark-rtl', async () => {
    await page.run(`(() => { const button = document.querySelector('#tab-report')
      ?? document.querySelector('[role="tab"][aria-controls="panel-report"]');
      if (button) button.click(); })()`);
    await sleep(400);
  });
}

const server = await startPagesServer();
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'plugin-pages-'));
let page;
try {
  page = await openBrowser(root, `${server.url}/theme.html`, { shotDir });
  await until('the theme page is there', () => page.run(`document.readyState === 'complete' && !!document.body`));
  let themes;
  try {
    themes = { dark: await readTheme(page, repoRoot, 'dark'), bright: await readTheme(page, repoRoot, 'bright') };
  } catch (error) {
    check(screenshotsOnly, error.message);
    themes = { dark: { scheme: '', tokens: {} }, bright: { scheme: '', tokens: {} } };
  }
  if (screenshotsOnly) {
    await shootAll(page, server, themes);
    console.log(`ok: plugin page screenshots in ${shotDir}`);
  } else {
    await checkTemplate(page, server);
    await checkGuide(page, server);
    await checkTile(page, server);
    await checkOverlay(page, server);
    await checkMatchday(page, server);
    await shootAll(page, server, themes);
    check(page.errors.length === 0, `errors on the pages: ${page.errors.join(', ')}`);
    console.log('ok: plugin pages');
  }
} catch (error) {
  console.error(`FAILED: plugin pages: ${error.message}`);
  if (page) {
    console.error('page errors: ' + page.errors.join(', '));
    console.error('console: ' + page.consoleLog.slice(-10).join(' | '));
    console.error('missing requests: ' + server.missing.join(', '));
  }
  process.exitCode = 1;
} finally {
  page?.close();
  server.close();
  fs.rmSync(root, { recursive: true, force: true });
}
process.exit();
