# Delta Updates for Playlists

A guide for developers of players and other clients.

A target can hold several hundred thousand movies. Without delta updates a client downloads the whole list again
as soon as one title changes. With delta updates it downloads the list once, and later only what was added, changed or
removed.

This is an optional extension of the Xtream API. Clients that do not use it see no difference, and a client that uses it
also works with servers that do not know it.

## In short

1. Request a list as usual and add the header `A-IM: item-delta`.
2. Store the items together with the `ETag` header of the answer.
3. Next time send the stored tag in `If-None-Match`, again with `A-IM: item-delta`.
4. Look at the status:

| Status             | Meaning                      | What to do                                                 |
| :----------------- | :--------------------------- | :--------------------------------------------------------- |
| `304 Not Modified` | nothing changed              | keep items and tag                                         |
| `226 IM Used`      | the body holds the changes   | apply the changes, then store the new tag                  |
| `200 OK`           | the body holds the full list | replace all items, then store the new tag, if there is one |

Every other status is an error. Keep items and tag, and try again later.

## Supported lists

| Action             | List   | Name of the id |
| :----------------- | :----- | :------------- |
| `get_live_streams` | live   | `stream_id`    |
| `get_vod_streams`  | movies | `stream_id`    |
| `get_series`       | series | `series_id`    |

The address and all parameters stay as they are, including `category_id`. Category lists are small. They answer with
`304` or the full list, never with `226`. The same holds for M3U downloads and the guide.

There is nothing to detect beforehand: a server or a list without delta support ignores the header and answers `200` or
`304`. If a `200` has no `ETag`, load the list without `If-None-Match` next time.

Some lists cannot offer a delta, because their content depends on the clock or on data outside the playlist:

- live lists of a target with VOD replay channels
- movie lists that contain recordings of the user

They answer `200` without an `ETag`.

## Requests and answers

The examples use `curl`. Replace address, user name and password.

### First download

```bash
curl -i "https://proxy.example.com/player_api.php?username=alice&password=secret&action=get_vod_streams" \
  -H "A-IM: item-delta"
```

```http
HTTP/1.1 200 OK
Content-Type: application/json
ETag: W/"1766443200123-9f3a61c2"
Cache-Control: private, no-cache

[
  { "num": 1, "name": "First Movie", "stream_id": 17, "category_id": "4", "...": "..." },
  { "num": 2, "name": "Second Movie", "stream_id": 21, "category_id": "4", "...": "..." }
]
```

Send `A-IM` on the first request too. The server only keeps the data for delta updates for lists that somebody asks for
this way.

### Nothing changed

```bash
curl -i "https://proxy.example.com/player_api.php?username=alice&password=secret&action=get_vod_streams" \
  -H "A-IM: item-delta" \
  -H 'If-None-Match: W/"1766443200123-9f3a61c2"'
```

```http
HTTP/1.1 304 Not Modified
ETag: W/"1766443200123-9f3a61c2"
Cache-Control: private, no-cache
```

### Something changed

The request is the same. `Delta-Base` repeats the tag the changes start from. A client applies the changes only
when this is still the tag it has stored, see the rules below.

```http
HTTP/1.1 226 IM Used
Content-Type: application/json
IM: item-delta
Delta-Base: W/"1766443200123-9f3a61c2"
ETag: W/"1766529600456-9f3a61c2"
Cache-Control: private, no-store

{
  "changed": [
    { "num": 1, "name": "New Movie", "stream_id": 35, "category_id": "4", "...": "..." }
  ],
  "removed": [21],
  "order": [[35, 1], [17, 2]]
}
```

| Field     | Content                                                                                               |
| :-------- | :---------------------------------------------------------------------------------------------------- |
| `changed` | Added and changed items. Each one is complete and looks exactly like in the full list.                |
| `removed` | Ids of the items that are gone.                                                                       |
| `order`   | `[id, num]` of every item of the list, in list order. Missing when every item keeps its place.        |

An item of `changed` that the client already has keeps its place, unless `order` says otherwise. A delta with an item
that is new for the client always has `order`. The server may also send `order` when nothing moved.

An item that only moved or got another number is not in `changed`. Its new place is in `order`.

### Full list instead of a delta

The server answers `200` with the full list whenever it cannot calculate a correct delta, or when the delta would not
be worth it:

- titles were removed since the tag and the server no longer remembers them, usually after 30 days
- the server does not know the tag, for example after an update to a new version
- a setting changed that decides what the user sees, for example the bouquet, the content filter, the password, or the
  address of the server
- more than a third of the list changed
- the data of the server was restored or rebuilt

One thing is never reported: when only the network address of an image host changes, the server may write the image
links of a full list differently. The client keeps the old links until the item changes for another reason.

A client needs no special handling for this. `200` always means: replace everything.

## Rules for clients

1. **The tag is opaque.** Store it and send it back unchanged, including `W/` and the quotes. Do not build or shorten
   tags, and do not read a time from them. The only comparison is "equal or not". The clock of the device never matters.
2. **One tag per list.** A tag belongs to one server, user, password, action and `category_id`. Do not use it for
   another list.
3. **Store items and tag together,** in one database transaction. After a crash the stored tag must still fit the
   stored items. If that is not possible, store the items first and the tag last.
4. **Apply a delta in this order:** insert or replace the items of `changed` by id, delete the ids of `removed`, then
   apply `order` if it is there.
5. **Ignore ids you do not know,** in `removed` and in `order`. `removed` may name items the list never contained for
   this user.
6. **Applying a delta twice must not hurt.** The server may send an item again that did not change.
7. **`200` replaces the whole list,** also when you asked for a delta. Never merge it into the old items.
8. **Ignore unknown fields** in the answer and in the items.
9. **Check `Delta-Base` before you apply a delta.** When two requests for the same list run at once, the slower answer
   may start from a tag that is no longer stored. Drop the answer when the tags differ, and ask again. The check and
   the writes must be one step that no other sync of the same list can enter: use a lock per list, or a transaction that
   already holds the write lock when it reads the tag. A plain transaction is often not enough, because two of them can
   read the same tag before the first one commits. Full lists use the same lock.
10. **Do not trust `Content-Type` alone.** `200` and `226` are both JSON. A `200` is an array, a `226` is an object.

## The whole cycle in pseudo code

```text
function sync(list):
    stored_tag = db.tag(list)                      # may be empty
    headers = { "A-IM": "item-delta" }
    if stored_tag is not empty:
        headers["If-None-Match"] = stored_tag

    answer = http.get(list.url, headers, use_cache = false)

    if answer.status == 304:
        return

    if answer.status == 226 and answer.header("IM") contains "item-delta":
        delta = json(answer.body)
        with lock(list), db.transaction:               # nobody else writes this list meanwhile
            if db.tag(list) != answer.header("Delta-Base"):
                return sync_again                      # another sync was faster: the caller calls sync(list) again
            for item in delta.changed:
                db.put(list, id_of(item), item)        # a known item keeps its place
            for id in delta.removed:
                db.delete(list, id)
            if delta has "order":
                position = 0
                for [id, num] in delta.order:
                    db.set_place_if_present(list, id, position, num)
                    position = position + 1
            db.set_tag(list, answer.header("ETag"))
        return

    if answer.status == 200:
        items = json(answer.body)
        with lock(list), db.transaction:
            db.delete_all(list)
            position = 0
            for item in items:
                db.put(list, id_of(item), item)
                db.set_place(list, id_of(item), position, item.num)
                position = position + 1
            db.set_tag(list, answer.header("ETag") or empty)
        return

    # Everything else is an error: keep items and tag, try again later.
```

## Common mistakes

- **The tag is saved before the items.** After a crash in between, the client never gets the missing changes.
- **The HTTP library has its own cache.** Many libraries answer a `304` from their cache and hand out a `200` with the
  old body. Switch the cache off for these requests.
- **The HTTP library treats `226` as an error** or only accepts `200`. Accept every 2xx status and then look at the
  number.
- **A `200` is merged into the old list.** Removed titles then stay forever.
- **Favourites and progress hang on the row that is deleted.** When a provider replaces a title, the old id arrives in
  `removed` and a new one in `changed`. Keep user data in its own table.
- **`HEAD` or `POST` is used.** Only `GET` returns a delta. `POST` always returns the full list.
- **The tag of a filtered list is used for the full list.** With `category_id` it is another list with its own tag.

## Clients in a browser

The server allows the request headers `If-None-Match` and `A-IM` and exposes `ETag`, `IM` and `Delta-Base` to scripts of other
origins, as far as cross origin requests are allowed at all. Use `fetch(url, { cache: "no-store" })`.

## Test your client

You need an own server with a small playlist, for example a local M3U file with at least ten entries as input. When more
than a third of a list changed, the server sends the full list.

| Case                  | How to trigger it                               | Expected            |
| :-------------------- | :---------------------------------------------- | :------------------ |
| First download        | delete the stored tag                           | `200` with `ETag`   |
| Nothing changed       | send the request again                          | `304`               |
| Added                 | add an entry to the M3U file, update the target | `226`, with `order` |
| Changed               | change a name or logo, update the target        | `226`, `changed`    |
| Removed               | delete an entry, update the target              | `226`, `removed`    |
| Moved                 | swap two entries, update the target             | `226`, only `order` |
| Unknown tag           | send `If-None-Match: W/"1-0"`                   | `200`               |
| Other settings        | change the bouquet of the user                  | `200`               |
| Restart of the server | restart it and send the same tag                | `304`               |
| Wrong password        | send a valid tag with a wrong password          | error, no `304`     |

The best check is a comparison: after every delta, load the full list without a tag and compare it with your stored
items. Both must be equal, including order and numbers.

## Background

The mechanism follows delta encoding in HTTP (RFC 3229): `A-IM` names the accepted kind of delta, `226 IM Used` and the
`IM` header say that it was used. A server that does not know it ignores the header, as the standard requires.
