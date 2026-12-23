# Mappings in the Web UI

**Settings > Mappings** edits the mapping files behind `mapping_path` as raw YAML text: one `mapping.yml`, or,
for a directory, every `.yml` and `.yaml` file below it, searched recursively. Hidden entries (names starting
with `.`), backup files ending in `~`, and `.swp` editor temp files are ignored. The files merge in order of
their file name, with ties (the same file name in different subdirectories) broken by the full path - so
`b/a.yaml` comes before `a/z.yml`, not in relative-path order. Definitions with the same mapping id merge across
files in that order: mapper and counter lists are appended, the first file's stage and `match_as_ascii` win, and
a different stage for the same id is an error. The file list shows each file in merge order with the
mapping ids it defines; a dot marks the file with unsaved changes. On narrow screens the list sits above the
text. Creating, renaming, deleting, or splitting files is not part of this page - manage the file set on disk.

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
