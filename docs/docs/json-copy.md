# JSON.COPY

```text
JSON.COPY source_key source_path destination_key destination_path [NX | XX]
```

Copies one stored JSON value to one destination location. The source and
destination may be in the same key or different keys. In Redis Cluster, both
keys must belong to the same hash slot.

Both paths are required. The source may be a static path or a query, but must
match exactly one stored value. Zero or multiple matches return an error before
writing, even with NX or XX. Repeated matches of the same source location count
as multiple matches. A whole object or array counts as one value.

The destination currently must identify a single explicit location. Object
members, array indices (including negative indices), the root `$`, and legacy
paths are supported. Destination wildcards, recursive descent, filters, slices
and multiple selectors remain unsupported. Computed projections are rejected
for both source and destination.

The copied value replaces the entire destination value; objects are not merged.
The source and destination may have different JSON types. Copying an array copies
the whole array; targeting an array index replaces that element. Copying within
the same document uses the source value as it was before the write, including
when the paths overlap.

`NX` writes only when the destination does not exist. `XX` writes only when it
exists. These options are mutually exclusive. JSON null and empty objects or
arrays count as existing. The source key and path must exist even when the
condition would skip the write.

Missing destinations follow `JSON.SET` creation rules, including the
`json-auto-create-deep-paths` setting. With that setting disabled, intermediate
objects are not created and a new key can only be created at the root. Keep this
setting consistent between the primary and replicas.

An existing destination key retains its TTL. A newly created destination key has
no TTL; the source TTL is not copied.

## Response

Returns simple string `OK` on success, including copying a location onto itself.
Returns null when the `NX`/`XX` condition prevents the write, or when the existing
`JSON.SET` path-creation rules yield no writable destination.

Missing source keys or paths, non-JSON keys, invalid or unsupported paths, invalid
options, out-of-range destination array indices and excessive nesting return
errors. Existing `JSON.SET` value-assignment behavior also applies.

## Examples

```text
JSON.SET {user}:source $ '{"shippingAddress":{"city":"Haifa"}}'
JSON.SET {user}:destination $ '{"billingAddress":{}}'
JSON.COPY {user}:source $.shippingAddress {user}:destination $.billingAddress
=> OK
JSON.GET {user}:destination $
=> [{"billingAddress":{"city":"Haifa"}}]

JSON.COPY {user}:source $.shippingAddress {user}:destination $.billingAddress NX
=> null
JSON.COPY {user}:source $.shippingAddress {user}:destination $.billingAddress XX
=> OK
JSON.COPY {user}:source $.shippingAddress {user}:destination $.backup NX
=> OK
JSON.COPY {user}:source $.missing {user}:destination $.billingAddress
=> ERR source path does not exist
JSON.COPY {user}:source $.shippingAddress.* {user}:destination $.billingAddress
=> ERR source path must match exactly one value
```

Successful writes emit a `json.copy` keyspace event. Search indexing requires a
Search version that recognizes this event.
