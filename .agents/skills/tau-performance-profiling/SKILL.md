---
name: tau-performance-profiling
description: Profile local Tau performance, CPU hotspots, allocations and UI redraw latency with repeatable Rust workloads and perf.
---

# Local Tau performance

Use `dpc-performance-profiling` to choose tools and plan measurements. Start with `tau-agent-tracing` for provider or tool latency. Use `tau-agent-performance` for model trends.

Find existing probes with `rg 'fn benchmark_' crates`. Run ignored tests one at a time by invoking the test binary. For example, from the checkout in the dev shell (Fish):

```fish
set bin (cargo test -p dpc-tau-cli-term-raw --lib --profile profiling --no-run --message-format=json | jq -r 'select(.executable and .target.name == "tau_cli_term_raw") | .executable')
"$bin" benchmark_virtual_prompt_update --ignored --nocapture
perf record -e cycles:u --user-callchains -o /tmp/tau.data -- "$bin" benchmark_virtual_prompt_update --ignored
perf report --stdio --no-children -g none -i /tmp/tau.data | head -40
```

Use the executable path Cargo reports; it can differ from `target/profiling/deps`. The `profiling` profile keeps symbols and line tables but skips release LTO. To confirm a gain, rebuild with `--release` instead of `--profile profiling` and rerun the benchmark without recording a profile.

## Terminal probes

`crates/tau-cli-term-raw/src/tests.rs` has virtual redraw benchmarks. `benchmark_virtual_prompt_update` changes the **right prompt**, not the editor buffer. `benchmark_virtual_full_redraw` forces scrollback replay. Both include redraw-thread scheduling and a memory sink; neither measures PTY backpressure or emulator paint time.

Adapt the fixture to exercise the path you suspect. If the fixture uses a multiline draft, change visible text: the draft hides the right prompt. Match bytes and full-render counts. Use `redraw_sync` as the only notification per timed frame to avoid timing an extra pass. For layout changes, try mixed widths, style boundaries, and hyperlinks. Check control sanitization and screen diffs in `dpc-tau-term-screen`.
