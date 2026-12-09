# JSON.COPY

```text
JSON.COPY source_key source_path destination_key destination_path [NX | XX]
```

Copies one stored JSON value to matching destination locations. The source and
destination may be in the same key or different keys. In Redis Cluster, both
keys must belong to the same hash slot.

Both paths are required. The source may be a static path or a query, but must
match exactly one stored value. Zero or multiple matches return an error before
writing, even with NX or XX. Repeated matches of the same source location count
as multiple matches. A whole object or array counts as one value.

The destination accepts writable `JSON.SET` paths, including wildcards, recursive
descent, filters, slices, multiple selectors and legacy paths. Computed
projections are rejected for both source and destination.

The copied value replaces each selected destination value; objects are not
merged. Source and destination may have different JSON types. The source is
captured once before any writes, including when source and destination overlap.

Destination overlap pruning follows `JSON.SET`: selected existing ancestors
suppress their descendants. After this pruning, copying a location onto itself
in the same key is skipped and duplicate destinations are removed. Skipping an
ancestor does not restore its discarded descendants or missing branches.

`NX` writes only to missing destinations. `XX` writes only to existing
destinations. The options are mutually exclusive. JSON null and empty containers
count as existing. The source must resolve successfully even if a condition
would skip every write.

Missing destinations follow `JSON.SET` creation rules, including the
`json-auto-create-deep-paths` setting and its restrictions on dynamic paths.
With that setting disabled, intermediate objects are not created and a new key
can only be created at the root. Keep this setting consistent between the
primary and replicas.

Static destination paths reject non-object field parents and out-of-range
intermediate array indices before preparing writes, in both auto-create modes.
`XX` skips absent destinations without this parent validation.

An existing destination key retains its TTL. A new destination key has no TTL;
the source TTL is not copied.

## Response

Both RESP2 and RESP3 return an array of `[path, value]` pairs:

- `path` is a bulk string normalized exactly like `JSON.PATH`.
- For a successful write, `value` is a bulk string containing the JSON value,
  serialized like an individual value in `JSON.GET`, without a query-result array.
- For a failed assignment, `value` is RESP null. Execution continues to the other
  planned destinations. A successful JSON null is the string `"null"` instead.

Skipped conditions, self-copies, duplicates and discarded descendants do not
produce entries. If no writes are attempted, the result is `[]`. Reply order is
not guaranteed. A single new branch can contain several logical destinations;
each gets a tuple describing its value in the prepared branch.

All paths, nesting limits, new branches and reply serialization are prepared
before the first write. Preparation errors leave the destination unchanged.
This does not provide rollback for failures during assignment: existing SET
assignment behavior, including packed-array mutation before an error, remains.
A failed branch attachment produces null for every destination in that branch.

The full value is returned for every successful destination. Copying a value of
size N to K destinations entails O(K*N) copying and reply cost, in addition to
path traversal, planning and the size of replaced values.

## Examples

```text
JSON.SET {user}:source $ '{"address":{"city":"Haifa"}}'
JSON.SET {user}:destination $ '{"shipping":{},"billing":{}}'
JSON.COPY {user}:source $.address {user}:destination $.*
=> [["$['shipping']", "{\"city\":\"Haifa\"}"],
    ["$['billing']", "{\"city\":\"Haifa\"}"]]

JSON.COPY {user}:source $.address {user}:destination $.billing NX
=> []
JSON.COPY {user}:source $.address {user}:destination $.backup NX
=> [["$['backup']", "{\"city\":\"Haifa\"}"]]
JSON.COPY {user}:source $.missing {user}:destination $.billing
=> ERR source path does not exist

JSON.SET doc $ '{"a":{"child":1,"x":2}}'
JSON.COPY doc $.a doc "$..['a','child','child']"
=> []
```

Commands that attempt writes emit one `json.copy` event on the destination and
are propagated once, including assignment failures that may have partially
changed it. Commands skipped entirely emit no event. Search indexing requires
a Search version that recognizes `json.copy`.
