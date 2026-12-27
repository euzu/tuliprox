// Goes through the setup wizard in a headless Chrome against the built server and web UI.
// Usage: node test/setup-wizard/run.mjs [server binary] [web directory] [screenshot directory]
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';

const binary = path.resolve(process.argv[2] ?? 'target/debug/tuliprox');
const webDir = path.resolve(process.argv[3] ?? 'frontend/dist');
const shotDir = process.argv[4];
const chrome = process.env.CHROME ?? 'google-chrome';
const SOURCE_USER = 'tester';
const SOURCE_PASSWORD = 'pass&word#1';
const WEB_PASSWORD = 'administrator1';
const STREAM = 'one test stream';

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function check(condition, message) {
  if (!condition) throw new Error(message);
}

async function until(what, probe, seconds = 30) {
  const end = Date.now() + seconds * 1000;
  let last;
  while (Date.now() < end) {
    try {
      const value = await probe();
      if (value) return value;
    } catch (error) {
      last = error;
    }
    await sleep(200);
  }
  throw new Error(`timed out: ${what}${last ? ` (${last.message})` : ''}`);
}

function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

// A provider with one live channel.
async function startProvider() {
  const requests = [];
  const answers = {
    get_live_categories: [{ category_id: '1', category_name: 'News', parent_id: 0 }],
    get_live_streams: [
      { num: 1, name: 'Channel One', stream_type: 'live', stream_id: 11, category_id: '1', stream_icon: '' },
    ],
  };
  const server = http.createServer((request, response) => {
    const url = new URL(request.url, 'http://provider');
    requests.push(url);
    if (url.pathname !== '/player_api.php') {
      response.writeHead(200, { 'content-type': 'video/mp2t' });
      response.end(STREAM);
      return;
    }
    const known =
      url.searchParams.get('username') === SOURCE_USER && url.searchParams.get('password') === SOURCE_PASSWORD;
    const action = url.searchParams.get('action');
    const account = known
      ? { user_info: { auth: 1, status: 'Active', exp_date: '4102444800', max_connections: '1' }, server_info: {} }
      : { user_info: { auth: 0 } };
    response.writeHead(200, { 'content-type': 'application/json' });
    response.end(JSON.stringify(known && action ? (answers[action] ?? []) : account));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return { url: `http://127.0.0.1:${server.address().port}`, requests, close: () => server.close() };
}

async function startServer(root) {
  const home = path.join(root, 'home');
  const config = path.join(home, 'config');
  fs.mkdirSync(config, { recursive: true });
  fs.symlinkSync(webDir, path.join(home, 'web'));
  const log = fs.openSync(path.join(root, 'server.log'), 'w');
  const child = spawn(binary, ['-s', '-H', home, '-p', config], { cwd: home, stdio: ['ignore', log, log] });
  child.on('error', (error) => console.error(error.message));
  const url = 'http://127.0.0.1:8901';
  await until('the setup server answers', async () => {
    check(child.exitCode === null, 'the server ended');
    return (await (await fetch(`${url}/healthcheck`)).json()).status === 'setup';
  });
  return { url, config, child };
}

async function openBrowser(root, url) {
  const port = await freePort();
  const child = spawn(
    chrome,
    ['--headless=new', '--disable-gpu', '--no-first-run', '--no-proxy-server', '--lang=en-US',
      `--user-data-dir=${path.join(root, 'chrome')}`, `--remote-debugging-port=${port}`, 'about:blank'],
    { stdio: 'ignore', env: { ...process.env, LANGUAGE: 'en_US' } },
  );
  child.on('error', (error) => console.error(error.message));
  const target = await until('the browser starts', async () =>
    (await (await fetch(`http://127.0.0.1:${port}/json`)).json()).find((entry) => entry.type === 'page'));
  const socket = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    socket.onopen = resolve;
    socket.onerror = () => reject(new Error('no connection to the browser'));
  });
  let id = 0;
  const waiting = new Map();
  const errors = [];
  socket.onmessage = (message) => {
    const data = JSON.parse(message.data);
    if (data.method === 'Runtime.exceptionThrown') errors.push(data.params.exceptionDetails.text);
    waiting.get(data.id)?.(data.result ?? {});
    waiting.delete(data.id);
  };
  const send = (method, params = {}) =>
    new Promise((resolve) => {
      waiting.set(++id, resolve);
      socket.send(JSON.stringify({ id, method, params }));
    });
  const run = async (expression) => {
    const answer = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    check(!answer.exceptionDetails, `script failed: ${expression}`);
    return answer.result?.value;
  };
  const find = (name) => `document.querySelector('[name="${name}"]')`;
  const page = {
    errors,
    run,
    see: (name) => until(`"${name}" is on the page`, () => run(`!!${find(name)}`)),
    value: async (name) => {
      await page.see(name);
      return run(`${find(name)}.value`);
    },
    fill: async (name, text) => {
      await page.see(name);
      await run(`(() => { const input = ${find(name)};
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, ${JSON.stringify(text)});
        input.dispatchEvent(new Event('input', { bubbles: true })); })()`);
      await sleep(100);
    },
    click: async (name) => {
      await until(`"${name}" can be clicked`, () => run(`!!${find(name)} && !${find(name)}.disabled`));
      await run(`${find(name)}.click()`);
      await sleep(150);
    },
    size: (width, height) =>
      send('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 1, mobile: width < 600 }),
    shot: async (name) => {
      if (!shotDir) return;
      fs.mkdirSync(shotDir, { recursive: true });
      for (const [suffix, width, height] of [['', 1280, 900], ['-phone', 400, 800]]) {
        await page.size(width, height);
        await sleep(300);
        const { data } = await send('Page.captureScreenshot', { format: 'png' });
        fs.writeFileSync(path.join(shotDir, `${name}${suffix}.png`), Buffer.from(data, 'base64'));
      }
      await page.size(1280, 900);
    },
    close: () => {
      socket.close();
      child.kill();
    },
  };
  await send('Runtime.enable');
  await page.size(1280, 900);
  await send('Page.navigate', { url });
  return page;
}

async function fillAdministrator(page) {
  await page.fill('setup_username', 'admin');
  await page.fill('setup_password', WEB_PASSWORD);
  await page.fill('setup_password_repeat', WEB_PASSWORD);
}

async function testSource(page, provider, expected) {
  const before = provider.requests.length;
  await page.click('setup_source_test');
  await until(`the source test answers "${expected}"`, () =>
    page.run(`!!document.querySelector('.tp__setup__test-result.${expected}')`));
  check(provider.requests.length === before + 1, 'one click must send exactly one request');
}

async function easyMode(root) {
  const provider = await startProvider();
  const server = await startServer(root);
  const page = await openBrowser(root, server.url);
  try {
    await fillAdministrator(page);
    await page.shot('easy-1-welcome');
    await page.click('setup_welcome_next');

    await page.fill('setup_easy_source_url', provider.url);
    await page.fill('setup_easy_source_username', SOURCE_USER);
    await page.fill('setup_easy_source_password', 'wrong');
    await testSource(page, provider, 'is-error');
    await page.fill('setup_easy_source_password', SOURCE_PASSWORD);
    await testSource(page, provider, 'is-ok');
    await page.shot('easy-2-source');

    // Going to Expert and back keeps the entries.
    await page.click('setup_mode_expert');
    await page.see('setup_sources_next');
    await page.shot('expert-sources');
    await page.click('setup_mode_easy');
    check((await page.value('setup_easy_source_url')) === provider.url, 'the source is kept when the mode changes');
    await page.click('setup_easy_source_next');

    check((await page.value('setup_easy_player_host')) === '127.0.0.1', 'the host comes from the browser');
    check((await page.value('setup_easy_player_port')) === '8901', 'the port comes from the browser');
    const hint = () => page.run(`!!document.querySelector('.tp__setup__address-hint')`);
    check(await hint(), 'a local address shows the hint');
    await page.fill('setup_easy_player_host', '192.0.2.10');
    check(!(await hint()), 'an address of the network shows no hint');
    await page.fill('setup_easy_player_host', '127.0.0.1');
    await page.fill('setup_easy_player_port', '');
    check((await page.value('setup_easy_player_port')) === '', 'the port can be cleared');
    await page.fill('setup_easy_player_port', '8901');
    const player = await page.value('setup_easy_player_username');
    const password = await until('a password is generated', () => page.value('setup_easy_player_password'));
    await page.shot('easy-3-player');
    await page.click('setup_easy_player_next');
    await page.shot('easy-4-finish');
    const updateTime = await page.run(`document.querySelector('.tp__setup__daily-update').lastChild.textContent.trim()`);
    await page.click('setup_finish_submit');

    await until('the normal server runs', () => page.run(`!!document.querySelector('[name="setup_finish_open_web_ui"]')`), 60);
    await page.shot('easy-5-done');
    const [hour, minute] = updateTime.split(':').map(Number);
    const saved = fs.readFileSync(path.join(server.config, 'config.yml'), 'utf8');
    check(saved.includes(`0 ${minute} ${hour} * * * *`), 'the shown daily update is saved');
    const values = await page.run(`[...document.querySelectorAll('.tp__setup__player-value')].map((e) => e.textContent)`);
    check(values.length === 5, `five values for the player, got ${values.length}`);
    check(values[0] === server.url && values[1] === player && values[2] === password, 'the login of the player is shown');

    const list = await until('the channel is in the playlist', async () => {
      const text = await (await fetch(values[3])).text();
      return text.includes('Channel One') && text;
    }, 60);
    const stream = list.split('\n').map((line) => line.trim()).find((line) => line.startsWith('http'));
    const played = await (await fetch(stream)).text();
    check(played.startsWith(STREAM), 'the channel plays');
    check(server.child.exitCode === null, 'the server keeps running');

    await page.click('setup_finish_open_web_ui');
    await until('the login page opens', () => page.run(`!!document.querySelector('input[type="password"]')
      && !document.querySelector('[name="setup_username"]')`));
    await page.shot('easy-6-login');
    check(page.errors.length === 0, `errors on the page: ${page.errors.join(', ')}`);
  } finally {
    page.close();
    await stop(server.child);
    provider.close();
  }
}

async function expertMode(root) {
  const server = await startServer(root);
  const page = await openBrowser(root, server.url);
  try {
    await page.click('setup_mode_expert');
    await fillAdministrator(page);
    await page.click('setup_welcome_next');
    const title = () => page.run(`document.querySelector('.tp__setup__step h1')?.textContent ?? ''`);
    const seen = ['Welcome'];
    for (;;) {
      const current = await until('the next step opens', async () => {
        const text = await title();
        return text !== '' && text !== seen.at(-1) && text;
      });
      check(!seen.includes(current), `step "${current}" opened twice`);
      seen.push(current);
      if (await page.run(`!!document.querySelector('[name="setup_finish_submit"]')`)) break;
      const next = await page.run(`[...document.querySelectorAll('.tp__setup__step button[name$="_next"]')].map((e) => e.name)[0]`);
      await page.click(next);
    }
    check(seen.length === 19, `19 steps expected, got ${seen.length}: ${seen.join(', ')}`);
    check(page.errors.length === 0, `errors on the page: ${page.errors.join(', ')}`);
  } finally {
    page.close();
    await stop(server.child);
  }
}

async function stop(child) {
  if (child.exitCode !== null) return;
  const ended = new Promise((resolve) => child.once('exit', resolve));
  child.kill('SIGTERM');
  const timer = setTimeout(() => child.kill('SIGKILL'), 10000);
  await ended;
  clearTimeout(timer);
}

for (const [name, test] of [['easy mode', easyMode], ['expert mode', expertMode]]) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'setup-wizard-'));
  try {
    await test(root);
    console.log(`ok: ${name}`);
    fs.rmSync(root, { recursive: true, force: true });
  } catch (error) {
    console.error(`FAILED: ${name}: ${error.message}`);
    const log = path.join(root, 'server.log');
    if (fs.existsSync(log)) console.error(fs.readFileSync(log, 'utf8').split('\n').slice(-40).join('\n'));
    process.exitCode = 1;
  }
}
process.exit();
