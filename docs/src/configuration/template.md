# 🧩 Pillar 5: `template.yml` (Macros & DRY)

In a large IPTV setup, you will quickly realize that you are repeating the same regular expressions (Regex)
or complex filters (like blocking Adult content) across dozens of targets and mappings.

This leads to unreadable and highly unmaintainable configurations. Tuliprox solves this elegantly using **Templates**
(applying the DRY principle: Don't Repeat Yourself).

You define complex strings or regex patterns exactly once. Afterward, you can invoke them in all other configuration files
(like `source.yml` or `mapping.yml`) by wrapping the template name in exclamation marks: `!MACRO_NAME!`.

---

## Top-level entries

```yaml
templates:
  - name: DELIMITER
    value: '[\s_-]*'
```

## Structure & Variable Resolution

```yaml
templates:
  # A simple regex snippet for delimiters (spaces, underscores)
  - name: DELIMITER
    value: '[\s_-]*'

  # A capture-group regex for common TV qualities
  - name: QUALITY
    value: '(?i)(?P<quality>HD|LQ|4K|UHD)?'

  # A nested logical filter condition
  - name: FILTER_NO_TRASH
    value: 'NOT (Group ~ "(?i).*Shopping.*" OR Group ~ "(?i).*Commercials.*")'

  # The Magic: Macros can call other Macros!
  - name: FILTER_DE_CLEAN
    value: 'Group ~ "^DE.*" AND !FILTER_NO_TRASH!'

  # Lists for Sequence-Sorting
  - name: CHAN_SEQ
    value:
      - '(?i)\bUHD\b'
      - '(?i)\bFHD\b'
```

Tuliprox recursively resolves the entire template tree during system startup.
*(Security Feature: The system detects cyclic dependencies—Macro A calls Macro B, which calls Macro A—and aborts the startup
with a log error to prevent infinite loops).*

---

## Practical Application

### 1. In [source.yml](./source.md) (As a Target Filter)

Instead of writing a monstrous 500-character line into your target, you build it out of logical template blocks.

```yaml
targets:
  - name: clean_german_tv
    filter: "!FILTER_DE_CLEAN! AND Type = live"
```

### 2. In [source.yml](./source.md) (As a Sequence Sort)

For the "Sort Sequence" feature (sorting by the occurrence of tags in the name), templates defined as lists (`value:` as an array)
can be injected directly into the sequence array.

```yaml
sort:
  rules:
    - target: channel
      field: caption
      order: asc
      sequence:
        - "!CHAN_SEQ!"
        - '(?i)\bHD\b'
```

### 3. In [mapping.yml](./mapping-dsl.md) (As a Regex Component)

In the Mapper DSL, Tuliprox injects the resolved regex pattern exactly where the exclamation mark macro is placed. This prevents complex regex typos.

```dsl
# Extracts "UHD" from "Sky Sport UHD" and writes it to the variable 'quality'
quality = uppercase(@Caption ~ "!QUALITY!")

# Replaces all arbitrary spaces and underscores with a clean separator
@Title = replace(@Title, "!DELIMITER!", " - ")
```

---

## 📂 Template File Resolution

By default, the template file is `template.yml` in the config directory of Tuliprox. This can be changed by setting `template_path` in `config.yml`.

For complex IPTV setups, it is highly recommended to set the `template_path` to a directory rather than a single file.
If `template_path` points to a directory, Tuliprox reads all `.yml` and `.yaml` files below it recursively -
hidden entries, `~` backup files, and `.swp` editor temp files are ignored - in order of file name, with ties
broken by the full path, and merges them into one massive global macro catalog.

```yaml
template_path: ./config/template.d
```

*Important: The names of the templates (`name`) must be globally unique across all files!*

## Editing template files

Template files can be read and saved over the API, like the mapping files: `GET /api/v1/config/template-files`
lists the files behind `template_path` (one file or a directory) in merge order with raw text, content hash and
the template names each file defines. `${env:VAR}` references are served unresolved. `?name=<file>` (the `name`
argument of `list_template_files` over MCP) reads one file alone; when all texts exceed the MCP response limit,
the MCP answer leaves them out with `texts_omitted` and a `note` and keeps name, hash and template names.
A single file over the limit needs a higher limit or the REST API.
`PUT /api/v1/config/template-files/{name}` saves one file hash-checked (409 on conflict) after validating the
complete set in memory - the template files, the inline templates of `source.yml` and the mapping files, the
target filters, the mappings and the user filters of `api-proxy.yml` - and
`POST /api/v1/config/template-files/check` runs the same validation without writing.
When `template_path` points to a directory, the buttons above the editor create, rename and delete files and move a
template into another or a new file, with a preview of the merge order. Over the API, `POST /api/v1/config/template-files/changes` (and the
`change_template_files` MCP tool) creates, saves, renames, and deletes up to 50 files in one hash-checked
request (`dry_run: true` previews the merged list without writing). It needs `config.read` too, because the answer holds
the text of every file. Moving a template between files in one request is allowed; deleting the last remaining file,
renaming or deleting a symlink or a file with a symlink to it, or dropping a template that is still used is
refused. Nothing invalid reaches the disk; a valid save or batch change is
written byte for byte (comments stay), backed up and reloaded once, like a hand edit of the file.
Reading needs the **config read** permission (`config.read`), saving and checking need **config write**
(`config.write`). See the [REST API cookbook](../rest-api-cookbook.md#configuration) for the endpoint list.

The Web UI edits these files on the page **Settings > Templates** (`#templates`). It lists the files behind
`template_path` in merge order with the template names each file defines, and edits one file as raw YAML.
While typing, the complete set is checked on the server about 800 ms after the last key pressed; errors name
line and column, and the adjacent **Go to line** button moves the cursor there for an error in the file being edited. An error that names
another file (a mapping file or `source.yml`) is shown as a message only, without a marked line. Saving needs
the config write permission and never overwrites a file that changed elsewhere; without that permission the
page is read-only. The page works like the [Mappings page](./mappings.md).

### CLI Overrides

You can override template loading via CLI:

```bash
tuliprox -T /custom/path/template.yml
```

Arguments:

- `-T` overrides the template file or template path

> **Note:** For larger installations, centralized template loading via `template_path` is usually preferable
> because it improves reuse, avoids duplication, and keeps target definitions cleaner.
