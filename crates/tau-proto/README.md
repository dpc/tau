# dpc-tau-proto

`dpc-tau-proto` defines Tau's harness-peer wire messages, extension-visible event
schemas, identifiers, and CBOR codec helpers.

The crate also exports `PROTOCOL_VERSION`, the protocol revision compiled into
clients and extensions. That protocol revision is independent of this crate's
Cargo package version.

The protocol is under active development. A matching major protocol revision
is required for admission; minor skew is best-effort and may still expose
behavioral differences.

## Explicit tool output

Use `ToolOutput` to set model-visible headers and body independently of machine
data. Convert it with `into_cbor()` for existing result or error-details fields.
The terminal event still determines whether the tool succeeded, failed or was canceled.

```rust
use std::time::Duration;
use tau_proto::{CborValue, ShellProcessFacts, ToolOutput};

let result = ToolOutput::new()
    .format("line_records")
    .duration(Duration::from_millis(12))
    .custom_header("matches", "7")
    .shell_process_facts(ShellProcessFacts::exited(2))
    .body("out command diagnostics")
    .data(CborValue::Text("independent machine data".into()))
    .into_cbor()
    .expect("valid output");
```

Standard names have typed setters; `custom_header` uses ordinary unprefixed names
and rejects names owned by standard setters or semantic facts. Repeated process
and retention helpers replace their semantic blocks rather than append duplicate headers.
`ToolResponse` remains the sole text framing and escaping boundary. Its `raw`
field retains the whole explicit record, not just `.data(...)`.

`OutputRetention` describes omission from one identified rendering and an optional
save attempt. Counts use rendered UTF-8 bytes, not raw process-stream bytes.
No save attempt, an unavailable save and an available local `SavedOutput` are distinct.
An available path is an ephemeral producer-owned spool, not an artifact-store key;
file creation, cleanup and VCR blob handling remain producer responsibilities.
