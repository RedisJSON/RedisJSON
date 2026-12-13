# JSON.COUNT

`JSON.COUNT key path` returns the integer number of stored JSON values matched
by the path, or `0` if the key is missing or the path has no matches.
JSON null, false, zero, empty strings, arrays and objects all count as matches.
An array or object selected directly is one match; use a wildcard to count its
children. Repeated matches are counted separately, as in JSON.GET.

The command uses the existing path parser, including legacy paths. Invalid
expressions, computed projections and non-JSON keys return errors. Paths are
validated even when the key is missing. The path is required; multiple path
arguments and formatting options are not accepted. The reply is an integer
in both RESP2 and RESP3.

```text
JSON.SET doc $ '{"items":[null,false,0]}'
JSON.COUNT doc $.items       => 1
JSON.COUNT doc $.items[*]    => 3
JSON.COUNT doc $.items[0,0]  => 2
JSON.COUNT doc $.missing     => 0
JSON.COUNT missing $         => 0
```

Traversal counts all matches without collecting values or constructing path
strings. Static paths use the existing direct lookup. This read-only command
does not create keys or paths. A separate count does not make a later write atomic.
