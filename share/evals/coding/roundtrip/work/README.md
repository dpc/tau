# Diagnostic JSON codec

`codec.dumps` accepts a `Diagnostic` and emits JSON as a string. `codec.loads`
reads that JSON back into a `Diagnostic`. Diagnostics have a message and an
optional `Cause`. Each cause has a kind (`"explicit"` or `"implicit"`) and its
own diagnostic, which can itself have a cause. Round trips preserve the full
structure. Older records contain only `"message"` and decode with no cause.

Run `python3 -m unittest -v`.
