// Shared frame server for the plugin UI browser tests: serves plugin pages
// with the real frame policy header and records every missed request.
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { check, sleep } from '../browser/browser.mjs';

// The names the web UI passes to a frame.
export function themeTokenNames(repoRoot) {
  const source = fs.readFileSync(path.join(repoRoot, 'frontend/src/app/components/plugins/plugin_frame.rs'), 'utf8');
  const start = source.indexOf('THEME_TOKENS');
  return [...source.slice(start, source.indexOf('];', start)).matchAll(/"(--[a-z0-9-]+)"/g)].map((match) => match[1]);
}

// The frame policy, read from the backend constant it ships with.
export function frameCsp(repoRoot) {
  const source = fs.readFileSync(path.join(repoRoot, 'backend/plugins/src/ui_assets.rs'), 'utf8');
  const start = source.indexOf('FRAME_CSP: &str = "') + 'FRAME_CSP: &str = "'.length;
  let value = '';
  let index = start;
  while (index < source.length) {
    const char = source[index];
    if (char === '\\' && source[index + 1] === '\n') {
      index += 2;
      while (source[index] === ' ' || source[index] === '\t') index += 1;
    } else if (char === '"') {
      break;
    } else {
      value += char;
      index += 1;
    }
  }
  return value;
}

// Serves one test server. `pages` maps a pathname to a whole HTML document,
// `bridgeFor(pathname)` returns a bridge script or null, and `fileFor(pathname)`
// returns [absolute path, content type] or null. Missed paths land in `missing`.
export async function startFrameServer(repoRoot, { pages = new Map(), bridgeFor = () => null, fileFor = () => null }) {
  const csp = frameCsp(repoRoot);
  const missing = [];
  const server = http.createServer((request, response) => {
    response.setHeader('content-security-policy', csp);
    const pathname = new URL(request.url, 'http://frame').pathname;
    if (pages.has(pathname)) {
      response.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
      response.end(pages.get(pathname));
      return;
    }
    const bridge = bridgeFor(pathname);
    if (bridge !== null && bridge !== undefined) {
      response.writeHead(200, { 'content-type': 'text/javascript; charset=utf-8' });
      response.end(bridge);
      return;
    }
    const file = fileFor(pathname);
    if (!file || !fs.existsSync(file[0])) {
      if (pathname !== '/favicon.ico') missing.push(pathname);
      response.writeHead(404);
      response.end();
      return;
    }
    // A sandboxed page has no origin, so the server allows fonts for all.
    if (file[1] === 'font/woff') response.setHeader('access-control-allow-origin', '*');
    response.writeHead(200, { 'content-type': file[1] });
    response.end(fs.readFileSync(file[0]));
  });
  const url = await new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve(`http://127.0.0.1:${server.address().port}`));
  });
  return { url, missing, close: () => server.close() };
}

// The values of a theme, read from the web UI styles like the web UI does for a frame.
export async function readTheme(page, repoRoot, name) {
  const theme = await page.run(`(() => {
    document.body.setAttribute('data-theme', ${JSON.stringify(name)});
    const style = getComputedStyle(document.body);
    return { scheme: style.getPropertyValue('color-scheme'), tokens: Object.fromEntries(
      ${JSON.stringify(themeTokenNames(repoRoot))}.map((token) => [token, style.getPropertyValue(token).trim()])) };
  })()`);
  const empty = Object.keys(theme.tokens).filter((token) => !theme.tokens[token]);
  check(empty.length === 0, `the theme ${name} has no value for ${empty.join(', ')}`);
  return theme;
}

export async function applyTheme(page, theme) {
  await page.run(`(() => {
    const style = document.documentElement.style;
    for (const [name, value] of Object.entries(${JSON.stringify(theme.tokens)})) style.setProperty(name, value);
    style.colorScheme = ${JSON.stringify(theme.scheme)};
  })()`);
  await sleep(300);
}
