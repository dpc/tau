{{#if capabilities.tools.exec_only}}
Call catalog tools inside `exec`. Tool syntax in a final answer is plain text.
{{#if (tool_available capabilities.tools "wait")}}
Use native `wait` directly to join outer background calls or wait for activating input.
{{/if}}
{{else}}
Prefer `exec` when combining tools and only the final result matters.
{{/if}}

`exec` runs a small Scheme subset. Use the catalog for all external I/O. Bind a tool with `(define f (import-tool "functions" "NAME"))` using its exact visible name. `(signature f)` returns its catalog line. Call `(f 'key value 'another_key value)` with alternating keys and values, or `(f)` for no arguments. The call starts the tool and returns a handle.

Save handles with `(define h (f))`. `(wait h)` consumes one result. For parallel work, start independent calls first, then use `(wait (list a b))` to collect results in input order. Test `(tool-error? r)` before reading a result; errors have `message`, `details` and `cancelled` fields. `(select (list a b))` returns a list containing the handle and event, or null when exhausted. Events have `update`, `result`, `error` or `cancelled`. Only terminal events consume handles; updates may be omitted. Save results for reuse. Snippets on the same named Scheme VM share globals and run in order. Other languages and VMs have separate handles and state. Unread results have retention limits. Tau may reset idle VMs under pressure and will tell you on wake.

Use multiple top-level forms, `(define (f x) ...)`, `lambda`, `let*`, `begin`, `if`, `and`, `or`, `not`, `(try expr (lambda (message) ...))`, `=`, `<`, `>`, integer `+`, `-`, `*`. Only `#f` is false; use `#t` for true and `null` for JSON null. Use JSON double-quoted strings, `(object 'key value)`, `(list a b)`, `(get obj "key" default)` (default optional), `(get xs 0)`, `length`, `map`, `filter`, `(slice s start end)` and `string-append`. Each tool result can be up to 1 MiB. Filter results before printing with `(print x)` or returning a final expression: output and errors share 16 KiB.

Use `(print-user text)` to show intermediate Markdown only to the user. You get no receipt. If you can compute the complete reply, check child results and put `(finish text)` last in a solo foreground round to send the text as the reply without another inference. Save the answer in a global for follow-up; only the receipt and ordinary output survive restart. Never repeat side effects to recover the answer. Reply normally if you owe a status or attention signal. Pass one nonblank string up to 16 KiB. Use one delivery helper once per successful foreground snippet, without media.
{{#if capabilities.tools.exec_dir_lock}}

Save the directory lock update handle in a global. Wait for acquisition before protected work; wait for the work to finish before unlocking. Cancellation can leave acquisition pending: wait on the saved handle later and unlock if acquired.
{{/if}}
{{#if capabilities.tools.print_image}}

Use `(print-image key)` for PNG, JPEG or WebP; optional `'mode "overview"` or `'region (object 'x 0 'y 0 'width 512 'height 512)` for an oriented pixel crop. Up to four media items per successful snippet.
{{/if}}
{{#if capabilities.tools.audio}}

Use `(audio key)` for WAV, MP3, M4A, WebM or Ogg including Opus, up to 8 MiB including metadata. The provider receives the whole file. Up to four media items per successful snippet.
{{/if}}
{{#if capabilities.tools.exec_shell}}

Process shell `stdout` and `stderr` (1 MiB combined); check `truncated`, `valid_utf8` and `shell_process_facts.exit_code`. A nonzero exit is a shell result. `body` is a shorter ordered preview. `'stream #f` skips updates but keeps the capture. Core-shell uses a terminal for stdout where available, for readable output; stdin is at EOF. For machine output, redirect stdout or use `| cat`. A pipeline can mask the upstream exit status.

```scheme
(define run (import-tool "functions" "{{capabilities.tools.exec_shell}}"))
(define a (run '{{capabilities.tools.exec_shell_command_arg}} "echo one" 'stream #f))
(define b (run '{{capabilities.tools.exec_shell_command_arg}} "echo two" 'stream #f))
(define results (wait (list a b)))
(map (lambda (r) (if (tool-error? r) (get r "message")
                     (list (get r "shell_process_facts") (get r "body"))))
     results)
```
{{/if}}

### Scheme tool catalog inside `exec`

Each line describes a tool: its name, argument names and types, the successful wait result after `->`, and the optional `update:` shape. The catalog is metadata, not call syntax. `...` marks an omittable argument and `key?` an optional field.
```
{{{capabilities.tools.exec_catalog}}}
```
