# Custom UI

A plugin can add its own pages and panels to the admin web UI. Each one is an HTML document, with its scripts, in a
sandboxed frame. The plugin's JavaScript never runs in the admin page.

## Sandboxed frames

A frame is an `<iframe sandbox="allow-scripts" referrerpolicy="no-referrer">`, with no `allow-same-origin`
(`frontend/src/app/components/plugins/plugin_frame.rs`). It has an opaque origin. It cannot read the admin page's
storage, cookies or DOM, and its requests carry no tuliprox credentials.

The frame document is served by the host at `{web_ui_path}/plugins/{id}/ui/{path}`. The route needs no authentication,
because an iframe `src` carries no token. It is safe because everything it serves runs in an opaque origin. It answers
`404` for an unknown id, a plugin that is not `enabled`, an unsafe path, a file type that is not on the allowlist, and
any read error. The allowlist is `html`, `css`, `js`, `mjs`, `json`, `svg`, `png`, `jpg`, `jpeg`, `gif`, `webp`, `ico`,
`woff`, `woff2` and `txt`. Every response carries the content security policy below, copied from
`backend/plugins/src/ui_assets.rs` (`FRAME_CSP`). It also carries `X-Content-Type-Options: nosniff`, a
`Referrer-Policy` of `no-referrer`, a `Cross-Origin-Resource-Policy` of `cross-origin`, and `Cache-Control: no-cache`:

```text
default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'none'; frame-ancestors 'self'; sandbox allow-scripts
```

What the policy means in practice:

- Scripts load from the plugin's own origin only. Inline scripts are blocked. The template loads `menu.js` from a file.
- `connect-src 'none'` blocks every `fetch`, `XMLHttpRequest` and `WebSocket` from the frame. All data goes through the
  bridge.
- `frame-ancestors 'self'` allows the frame only inside the admin page.
- The `sandbox` directive also applies when the document is opened as a top-level page, so it gets an opaque origin too.

Each file served is at most 16 MiB (`MAX_ASSET_BYTES`). Only files under the package's `ui/` directory are served.

Navigation is not covered by the policy. A frame can still leak what it holds by navigating itself. For that reason
slot contexts never carry stream or catch-up URLs. See [Security Model](./security.md).

## Declaring a frame

Frames are declared in the manifest under `ui.contributions`. The template declares one menu page:

```yaml
ui:
  contributions:
    - slot: menu
      title: My plugin
      title_key: menu.title
      element: ui/menu.html
```

`element` is the frame document, relative to the package root. The package must contain that file.

## Slots

A contribution goes in one of nine slots. The slot ids are those of `SlotId` in `packages/plugin-ui-types/index.d.ts`,
and the same names are used in the manifest:

| Slot | Where it shows |
| --- | --- |
| `menu` | A page in the main menu |
| `config-section` | The plugin's settings form |
| `config-tab` | A tab on the config page. Each contribution is its own tab, next to the `ui.config_tab` tab if the plugin also has one |
| `source-editor-tile` | A frame on the source editor canvas, shared by every contributing plugin. Not an input or output: a provider's sidebar tile is `ui.input_tile` / `ui.output_tile` ([Source editor tiles](./settings.md#source-editor-tiles)) |
| `dashboard-card` | A card on the dashboard |
| `playlist-explorer-action` | An action on the selected channels of the playlist explorer |
| `channel-detail-panel` | A panel in the series view of the playlist explorer; for live and VOD channels, an entry in the channel's menu that opens the panel in a dialog |
| `epg-overlay` | An overlay on the EPG, for the focused programme |
| `setup-wizard-step` | Accepted but never shown: the setup wizard runs before any plugin is loaded. The install review warns about it |

Slots with no subject send `null` as their context.

## Contexts

The frame's `tuliprox.context` value depends on the slot. The types are in `packages/plugin-ui-types/index.d.ts`:

- `channel-detail-panel`: `{ channel }`
- `epg-overlay`: `{ channel, programme }`, where `programme` is `null` when no programme is focused
- `playlist-explorer-action`: `{ channels }`, an array of the selected channels
- every other slot: `null`

A channel context has `virtualId`, `name`, `title`, `group`, `itemType`, and optionally `epgChannelId` and `inputName`.
A programme context has `title`, `start` and `stop` in Unix seconds, and optionally `description` and `category`.
Neither carries a URL.

## Bridge API

tuliprox serves the bridge next to each plugin's own UI files, at `{web_ui_path}/plugins/<id>/ui/_sdk/bridge.js`, so a
page at the root of `ui/` loads it as `_sdk/bridge.js` under any `web_ui_path`. A page in a subfolder uses
`../_sdk/bridge.js`. The name `ui/_sdk/` is reserved: a package that contains it is refused. The template's
`ui/menu.html` does this:

```html
<script src="_sdk/bridge.js"></script>
<script src="menu.js"></script>
```

`window.tuliprox` exposes these members, from `backend/app/src/api/endpoints/plugin_bridge.js`. The frame can only use
what the parent has sent by the time `ready` resolves.

| Member | Purpose |
| --- | --- |
| `ready` | A promise that resolves when the parent has sent `init` |
| `pluginId`, `slot`, `locale`, `dir`, `theme`, `context` | The values the parent sent |
| `rpc(method, payload)` | Calls a manifest-declared `rpc_exports` method. Resolves with the result |
| `toast(severity, message)` | Shows a toast. Severity is `info`, `success`, `warning` or `error` |
| `t(key, params)` | Looks up a string in the plugin's locale. `{name}` placeholders take `params` |
| `resize(height?)` | Sets the frame height. Without an argument it reports the document height. The bridge also does this by itself when the document size changes |
| `on(event, callback)` | Listens to `init`, `locale`, `theme` or `context`. Returns an unsubscribe function |

The bridge posts messages with the envelope `{ tlpx: 1, type, ... }`. The message set is:

- Frame to parent: `ready`, `rpc` with `id`, `method` and `payload`, `toast` with `severity` and `message`, `resize`
  with `height`.
- Parent to frame: `init`, `locale`, `theme`, `context`, and `rpc-result` with `id`, `ok` and `result` or `status` and
  `error`.

The bridge reads only messages whose source is the frame's parent window. It answers `rpc-result` only for ids it issued.

Calls from the frame go to the parent, which makes the authenticated request for the frame. The frame never holds a
token. The parent calls `POST /api/v1/plugins/{id}/rpc/{method}` for a method the manifest declares
(`frontend/src/services/plugin_ui_service.rs`).

The parent applies these limits before it sends anything (`plugin_frame.rs`):

- A message from a frame is not parsed above 128 KiB.
- A method that is not in the plugin's `rpc_exports` is answered at once with status `404`.
- An rpc payload is at most 64 KiB.
- At most 8 calls are in flight, and a frame may send 5 calls per second with a burst of 10. Over that the frame gets
  status `429`, `rate limit exceeded`.
- An error text handed to the frame is at most 500 characters.

## Toasts and resize

Toasts pass through the parent and are shown as `<plugin name>: <message>`. The message is plain text with control
characters dropped (newlines are kept) and is cut at 300 characters. Toasts are rate limited per plugin: a burst of 3,
then one every 2 seconds. A toast over the limit is dropped (`frontend/src/services/toastr_service.rs`).

The frame reports its height with `resize`. The parent clamps the value to 80 to 2000 CSS pixels. A frame starts at
200 pixels. The theme tokens the frame receives are a fixed list of CSS custom properties, not the whole computed
style (`THEME_TOKENS` in `plugin_frame.rs`). `--color-scheme` comes with them and sets the
`color-scheme` of the frame, so that `light-dark()` in a value picks the same side as the app. A theme change in the web
UI reaches an open frame at once, with no reload.

## UI kit

The server also delivers a style sheet and a script for frame pages, next to the bridge and with the same headers:

- `_sdk/ui.css`: the component styles of the web UI, compiled for a frame page. It uses only the theme tokens above
  and variables it defines itself. The font `_sdk/montserrat-regular.woff` comes with it; a frame without the file
  falls back to a system font. The field rules apply only to the fields of the kit, and headings and lists of the
  page keep their own look.
- `_sdk/ui.js`: custom elements in the light DOM that render the class names of the web UI components, so the styles
  apply. A page sets all text as text. Markup in a label or an option stays text.

Load both files from a page at the root of `ui/`, like the bridge:

```html
<link rel="stylesheet" href="_sdk/ui.css">
<script src="_sdk/bridge.js"></script>
<script src="_sdk/ui.js"></script>
<script src="menu.js"></script>
```

Element names, attribute names, property names and event names of the kit are stable. A later server version keeps
them and only adds new ones, so a page built against this kit keeps working without a new build of the plugin.

- `tp-button`: attributes `label`, `icon`, `variant` (`primary` or `secondary`), `disabled`,
  `aria-label`, `name`; properties `label`, `icon`, `variant`, `disabled`; event `click` (from the inner button).
- `tp-icon-button`: attributes `icon`, `label`, `aria-label`, `variant`, `disabled`, `name`; properties
  `icon`, `label`, `variant`, `disabled`; event `click` (from the inner button).
- `tp-checkbox`: attributes `label`, `checked`, `disabled`, `name`, `aria-label`; properties `checked`,
  `disabled`, `label`; events `input` and `change` (from the inner checkbox).
- `tp-input`: attributes `label`, `type`, `placeholder`, `error`, `required`, `disabled`, `icon`, `value`,
  `name`, `aria-label`, `min`, `max`, `step`, `maxlength`, `readonly`; properties `value`, `icon`, `disabled`,
  `required`, `label`; events `input` and `change` (from the inner input).
- `tp-select`: attributes `label`, `value`, `error`, `required`, `disabled`, `icon`, `searchable`,
  `aria-label`, `name`; properties `value`, `options`, `disabled`, `required`, `label`; events `input` and
  `change` on a user pick.
- `tp-table`: no attributes or properties and no events; it styles the native `table` inside it.
- `tp-card`: no attributes or properties and no events; a card around its children.
- `tp-tabs`: attributes `selected`, `side`; property `selected`; event `tabchange` with `detail` `{id}`
  on a user pick.
- `tp-dialog`: attributes `label`, `open`; properties `open`, `label`, methods `showModal()` and `close()`;
  event `close` on a user close.

Notes per element:

- `tp-button` takes its text from the `label` attribute or from its text content. `variant="primary"` fills the
  button, `variant="secondary"` marks it as the other action. An empty `variant` is the default button. The
  sandbox of the frame blocks form submits, so a page reacts to the `click` and not to a `submit` event.
- `tp-icon-button` shows one icon. Its accessible name is the `label` (or `aria-label`) attribute, or the icon name.
  With the `Delete` icon it takes the danger colour of the web UI remove buttons.
- `tp-checkbox` renders a visible `label` text when the attribute is set. Without a label, set `aria-label` for
  screen readers. The inner checkbox takes part in a form under the `name` attribute.
- `tp-input` renders a label above the field and an error line below it. `required` adds the marker of the web UI.
  The inner input takes part in a form under the `name` attribute. `type` defaults to `text`.
- `tp-select` is a single-choice list. Its options are child `option` elements or the `options` property, an array of
  `{value, label, disabled}` objects or plain values. The `selected` option or the `value` attribute sets the start
  value. With `searchable` the open list has a filter field. The list opens upwards when there is no space below and
  scrolls when it is too long, so it stays usable in a small frame. The element itself is the form control under its
  `name` attribute.
- `tp-table` wraps a native `table` child and gives it the classes of the web UI table. Write the table markup as
  usual; this kit does not build rows or cells.
- `tp-tabs` builds its tab list from its children. A panel is a direct child with a `data-label` attribute, with an
  optional `data-icon` and a `data-tab` id. A changed `data-label` or `data-icon` shows at once. The `selected` tab id
  sets the start tab. `side` shows the tabs as a list
  beside the content on wide frames.
- `tp-dialog` is a native modal dialog with the web UI dialog look. Its children are the dialog content. A modal
  dialog keeps the focus inside, closes with Escape, and returns the focus to the element that opened it.

Rules that hold for every element:

- `value`, `checked` and `disabled` are properties. A change by the user sends the events in the table; a change by
  script sends none. `tp-input`, `tp-checkbox` and `tp-select` take part in a form and in its reset.
  A form with a `required` select without a value is not valid.
- A disabled button sends no `click`, also not from a script. `focus()` on a button, field, checkbox or select moves
  the focus to the control inside.
- Escape in an open select closes only its list, not a dialog around it.
- Buttons take Enter and Space. In a select, Up, Down, Home, End, Enter, Escape and Tab move in the list and close
  it. In tabs, Left and Right move (reversed in a right-to-left document), as do Up and Down, Home and End.
- Attribute changes after the page loaded update the control, and elements work when a page creates them with
  `document.createElement` and appends panels, options or tables later.
- Icons take the text colour by default. The built-in icon names are `Search`, `Refresh`, `Delete`, `Edit`, `Add`,
  `Settings`, `Warn`, `Help`, `PlayArrow`, `Pause`, `Clipboard`, `Download`, `Save`, `Copy`, `Star`, `Calendar`,
  `Clock`, `User`, `Link`, `Popup`, `ChevronDown`, `ArrowDown`, `CheckMark` and `Error`. The names `Menu`,
  `QuestionMark`, `Trash` and `Remove` work as aliases for `Popup`, `Help` and `Delete`. A page adds its own icons
  with `window.tuliproxUi.registerIcon(name, {viewBox, path})`, where `viewBox` defaults to `0 0 24 24`.
  Elements that already use the name show the icon at once.

A complete small page (`ui/menu.html` plus its script file `ui/menu.js`, since the frame policy blocks inline
scripts):

```html
<!doctype html>
<html>
  <head>
    <meta charset="utf-8" />
    <link rel="stylesheet" href="_sdk/ui.css" />
  </head>
  <body>
    <tp-input id="query" label="Search" icon="Search" placeholder="Type to filter"></tp-input>
    <tp-select id="league" label="League" searchable>
      <option value="first">First league</option>
      <option value="second">Second league</option>
    </tp-select>
    <tp-checkbox id="live-only" label="Live only" checked></tp-checkbox>
    <tp-button id="apply" icon="Refresh" variant="primary">Apply</tp-button>
    <script src="_sdk/bridge.js"></script>
    <script src="_sdk/ui.js"></script>
    <script src="menu.js"></script>
  </body>
</html>
```

```js
const query = document.getElementById("query");
const league = document.getElementById("league");
const liveOnly = document.getElementById("live-only");
document.getElementById("apply").addEventListener("click", async () => {
  const tuliprox = window.tuliprox;
  await tuliprox.ready;
  const result = await tuliprox.rpc("guide", {
    query: query.value,
    league: league.value,
    liveOnly: liveOnly.checked,
  });
  tuliprox.toast("info", String(result.count) + " entries");
});
```

The menu page of `plugins/examples/template` is a smaller start for a new plugin.

The types for the elements and for `window.tuliproxUi` are in `packages/plugin-ui-types` (see [Types](#types)).

## Localisation

Locale files are flat JSON objects of strings in `ui/locales/<lang>.json`. For example, `plugins/examples/template/ui/locales/en.json`:

```json
{
  "menu.title": "My plugin",
  "menu.hint": "This page is served by the plugin inside a sandboxed frame.",
  "menu.show_toast": "Show toast",
  "menu.toast": "Hello from my plugin"
}
```

- The manifest lists the languages in `ui.locales`. The fallback language is `en`, and it must be present.
- A `title_key` in a contribution refers to a key in these files.
- A locale file is at most 1 MiB.
- The bridge sends the matching locale to the frame at `init` and `locale`.

## rpc_exports

A frame can call the plugin only through methods the manifest declares under `ui.rpc_exports`. Each entry has a `name`
(kebab-case, at most 64 characters), a `kind` of `read` or `write`, and an optional `mcp` flag and `description`.

```yaml
ui:
  rpc_exports:
    - name: get-fixtures
      kind: read
      mcp: true
      description: Upcoming fixtures for the tracked leagues.
      input_schema: rpc/get-fixtures.schema.json
```

This example is from `plugins/examples/sports-enricher/manifest.yml`.

- A `write` method needs the `SystemWrite` permission on the calling request.
- `input_schema` is required when `mcp: true`.
- `audience` is `admin` (the default) or `player`. An `admin` method is served to the plugin UI frames, the MCP tools and
  `POST /api/v1/plugins/{id}/rpc/{method}`. A `player` method is served only to playlist users on
  `POST /api/v1/me/plugins/{id}/rpc/{method}`; it is never an MCP tool and the admin route answers `404` for it.
  `audience: player` requires `kind: read`, an `input_schema` and `mcp: false`, and it cannot be combined with
  `input_scoped`; the manifest parser rejects every other combination at install and at load. Its file is validated
  with the same schema subset as settings, and the payload is checked against it before the plugin is called.
- Three optional fields shape the MCP side: `destructive` (only with `kind: write`), `output_schema` (a package-relative
  schema the result is checked against) and `input_scoped` (the method works per configured input and gets it as
  `{"args": …, "input": …}`). See
  [Events, Notifications and Providers](./events-notifications-inputs.md#mcp-tools) for annotations, output schemas,
  input-scoped payloads and the pagination convention.
- The description is shown in the install review, with control characters removed and at most 512 characters kept.
- The request body is at most 64 KiB and the result at most 256 KiB. A result that contains a resolved secret is
  redacted.
- The host checks a call in this order and answers: unknown plugin `404`, plugin not `enabled` `409`, method not
  declared `404`, `write` method without `SystemWrite` `403`, payload too large `413`, rate limit exceeded `429` with
  `Retry-After` (10 per second, burst 20, per plugin), payload not JSON `400`, payload fails `input_schema` `422`
  (`backend/plugins/src/rpc.rs`).
- A call never counts against the plugin's circuit breaker, so a UI cannot disable a plugin by clicking.

### Player methods and managed channel references

A `player` method never learns who called and never handles virtual ids. Where a player cannot be handed an id, the
plugin answers with a **managed channel reference**:

```yaml
ui:
  rpc_exports:
    - name: get-player-events
      kind: read
      audience: player
      mcp: false
      description: Sports events with the channels of the caller's playlist.
      input_schema: rpc/get-player-events.schema.json
```

```json
{"managed_channel_ref": {"destination": "target", "name": "Main TV", "id": "matchday-event-401547417"}}
```

`destination` is `target` or `input`, `name` is the binding the plugin reconciled under (its
`managed_channel_hooks` request `name`) and `id` is the managed channel id it returned from `reconcile`. The host walks
the answer once (at most 32 levels deep and 2000 references in all) and replaces each reference in place with

```json
{"channel": {"virtual_id": 120345, "name": "NFL: Lions @ Bears", "logo": "https://…"}}
```

of the caller's own target playlist. `logo` is omitted when empty. The host resolves a reference only when

- `destination`/`name` is the caller's target or an input that target consumes,
- the item id (`MANAGED_CHANNEL_ID_PREFIX` plus the sha256 of the plugin id and the binding, the same formula
  `managed_channel_hooks` creates managed channels with) is a live item of the caller's playlist,
- the caller's content filter allows the channel.

A reference the caller cannot play is **removed**: the whole element when it sits in an array, otherwise `"channel": null`
with the reference member gone. A managed channel inside a failover group resolves to the group's virtual id, the id
players actually see. Input names, provider ids and upstream URLs never appear in the answer; an answer with more than
2000 references, or a reference nested deeper than 32 levels, fails the call with `502 too_many_channel_refs`.

Every player method the caller may call is listed under `plugin_rpc` in `GET /api/v1/me/capabilities`. See
[Player & Integration API](../player-api.md#414-plugin-functions) for the route, its gates and the client contract.

See [Events, Notifications and Providers](./events-notifications-inputs.md#mcp-tools) for the MCP side.

## Types

The TypeScript types are in `packages/plugin-ui-types` (`@tuliprox/plugin-ui-types` 1.0.0, `index.d.ts`). The package
is marked `private` in its `package.json`, so it is not published to npm. Use it from this repository, for example by
copying `index.d.ts`. It has types only and no runtime code. It describes the bridge object, the message envelopes, the
slot contexts, the DTOs and the UI kit elements with `window.tuliproxUi`.

The template's `ui/menu.ts` declares the few bridge types it uses inline and does not import the package. It is the
source of the compiled `ui/menu.js`. Compile it before packaging, since the packaging script ships the `.js` and not
the `.ts` (see [Packaging](./packaging.md)). The command is in the header of `plugins/examples/template/ui/menu.ts`:

```sh
npx -p typescript tsc --strict --target es2020 --lib es2020,dom --noEmitOnError false ui/menu.ts
```
