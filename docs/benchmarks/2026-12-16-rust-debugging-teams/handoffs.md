# What exclusive Python snippets did

Across the 18 main-study exclusive runs, 112 of 620 exec calls (18.1%)
dispatched two or more nested tools: 13 of 189 for Terra, 35 of 255 for
Sol, and 64 of 176 for Astra. One Sol exec dispatched none. These counts
exclude the pilot.

Within a snippet that dispatched multiple tools, agents never passed an
earlier result as a tool argument or used an explicit conditional branch
to choose a follow-up tool. One Astra snippet
asserted that a read succeeded before continuing; a failed read could have
stopped the snippet. Three Astra snippets ran a patch followed by rustfmt
without checking the patch result. Shell-internal pipelines are outside
this census.

Agents reused state across snippets. Astra saved child IDs and
reused them as message recipients in five of six runs. In nine of 18 runs
(Terra two, Sol five, Astra two), the lead introduced the two children by
message in the first exec after spawning them. Eight leads retyped both
literal IDs; one Astra lead reused variables. Six of those nine execs
also dispatched shell work; three were message-only (two Terra, one Sol).

After 17 of 40 patch-only exec calls, the same agent’s next exec invoked
a shell command containing the literal `cargo test` (Terra 4/5, Sol 6/21,
Astra 7/14). These pairs are candidates for batching; the census did not
measure savings. Events or agent decisions can intervene between adjacent
exec calls.

## How the census was made

Match each exec call ID from the private tool audit to published nested
`tool.started` events by parent call ID. Parse the Python and manually
check the structure and relevant arguments of multi-dispatch snippets.
Compare message recipients with the earlier agent-start results and count
adjacency in audit order within each role and trial. The [per-trial
rows](trials.csv) preserve aggregate counts; the archive omits raw snippets
and journals.
