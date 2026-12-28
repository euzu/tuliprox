// Exercises the plugin UI kit in headless Chrome against the ui-demo menu
// page, served with the real frame policy header and a bridge stub.
// Usage: node test/plugin-ui/run.mjs [web dir] [screenshot directory]
// The web dir is the built web UI (frontend/dist): the theme values come from its styles.
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { check, openBrowser, sleep, until } from '../browser/browser.mjs';

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(scriptDir, '../..');
const webDir = path.resolve(process.argv[2] ?? path.join(repoRoot, 'frontend/dist'));
const shotDir = process.argv[3] ? path.resolve(process.argv[3]) : undefined;

// The names the web UI passes to a frame.
function themeTokenNames() {
  const source = fs.readFileSync(path.join(repoRoot, 'frontend/src/app/components/plugins/plugin_frame.rs'), 'utf8');
  const start = source.indexOf('THEME_TOKENS');
  return [...source.slice(start, source.indexOf('];', start)).matchAll(/"(--[a-z0-9-]+)"/g)].map((match) => match[1]);
}

// The frame policy, read from the backend constant it ships with.
function frameCsp() {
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

const BRIDGE_STUB = `(function () {
  'use strict';
  var api = {
    ready: Promise.resolve(),
    pluginId: 'ui-demo',
    slot: 'menu',
    locale: 'en',
    dir: 'ltr',
    theme: {},
    context: null,
    rpc: function () { return Promise.resolve({}); },
    toast: function () {},
    t: function (key) { return key; },
    resize: function () {},
    on: function () { return function () {}; }
  };
  Object.defineProperty(window, 'tuliprox', { value: Object.freeze(api), enumerable: true });
})();`;

function startServer() {
  const csp = frameCsp();
  const fixtureUi = path.join(repoRoot, 'plugins/plugin-api/fixtures/ui-demo/ui');
  const files = new Map([
    ['/menu.html', [path.join(fixtureUi, 'menu.html'), 'text/html; charset=utf-8']],
    ['/demo.css', [path.join(fixtureUi, 'demo.css'), 'text/css; charset=utf-8']],
    ['/demo.js', [path.join(fixtureUi, 'demo.js'), 'text/javascript; charset=utf-8']],
    ['/kit.js', [path.join(fixtureUi, 'kit.js'), 'text/javascript; charset=utf-8']],
    ['/_sdk/ui.css', [path.join(repoRoot, 'backend/app/src/api/endpoints/plugin_ui.css'), 'text/css; charset=utf-8']],
    ['/_sdk/ui.js', [path.join(repoRoot, 'backend/app/src/api/endpoints/plugin_ui.js'), 'text/javascript; charset=utf-8']],
    ['/_sdk/montserrat-regular.woff', [path.join(repoRoot, 'frontend/public/assets/fonts/montserrat-regular.woff'), 'font/woff']],
  ]);
  const styles = fs.readdirSync(webDir).find((name) => /^main-.*\.css$/.test(name));
  check(styles, `no styles of the web UI in ${webDir}`);
  files.set('/main.css', [path.join(webDir, styles), 'text/css; charset=utf-8']);
  const demoPage = fs.readFileSync(path.join(fixtureUi, 'menu.html'), 'utf8');
  const kitScript = '<script src="_sdk/ui.js"></script>\n';
  check(demoPage.includes(kitScript), 'the demo page loads the kit');
  const pages = new Map([
    ['/theme.html', '<!doctype html><html><head><link rel="stylesheet" href="main.css"></head><body></body></html>'],
    // The same page with the script in the head: it runs before the elements are parsed.
    ['/head.html', demoPage.replace(kitScript, '').replace('</head>', `${kitScript}</head>`)],
  ]);
  const server = http.createServer((request, response) => {
    response.setHeader('content-security-policy', csp);
    const pathname = new URL(request.url, 'http://frame').pathname;
    if (pathname === '/_sdk/bridge.js') {
      response.writeHead(200, { 'content-type': 'text/javascript; charset=utf-8' });
      response.end(BRIDGE_STUB);
      return;
    }
    if (pages.has(pathname)) {
      response.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
      response.end(pages.get(pathname));
      return;
    }
    const file = files.get(pathname);
    if (!file || !fs.existsSync(file[0])) {
      response.writeHead(404);
      response.end();
      return;
    }
    // A sandboxed page has no origin, so the server allows fonts for all.
    if (file[1] === 'font/woff') response.setHeader('access-control-allow-origin', '*');
    response.writeHead(200, { 'content-type': file[1] });
    response.end(fs.readFileSync(file[0]));
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () =>
      resolve({ url: `http://127.0.0.1:${server.address().port}`, close: () => server.close() }));
  });
}

// The values of a theme, read from the web UI styles like the web UI does for a frame.
async function readTheme(page, name) {
  const theme = await page.run(`(() => {
    document.body.setAttribute('data-theme', ${JSON.stringify(name)});
    const style = getComputedStyle(document.body);
    return { scheme: style.getPropertyValue('color-scheme'), tokens: Object.fromEntries(
      ${JSON.stringify(themeTokenNames())}.map((token) => [token, style.getPropertyValue(token).trim()])) };
  })()`);
  const empty = Object.keys(theme.tokens).filter((token) => !theme.tokens[token]);
  check(empty.length === 0, `the theme ${name} has no value for ${empty.join(', ')}`);
  return theme;
}

async function applyTheme(page, theme) {
  await page.run(`(() => {
    const style = document.documentElement.style;
    for (const [name, value] of Object.entries(${JSON.stringify(theme.tokens)})) style.setProperty(name, value);
    style.colorScheme = ${JSON.stringify(theme.scheme)};
  })()`);
  await sleep(300);
}

// The script in the head runs before the parser has the children of the elements.
async function runHeadPage(page, url) {
  await page.send('Page.navigate', { url });
  await until('the kit works from the head', () => page.run(`!!document.querySelector('#kit-form-submit button')`));
  const state = await page.run(`({
    button: document.querySelector('#kit-button').textContent,
    buttons: document.querySelectorAll('#kit-button button').length,
    select: document.querySelector('#kit-select').value,
    shown: document.querySelector('#kit-select .tp__select__selected').textContent,
    tab: document.querySelector('#kit-tabs').selected,
    table: !!document.querySelector('#kit-table .tp__table__container table.tp__table__table'),
    dialog: !!document.querySelector('#kit-dialog dialog #kit-dialog-close button'),
  })`);
  check(state.button === 'Beispielbenutzeroberflaechen-Schaltflaeche speichern' && state.buttons === 1,
    `head: the button has its text, got ${JSON.stringify(state)}`);
  check(state.select === 'seriea' && state.shown === 'Serie A', `head: the select has its value, got ${JSON.stringify(state)}`);
  check(state.tab === 'channels', `head: the tabs start at the selected tab, got ${state.tab}`);
  check(state.table && state.dialog, 'head: table and dialog take their content');
}

// Cases that are easy to break: focus, disabled hosts, late children, a list inside a dialog.
async function runDetails(page) {
  const click = async (selector) => {
    const at = await page.run(`(() => { const node = document.querySelector('${selector}');
      node.scrollIntoView({ block: 'center' }); const r = node.getBoundingClientRect();
      return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; })()`);
    await page.mouseClick(at.x, at.y);
  };
  const expanded = (id) => page.run(`document.querySelector('#${id} [role="combobox"]').getAttribute('aria-expanded')`);

  await click('#kit-select .tp__select-wrapper');
  check((await expanded('kit-select')) === 'true', 'a click opens the list');
  await page.key('Escape');
  check((await expanded('kit-select')) === 'false', 'Escape closes a list that was opened by a click');

  // The dialog slides in; a click during the move would miss.
  await page.run(`(async () => { document.querySelector('#kit-dialog').showModal();
    await Promise.all(document.querySelector('#kit-dialog dialog').getAnimations().map((move) => move.finished)); })()`);
  await click('#kit-dialog-select .tp__select-wrapper');
  const inDialog = await page.run(`(() => {
    const field = document.querySelector('#kit-dialog-select .tp__select-wrapper').getBoundingClientRect();
    const list = document.querySelector('#kit-dialog-select .tp__popup-menu').getBoundingClientRect();
    const last = document.querySelector('#kit-dialog-select li:last-child button');
    const r = last.getBoundingClientRect();
    return { left: Math.abs(field.left - list.left), gap: Math.abs(list.top - field.bottom),
      reachable: last.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2)) };
  })()`);
  check(inDialog.left <= 2 && inDialog.gap <= 4 && inDialog.reachable, `the list in a dialog: ${JSON.stringify(inDialog)}`);
  await page.key('Escape');
  check((await expanded('kit-dialog-select')) === 'false' && await page.run(`document.querySelector('#kit-dialog').open`),
    'Escape closes the list and not the dialog');
  await page.run(`(() => { const dialog = document.querySelector('#kit-dialog'); dialog.close(); dialog.showModal(); })()`);
  await sleep(100);
  check(await page.run(`document.querySelector('#kit-dialog').open && document.querySelector('#kit-dialog').hasAttribute('open')`),
    'a dialog that is closed and opened again stays open');
  await page.run(`document.querySelector('#kit-dialog').close()`);

  await page.run(`(() => { window.__searchEvents = [];
    for (const type of ['input', 'change']) document.querySelector('#kit-select-search')
      .addEventListener(type, () => window.__searchEvents.push(type)); })()`);
  await page.run(`document.querySelector('#kit-select-search').focus()`);
  await page.key('ArrowDown');
  await page.type('gam');
  await page.key('Home');
  check(await page.run(`document.activeElement === document.querySelector('#kit-select-search input')`),
    'the search field keeps the focus');
  await page.key('ArrowDown');
  await page.key('Enter');
  const search = await page.run(`({ events: window.__searchEvents.join(), value: document.querySelector('#kit-select-search').value })`);
  check(search.events === 'input,change' && search.value === 'gamma', `the search sends no events: ${JSON.stringify(search)}`);

  await page.run(`window.__disabledClicks = 0;
    for (const id of ['kit-button-disabled', 'kit-icon-button-edit']) document.getElementById(id)
      .addEventListener('click', () => { window.__disabledClicks += 1; });`);
  await click('#kit-button-disabled');
  await page.run(`document.querySelector('#kit-button-disabled').click(); document.querySelector('#kit-icon-button-edit').click()`);
  check((await page.run(`window.__disabledClicks`)) === 0, 'a disabled button sends no click');

  const made = await page.run(`(async () => {
    const form = document.createElement('form');
    const tabs = document.createElement('tp-tabs');
    tabs.selected = 'b';
    const box = document.createElement('tp-checkbox');
    box.setAttribute('checked', '');
    form.append(box);
    form.reset();
    const input = document.createElement('tp-input');
    input.setAttribute('icon', 'Late');
    const select = document.createElement('tp-select');
    select.setAttribute('name', 'pick');
    select.setAttribute('required', '');
    select.options = [{ value: '', label: 'None' }, 'one'];
    form.append(tabs, input, select);
    document.body.append(form);
    for (const id of ['a', 'b']) {
      const panel = document.createElement('section');
      panel.dataset.tab = id; panel.dataset.label = id;
      tabs.append(panel);
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
    box.setAttribute('name', 'box');
    box.checked = false;
    input.setAttribute('name', 'text');
    input.setAttribute('value', 'start');
    input.value = 'typed';
    input.setAttribute('error', 'x');
    const typed = form.elements.text.value;
    form.reset();
    await new Promise((resolve) => setTimeout(resolve, 20));
    const reset = [typed, form.elements.text.value, form.elements.box.checked,
      box.firstChild.classList.contains('tp__checkbox--checked')].join();
    box.removeAttribute('name');
    input.removeAttribute('name');
    const lateBox = document.createElement('tp-checkbox');
    lateBox.checked = false;
    lateBox.setAttribute('checked', '');
    const field = document.createElement('tp-input');
    field.setAttribute('name', 'elements');
    form.append(lateBox, field);
    const attribute = lateBox.checked;
    lateBox.checked = false;
    form.reset();
    await new Promise((resolve) => setTimeout(resolve, 20));
    const shadowed = lateBox.firstChild.classList.contains('tp__checkbox--checked');
    lateBox.remove();
    field.remove();
    const early = document.createElement('tp-input');
    early.setAttribute('value', 'a');
    early.value = 'b';
    form.append(early);
    const kept = early.value;
    early.remove();
    select.querySelector('[role="combobox"]').click();
    select.disabled = true;
    const closed = select.querySelector('.tp__popup-menu').classList.contains('hidden');
    select.disabled = false;
    window.tuliproxUi.registerIcon('Late', { path: 'M0 0h24v24H0z' });
    input.setAttribute('label', 'x');
    input.focus();
    const result = { attribute, shadowed, reset, kept, closed, tab: tabs.selected, box: box.checked, icons: input.querySelectorAll('svg').length,
      path: !!input.querySelector('svg path'), focus: document.activeElement === input.querySelector('input'),
      empty: [...new FormData(form)].join('|'), missing: form.checkValidity() };
    select.value = 'one';
    result.valid = form.checkValidity();
    form.remove();
    return result;
  })()`);
  check(JSON.stringify(made) === JSON.stringify({ attribute: true, shadowed: true, reset: 'typed,start,true,true', kept: 'b', closed: true, tab: 'b', box: true, icons: 1, path: true, focus: true,
    empty: 'pick,', missing: false, valid: true }), `elements made by a script: ${JSON.stringify(made)}`);

  const plain = await page.run(`(() => {
    const host = document.createElement('div');
    host.innerHTML = '<input type="checkbox"><input type="text"><ul><li>x</li></ul>';
    document.body.append(host);
    const [box, text] = host.querySelectorAll('input');
    const result = { box: box.getBoundingClientRect().width < 30, border: getComputedStyle(text).borderStyle !== 'none',
      list: getComputedStyle(host.querySelector('ul')).listStyleType };
    host.remove();
    return result;
  })()`);
  check(plain.box && plain.border && plain.list === 'disc', `plain elements keep their look: ${JSON.stringify(plain)}`);
}

async function run(page, themes) {
  await until('the kit elements are upgraded', () =>
    page.run(`!!document.querySelector('#kit-input input') && !!document.querySelector('#kit-button button')`));
  await page.run(`(() => {
    window.__kitEvents = { input: 0, change: 0, checkbox: 0, selectInput: 0, selectChange: 0, tabs: 0, dialogClose: 0 };
    const input = document.querySelector('#kit-input');
    input.addEventListener('input', () => { window.__kitEvents.input += 1; });
    input.addEventListener('change', () => { window.__kitEvents.change += 1; });
    document.querySelector('#kit-checkbox').addEventListener('change', () => { window.__kitEvents.checkbox += 1; });
    const select = document.querySelector('#kit-select');
    select.addEventListener('input', () => { window.__kitEvents.selectInput += 1; });
    select.addEventListener('change', () => { window.__kitEvents.selectChange += 1; });
    document.querySelector('#kit-tabs').addEventListener('tabchange', () => { window.__kitEvents.tabs += 1; });
    document.querySelector('#kit-dialog').addEventListener('close', () => { window.__kitEvents.dialogClose += 1; });
  })()`);

  // Structure and classes
  const structure = await page.run(`(() => {
    const button = document.querySelector('#kit-button button');
    const table = document.querySelector('#kit-table table');
    return {
      defined: ['tp-button', 'tp-icon-button', 'tp-checkbox', 'tp-input', 'tp-select', 'tp-table', 'tp-card', 'tp-tabs', 'tp-dialog']
        .every((name) => !!customElements.get(name)),
      buttonClass: !!button && button.classList.contains('tp__text-button') && button.classList.contains('primary'),
      tableClass: !!table && table.classList.contains('tp__table__table'),
      cardClass: document.querySelector('#kit-card').classList.contains('tp__card'),
      disabledButton: document.querySelector('#kit-button-disabled button').disabled,
      customIcon: !!document.querySelector('#kit-button-icon-custom svg.icon-Ball path'),
      inputIcon: !!document.querySelector('#kit-input .tp__input-wrapper > svg.icon-Search path'),
      iconColor: getComputedStyle(document.querySelector('#kit-input svg')).fill,
      textColor: getComputedStyle(document.querySelector('#kit-input')).color,
      types: ['#kit-button', '#kit-form-submit'].map((id) => document.querySelector(id + ' button').type).join(),
      searchHidden: getComputedStyle(document.querySelector('#kit-select .tp__popup-menu__header')).display === 'none',
      dialogHidden: document.querySelector('#kit-dialog dialog').getBoundingClientRect().height === 0,
      buttonsInRow: document.querySelector('#kit-button').offsetTop === document.querySelector('#kit-button-secondary').offsetTop,
      emptyIcons: [...document.querySelectorAll('svg.svg-icon')].filter((svg) => !svg.firstChild).map((svg) => svg.dataset.testid),
      selectValue: document.querySelector('#kit-select').value,
    };
  })()`);
  check(structure.defined, 'every kit element is defined');
  check(structure.buttonClass, 'the button renders the text button classes');
  check(structure.tableClass, 'the table carries the table class');
  check(structure.cardClass, 'the card carries the card class');
  check(structure.disabledButton, 'the disabled button is disabled');
  check(structure.customIcon, 'the registered custom icon renders');
  check(structure.dialogHidden, 'a closed dialog takes no space');
  check(structure.buttonsInRow, 'buttons stand side by side');
  check(structure.emptyIcons.length === 0, `icons without a shape: ${structure.emptyIcons.join(', ')}`);
  check(await page.run(`document.fonts.ready.then(() => [...document.fonts].some((font) => font.status === 'loaded'))`),
    'the font is loaded from the server');
  check(structure.inputIcon, 'the input shows its icon');
  check(structure.iconColor === structure.textColor, `the icon has the text color, got ${JSON.stringify(structure)}`);
  check(structure.types === 'button,submit', `only a submit button submits, got ${structure.types}`);
  check(structure.searchHidden, 'a select without search has no search field');
  check(structure.selectValue === 'seriea', `the select starts at the selected option, got ${structure.selectValue}`);

  // Input by keyboard; a script change sends no events.
  await page.run(`document.querySelector('#kit-input input').focus()`);
  await page.type('Hallo');
  await sleep(150);
  const typedEvents = await page.run(`window.__kitEvents`);
  const typedValue = await page.run(`document.querySelector('#kit-input').value`);
  check(typedValue === 'Hallo', `typing reaches the value property, got ${typedValue}`);
  check(typedEvents.input >= 1, 'typing sends input events');
  await page.run(`document.querySelector('#kit-input').value = 'Script'`);
  const scriptEvents = await page.run(`window.__kitEvents`);
  check(scriptEvents.input === typedEvents.input && scriptEvents.change === typedEvents.change,
    'a script change sends no input or change events');

  // Checkbox by keyboard (Space), and back for the form check below.
  await page.run(`document.querySelector('#kit-checkbox input').focus()`);
  await page.key('Space');
  check(await page.run(`document.querySelector('#kit-checkbox').checked`) === false, 'Space unchecks the checkbox');
  await page.key('Space');
  check(await page.run(`document.querySelector('#kit-checkbox').checked`) === true, 'Space checks the checkbox again');
  check((await page.run(`window.__kitEvents.checkbox`)) >= 2, 'the checkbox sends change events');

  // Select by keyboard: open, move to the option before the selected one, pick it.
  const combo = `#kit-select button[role="combobox"]`;
  await page.run(`document.querySelector('${combo}').focus()`);
  await page.key('ArrowDown');
  await sleep(150);
  const opened = await page.run(`({
    expanded: document.querySelector('${combo}').getAttribute('aria-expanded'),
    focusRole: document.activeElement.getAttribute('role'),
    focusText: document.activeElement.textContent.trim(),
  })`);
  check(opened.expanded === 'true', 'ArrowDown opens the select list');
  check(opened.focusRole === 'option', `focus moves into the list, got ${opened.focusRole}`);
  check(opened.focusText.includes('Serie A'), `focus starts at the selected option, got ${opened.focusText}`);
  await page.key('ArrowUp');
  check((await page.run(`document.activeElement.textContent.includes('Liga')`)), 'ArrowUp moves to the previous option');
  await page.key('Enter');
  await sleep(150);
  check((await page.run(`document.querySelector('#kit-select').value`)) === 'premier', 'Enter picks the focused option');
  const selectEvents = await page.run(`window.__kitEvents`);
  check(selectEvents.selectInput >= 1 && selectEvents.selectChange >= 1, 'picking sends input and change events');
  check((await page.run(`document.querySelector('${combo}').getAttribute('aria-expanded')`)) === 'false', 'picking closes the list');
  const selectedText = await page.run(`document.querySelector('#kit-select .tp__select__selected').textContent`);
  check(selectedText.includes('<img'), 'the picked label is text: ' + selectedText);

  // Escape closes and returns the focus; Tab closes too.
  await page.key('ArrowDown');
  await sleep(120);
  await page.key('Escape');
  check((await page.run(`document.querySelector('${combo}').getAttribute('aria-expanded')`)) === 'false', 'Escape closes the list');
  check(await page.run(`document.activeElement === document.querySelector('${combo}')`), 'Escape returns the focus to the combobox');
  await page.key('ArrowDown');
  await sleep(120);
  await page.key('Tab');
  await sleep(120);
  check((await page.run(`document.querySelector('${combo}').getAttribute('aria-expanded')`)) === 'false', 'Tab closes the list');

  // The list opens upwards when there is no space below.
  const upward = await page.run(`(() => {
    const select = document.querySelector('#kit-select');
    select.style.marginTop = '80vh';
    select.querySelector('button[role="combobox"]').focus();
    return true;
  })()`);
  check(upward, 'the select can be moved to the bottom');
  await page.run(`document.querySelector('#kit-select').scrollIntoView({ block: 'end' })`);
  await sleep(200);
  await page.key('ArrowDown');
  await sleep(150);
  const geometry = await page.run(`(() => {
    const wrapper = document.querySelector('#kit-select .tp__select-wrapper').getBoundingClientRect();
    const popup = document.querySelector('#kit-select .tp__popup-menu').getBoundingClientRect();
    return { wrapperTop: wrapper.top, popupBottom: popup.bottom, popupTop: popup.top, popupHeight: popup.height };
  })()`);
  check(geometry.popupHeight > 0 && geometry.popupBottom <= geometry.wrapperTop + 2,
    `the list opens upwards: popup bottom ${geometry.popupBottom}, wrapper top ${geometry.wrapperTop}`);
  await page.key('Escape');
  await page.run(`document.querySelector('#kit-select').style.marginTop = ''`);

  // Tabs by keyboard, including the reversed keys in RTL.
  await page.run(`document.querySelector('#kit-tabs [role="tab"]').focus()`);
  check((await page.run(`document.querySelector('#kit-tabs').selected`)) === 'channels', 'the channels tab starts selected');
  await page.key('ArrowRight');
  check((await page.run(`document.querySelector('#kit-tabs').selected`)) === 'events', 'ArrowRight activates the next tab');
  await page.key('ArrowLeft');
  check((await page.run(`document.querySelector('#kit-tabs').selected`)) === 'channels', 'ArrowLeft activates the previous tab');
  await page.run(`document.documentElement.dir = 'rtl'`);
  await page.key('ArrowLeft');
  check((await page.run(`document.querySelector('#kit-tabs').selected`)) === 'events', 'in RTL ArrowLeft activates the next tab');
  await page.key('ArrowRight');
  check((await page.run(`document.querySelector('#kit-tabs').selected`)) === 'channels', 'in RTL ArrowRight activates the previous tab');
  await page.run(`document.documentElement.dir = 'ltr'`);
  await page.key('End');
  check((await page.run(`document.querySelector('#kit-tabs').selected`)) === 'events', 'End activates the last tab');
  check((await page.run(`window.__kitEvents.tabs`)) >= 1, 'tab changes send change events');
  await page.run(`document.querySelector('#kit-tabs').selected = 'report'`);
  check((await page.run(`document.querySelector('#kit-tabs').selected`)) === 'report', 'a script change sets the tab');

  // Dialog by mouse and keyboard; Escape closes and the focus returns.
  await page.run(`document.querySelector('#kit-dialog-open').scrollIntoView({ block: 'center' })`);
  await sleep(150);
  const buttonRect2 = await page.run(`(() => {
    const rect = document.querySelector('#kit-dialog-open button').getBoundingClientRect();
    return { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 };
  })()`);
  await page.mouseClick(buttonRect2.x, buttonRect2.y);
  await sleep(200);
  check((await page.run(`document.querySelector('#kit-dialog').open`)) === true, 'the button opens the dialog');
  check(await page.run(`document.querySelector('#kit-dialog').contains(document.activeElement)`), 'the focus is inside the dialog');
  await page.key('Escape');
  await sleep(200);
  check((await page.run(`document.querySelector('#kit-dialog').open`)) === false, 'Escape closes the dialog');
  check(await page.run(`document.activeElement.closest('tp-button')?.id === 'kit-dialog-open' || document.activeElement.id === 'kit-dialog-open'`),
    'the focus returns to the opening button');
  check((await page.run(`window.__kitEvents.dialogClose`)) >= 1, 'a user close sends a close event');

  await runDetails(page);

  // Markup in labels and options stays text.
  const xss = await page.run(`({
    label: document.querySelector('#kit-input-xss label')?.textContent ?? '',
    selectImgs: document.querySelectorAll('#kit-select img').length,
    propImgs: document.querySelectorAll('#kit-select-prop img').length,
    propText: document.querySelector('#kit-select-prop .tp__select__selected')?.textContent ?? '',
  })`);
  check(xss.label === '<img src=x onerror=alert(1)> als Text', 'the input label stays text: ' + xss.label);
  check(xss.selectImgs === 0 && xss.propImgs === 0, 'no option becomes an image');
  check(xss.propText.includes('Eintrag eins'), 'the property select shows its value');

  // The form sees the kit controls.
  await page.run(`document.querySelector('#kit-select-prop').value = 'xss'`);
  const form = await page.run(`Object.fromEntries(new FormData(document.querySelector('#kit-form')).entries())`);
  check(form['kit-text'] === 'Script', 'the form carries the input value: ' + JSON.stringify(form));
  check(form['kit-check'] === 'on', 'the form carries the checkbox');
  check(form['kit-league'] === 'premier', 'the form carries the select value: ' + JSON.stringify(form));

  // A reset brings the start values back; text set by script stays inside the button.
  await page.run(`document.querySelector('#kit-form').reset()`);
  await page.run(`document.querySelector('#kit-button').textContent = 'Neuer Text'`);
  await sleep(100);
  const reset = await page.run(`({
    input: document.querySelector('#kit-input').value,
    error: document.querySelector('#kit-input-error').value,
    checkbox: document.querySelector('#kit-checkbox').checked,
    select: document.querySelector('#kit-select').value,
    button: document.querySelector('#kit-button button').textContent,
  })`);
  check(JSON.stringify(reset) === JSON.stringify(
    { input: '', error: 'ungueltig', checkbox: true, select: 'seriea', button: 'Neuer Text' }),
  `reset and new text: ${JSON.stringify(reset)}`);

  // Later attribute changes and moving an element keep working.
  await page.run(`document.querySelector('#kit-input').setAttribute('label', 'Neues Feld')`);
  check((await page.run(`document.querySelector('#kit-input label').textContent`)) === 'Neues Feld', 'a later label attribute updates');
  await page.run(`(() => {
    const select = document.querySelector('#kit-select');
    const parent = select.parentNode;
    parent.removeChild(select);
    parent.appendChild(select);
  })()`);
  await sleep(150);
  await page.run(`document.querySelector('${combo}').focus()`);
  await page.key('ArrowDown');
  await sleep(150);
  check((await page.run(`document.querySelector('${combo}').getAttribute('aria-expanded')`)) === 'true', 'a moved select still opens');
  await page.key('Escape');

  // Screenshots in both themes at desktop and phone width.
  await page.run(`document.querySelector('#kit-form').scrollIntoView()`);
  await sleep(200);
  const colors = [];
  for (const name of ['dark', 'bright']) {
    await applyTheme(page, themes[name]);
    colors.push(await page.run(`getComputedStyle(document.querySelector('#kit-input input')).color`));
    // The page has no color of its own, the parent draws it.
    await page.run(`document.documentElement.style.background = 'var(--theme-brand-page)'`);
    for (const [part, id] of [['', 'kit-form'], ['-lower', 'kit-tabs']]) {
      await page.shot(`${name}${part}`, () => page.run(`document.querySelector('#${id}').scrollIntoView()`));
    }
    for (const [part, open] of [['select', `document.querySelector('${combo}').click()`],
      ['dialog', `document.querySelector('#kit-dialog').showModal()`]]) {
      await page.shot(`${name}-${part}`, async () => {
        await page.run(`document.querySelector('#kit-dialog').close(); document.querySelector('#kit-select').scrollIntoView({ block: 'center' })`);
        await sleep(150);
        await page.run(`if (document.querySelector('${combo}').getAttribute('aria-expanded') === 'false') { ${open} }`);
      });
    }
    await page.run(`document.querySelector('#kit-dialog').close()`);
  }
  check(colors[0] !== colors[1], `a theme change reaches the page without a reload: ${colors.join(', ')}`);
  await page.run(`document.documentElement.dir = 'rtl'`);
  await page.shot('rtl', () => page.run(`document.querySelector('#kit-form').scrollIntoView()`));
  await page.run(`document.documentElement.dir = 'ltr'`);

  check(page.errors.length === 0, `errors on the page: ${page.errors.join(', ')}`);
  const policyHits = page.consoleLog.filter((line) => /Content Security Policy|Refused to|violates/i.test(line));
  check(policyHits.length === 0, `policy violations in the console: ${policyHits.join(', ')}`);
}

const server = await startServer();
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'plugin-ui-'));
let page;
try {
  page = await openBrowser(root, `${server.url}/theme.html`, { shotDir });
  await until('the theme page is there', () => page.run(`document.readyState === 'complete' && !!document.body`));
  const themes = { dark: await readTheme(page, 'dark'), bright: await readTheme(page, 'bright') };
  await runHeadPage(page, `${server.url}/head.html`);
  await page.send('Page.navigate', { url: `${server.url}/menu.html` });
  await until('the demo page is there', () => page.run(`location.pathname === '/menu.html' && document.readyState === 'complete'`));
  await applyTheme(page, themes.dark);
  await run(page, themes);
  console.log('ok: plugin ui kit');
} catch (error) {
  console.error(`FAILED: plugin ui kit: ${error.message}`);
  if (page) {
    console.error('page errors: ' + page.errors.join(', '));
    console.error('console: ' + page.consoleLog.slice(-10).join(' | '));
  }
  process.exitCode = 1;
} finally {
  page?.close();
  server.close();
  fs.rmSync(root, { recursive: true, force: true });
}
process.exit();
