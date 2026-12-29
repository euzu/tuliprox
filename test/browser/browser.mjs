// Shared headless-Chrome helpers for the browser tests, driven over CDP.
// No dependencies: the CDP client is a plain WebSocket.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';

export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

export async function stopProcess(child) {
  if (!child?.pid || child.exitCode !== null || child.signalCode !== null) return;
  const ended = new Promise((resolve) => child.once('exit', resolve));
  child.kill('SIGTERM');
  const timer = setTimeout(() => child.kill('SIGKILL'), 10000);
  timer.unref?.();
  await ended;
  clearTimeout(timer);
}

export function removeDir(dir) {
  fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
}

export function check(condition, message) {
  if (!condition) throw new Error(message);
}

export async function until(what, probe, seconds = 30) {
  const end = Date.now() + seconds * 1000;
  let last;
  while (Date.now() < end) {
    const remaining = Math.max(1, end - Date.now());
    let timedOut = false;
    let timer;
    try {
      const value = await Promise.race([
        Promise.resolve().then(probe),
        new Promise((_, reject) => {
          timer = setTimeout(() => {
            timedOut = true;
            reject(new Error(`timed out: ${what}${last ? ` (${last.message})` : ''}`));
          }, remaining);
        }),
      ]);
      if (value) return value;
    } catch (error) {
      if (timedOut) throw error;
      last = error;
    } finally {
      clearTimeout(timer);
    }
    const wait = Math.min(200, Math.max(0, end - Date.now()));
    if (wait > 0) await sleep(wait);
  }
  throw new Error(`timed out: ${what}${last ? ` (${last.message})` : ''}`);
}

export function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

const KEY_CODES = {
  Enter: 13,
  Escape: 27,
  Space: 32,
  ArrowLeft: 37,
  ArrowUp: 38,
  ArrowRight: 39,
  ArrowDown: 40,
  Home: 36,
  End: 35,
  Tab: 9,
};

// Opens the page in headless Chrome. `options.shotDir` receives the
// screenshots of `page.shot`; `options.chrome` is the browser binary.
export async function openBrowser(root, url, options = {}) {
  const shotDir = options.shotDir;
  const chrome = options.chrome ?? process.env.CHROME ?? 'google-chrome';
  const port = await freePort();
  const child = spawn(
    chrome,
    ['--headless=new', '--disable-gpu', '--no-first-run', '--no-proxy-server', '--lang=en-US',
      `--user-data-dir=${path.join(root, 'chrome')}`, `--remote-debugging-port=${port}`, 'about:blank'],
    { stdio: 'ignore', env: { ...process.env, LANGUAGE: 'en_US' } },
  );
  let spawnError;
  child.on('error', (error) => {
    spawnError = error;
    console.error(error.message);
  });
  let socket;
  const waiting = new Map();
  const rejectWaiting = (reason) => {
    for (const entry of waiting.values()) entry.reject(new Error(reason));
    waiting.clear();
  };
  try {
    const target = await until('the browser starts', async () => {
      check(child.exitCode === null && child.signalCode === null && !spawnError, 'the browser ended');
      return (await (await fetch(`http://127.0.0.1:${port}/json`)).json()).find((entry) => entry.type === 'page');
    });
    socket = new WebSocket(target.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      socket.onopen = resolve;
      socket.onerror = () => reject(new Error('no connection to the browser'));
    });
    let id = 0;
    const errors = [];
    const consoleLog = [];
    socket.onclose = () => rejectWaiting('browser connection closed');
    socket.onerror = () => rejectWaiting('browser connection failed');
    socket.onmessage = (message) => {
      const data = JSON.parse(message.data);
      if (data.method === 'Runtime.exceptionThrown') errors.push(data.params.exceptionDetails.text);
      if (data.method === 'Runtime.consoleAPICalled') {
        consoleLog.push(data.params.args.map((arg) => arg.value ?? arg.description ?? '').join(' '));
      }
      if (data.method === 'Log.entryAdded') consoleLog.push(data.params.entry.text);
      const pending = waiting.get(data.id);
      if (pending) {
        waiting.delete(data.id);
        pending.resolve(data.result ?? {});
      }
    };
    const send = (method, params = {}) =>
      new Promise((resolve, reject) => {
        if (socket.readyState !== WebSocket.OPEN) {
          reject(new Error('browser connection is not open'));
          return;
        }
        waiting.set(++id, { resolve, reject });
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
    consoleLog,
    run,
    send,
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
    key: async (code) => {
      const text = { Space: ' ', Enter: '\r' }[code];
      const event = { key: code === 'Space' ? ' ' : code, code, windowsVirtualKeyCode: KEY_CODES[code] ?? 0 };
      await send('Input.dispatchKeyEvent', { type: text ? 'keyDown' : 'rawKeyDown', ...event, ...(text ? { text } : {}) });
      await send('Input.dispatchKeyEvent', { type: 'keyUp', ...event });
      await sleep(60);
    },
    type: async (text) => {
      await send('Input.insertText', { text });
      await sleep(60);
    },
    mouseClick: async (x, y) => {
      await send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'left', clickCount: 1 });
      await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'left', clickCount: 1 });
      await sleep(120);
    },
    shot: async (name, prepare) => {
      if (!shotDir) return;
      fs.mkdirSync(shotDir, { recursive: true });
      for (const [suffix, width, height] of [['', 1280, 900], ['-phone', 400, 800]]) {
        await page.size(width, height);
        await prepare?.();
        await sleep(300);
        const { data } = await send('Page.captureScreenshot', { format: 'png' });
        fs.writeFileSync(path.join(shotDir, `${name}${suffix}.png`), Buffer.from(data, 'base64'));
      }
      await page.size(1280, 900);
    },
    close: async () => {
      socket.close();
      await stopProcess(child);
    },
  };
    await send('Runtime.enable');
    await send('Log.enable');
    await page.size(1280, 900);
    await send('Page.navigate', { url });
    return page;
  } catch (error) {
    rejectWaiting(error.message);
    socket?.close();
    await stopProcess(child);
    throw error;
  }
}
