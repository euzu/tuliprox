# Mappings in the Web UI

**Settings > Mappings** edits the mapping files behind `mapping_path` as raw YAML text: one `mapping.yml`, or,
for a directory, every `.yml` and `.yaml` file below it, searched recursively. Hidden entries (names starting
with `.`), backup files ending in `~`, and `.swp` editor temp files are ignored. The files merge in order of
their file name, with ties (the same file name in different subdirectories) broken by the full path - so
`b/a.yaml` comes before `a/z.yml`, not in relative-path order. Definitions with the same mapping id merge across
files in that order: mapper and counter lists are appended, the first file's stage and `match_as_ascii` win, and
a different stage for the same id is an error. The file list shows each file in merge order with the
mapping ids it defines; a dot marks the file with unsaved changes. On narrow screens the list sits above the
text. Creating, renaming, deleting and splitting files is described in
[Managing the file set](#managing-the-file-set).

```yaml
# config.yml
mapping_path: ./config/mappings.d
```

When no mapping file is found, the page shows this hint instead of an editor.

A mapping file with an error (broken YAML, a mapper syntax error, or text that is not UTF-8) does not lock the Web UI:
it loads without mappings, the log names the file, and this page stays reachable for the repair. A file is checked as
soon as it is shown, so its error appears without typing (this needs the config write permission).

## Access

The page needs the **config read** permission (`config.read`). Editing, the background check, and saving need
**config write** (`config.write`). Without it the text is read-only, no check runs, and there is no Save button.

## Editing and checking

The editor is a text field with line numbers and coloured syntax. Tab inserts two spaces; Escape followed by Tab leaves the
field. About 800 ms after the last keystroke, the text goes to the check endpoint
(`POST /api/v1/config/mapping-files/check`), which validates the **complete mapping set** with the edited text
in place of its file - the same checks a save runs, without writing anything. Answers to older texts are
ignored. Save stays disabled while a check is running, after a failed check, and while the file changed
elsewhere. If the check request itself fails (network or server error), Save is available again right away;
the server validates the text on save anyway. A text edited back to the saved text restores the result the saved
text was last checked with - a broken file on disk therefore keeps its error instead of turning valid. If the
saved text was never checked, editing back to it schedules a check.

A failed check shows the server message with its line breaks kept, plus line and column when the server sends
them. For a YAML error, the gutter marks the file line and the **Go to line** button next to the message moves
the cursor there. For a mapper script error, line and column point into the
**script**, not into the file - the message says "in the script" and no file line is marked. An error in
another file of the set names that file.

## Test run

Below the editor, the **Test run** panel previews the edited text before it is saved. Pick the mapping id
(ids are read from the edited text), the input, an optional search text, and the limit, then start the run.
The panel sends the edited text to `POST /api/v1/config/mapping-files/test`. The server validates the
complete mapping set with that text in place of its file, exactly like the check endpoint, and answers a
syntax error with the same message, file, line, and column. Nothing is written, and the live mappings do
not change.

The channels come from the stored playlist of the chosen input on disk. The test run never asks a provider
or another server for a playlist. An input without a stored playlist answers with an error instead of an
empty result. The server streams the stored playlist and stops when the limit of matched channels is
reached, after 20000 inspected channels, or after 5 seconds. Only one test run runs at a time; a second
request answers with status 429. The result counts the inspected channels and says whether the run stopped
early.

Each matched channel shows its name and group before the mapping, the changed fields with the old and the
new value side by side, the channels the mapping adds (for example favourites) with name and group, the
number of matched rules, and any diagnostics. A channel that matched a rule without changing a field is
listed with no changes. Stream addresses are never part of the answer: a changed url field only reports
that it changed, and resolved `${env:...}` values stay hidden. The search text matches a case-insensitive
part of the stored channel name or group, and the limit defaults to 20 and is clamped between 1 and 100.
Counters of a mapping are not part of the preview, because they count over a whole target playlist.

The result stays on screen while you keep typing and is marked outdated as soon as the text differs from
the text the run used. Starting a newer run discards the answer of an older one when it arrives late.
Switching to another file clears the panel.

Switching to another file and reloading the browser page ask first while changes are unsaved. Leaving the page
through the sidebar keeps the draft. The **Reload (discard my changes)** button in the changed-elsewhere banners
is the exception: it asks nothing and discards the draft at once, so click it only when the reload is really
wanted. (The conflict dialog after a rejected save does ask first, before that same reload runs.)

## Saving

Save writes the file hash-checked (`PUT /api/v1/config/mapping-files/{name}`). If the file changed on disk
since it was read (409), a dialog asks whether to load the version from disk - the own text is lost - or to
keep editing; saving stays rejected until the reload. The page never overwrites silently. A successful save
confirms with a toast, keeps the new hash for the next save, and reloads the mappings like a hand edit of the
file.

Windows line ends of a file are kept.
A file that is not valid UTF-8 text is listed, but can only be corrected on disk.

## Managing the file set

The buttons above the editor work on the file set when `mapping_path` points to a directory. They are locked while a
file has unsaved changes:

- **New file** creates an empty mapping file. A subdirectory in the name (`sports/20_teams.yml`) must exist already.
- **Rename file** changes the name and with it the place in the merge order. File names are compared as text, so
  `10_a.yml` comes before `2_b.yml`.
- **Move mapping** takes one mapping with its comments out of the open file and puts it into another file, or into a new
  one. This is how a large file is split. A mapping in a form that can not be cut out line by line, for example a
  one-line `mapping: [{...}]`, has to be moved by hand.
- **Delete file** removes the file after a confirmation.

Each dialog asks the server for a preview while you type: it shows the new merge order, or the reason why the change is
refused. Nothing is written before you confirm.

Over the API, `POST /api/v1/config/mapping-files/changes` (and the
`change_mapping_files` MCP tool) applies a list of `create`, `save`, `rename`, and `delete` operations in one
request. It needs `config.write` and `config.read`, because the answer holds the text of every file. The hashes and
texts come from `GET /api/v1/config/mapping-files` (`list_mapping_files` over MCP). That list accepts
`?name=<file>` (the `name` argument over MCP) to read one file alone. When all texts together exceed the MCP
response limit (`mcp.max_response_bytes`), the MCP answer leaves the texts out, keeps name, hash and
`mapping_ids`, and says so with `texts_omitted` and a `note`; read the file then by its name. A single file
over the limit needs a higher limit or the REST API.

- Every `save`, `rename`, and `delete` carries the current `hash` (`409` on conflict). Moving a mapping id between
  files is a `save` of both files (or `create` plus `save`) in one request; deleting the last definition of a used
  mapping id is refused.
- Names of new files are relative with `/` separators, without a backslash or `..`, and end in `.yml` or `.yaml`. No
  component is empty, starts with `.`, or ends in `~` or `.swp`. The whole name has at most 200 bytes, the part after
  the last `/` at most 140. Parent directories must already exist inside
  `mapping_path`, and a directory below it must not be a symlink.
- Symlinks and files with a symlink to them cannot be renamed or deleted, the last remaining file cannot be deleted, and `create`/`rename`/`delete`
  are refused when `mapping_path` is a single file.
- With `"dry_run": true`, all checks and full validation run without writing or reloading, returning the projected file
  list in merge order.
- On a real write, saved, renamed and deleted files are backed up first, and everything is reloaded once. When a step
  fails, the files changed before are restored in reverse order. The answer says so when that also failed. The files
  are written one after the other: if the server itself stops in between, compare them with the backups.
- Every file is compared again at the moment it is changed. When someone else edited, created or removed it in the
  meantime, the request answers `409` and the earlier changes of the request are undone. A file that disappears earlier,
  while the request is prepared, gives `400`, `404` or `500`; nothing was changed then, so load the file list again.
- Undoing leaves a file alone when it was edited again; the answer is then `500`. The backups are
  copied before the first change, an edit made after that is not in them. New files have no backup.
- Saves and renames happen in one step on Linux. On other systems, and on file systems that cannot do that (some
  network mounts), the name is free or the file is empty for a moment. If the server stops right then, look for hidden
  files that end in `.tmp` in the same directory. One can hold the new text of the save, another one the file from
  before it. Compare them with the backup before you decide which one to put back.

When the mapping files change elsewhere (another tab, a save through the API, a hand edit), the page reloads
the list if nothing is unsaved. With unsaved text it only shows a hint; the reload button there discards the
draft.

One case does not reach the page: if a hand edit makes a mapping file invalid, the watcher reports a reload
failure (an error toast and a log entry) but sends no mapping-change event, so the page neither refreshes its
list nor shows the hint above - it keeps showing the text it loaded before. Fix the file on disk and the watcher
reloads successfully, and the page then updates. To see the current file text at once, reload the browser page:
the broken file then opens with its check error, ready to repair.

See [mapping.yml (Mapper DSL & Logic)](./mapping-dsl.md) for the file format and the
[REST API cookbook](../rest-api-cookbook.md#configuration) for the mapping-file endpoints.
