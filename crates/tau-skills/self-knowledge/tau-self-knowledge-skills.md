---
name: tau-self-knowledge-skills
description: Use for creating, discovering, searching, loading, invoking, inspecting, or resolving collisions between Tau Markdown skills.
advertise: false
---

# Using skills

Put a project skill in `.agents/skills/<name>/SKILL.md`, or a user skill in
`~/.config/agents/skills/<name>/SKILL.md`. For example:

```markdown
---
name: example-workflow
description: Use when checking example workflows.
advertise: false
---

# Example workflow
Check the inputs before editing.
```

`name` can default to the directory name; `description` is required. Project
skills default to advertised and user skills to hidden; `advertise` overrides
this. The startup `<available_skills>` advertises *only names and descriptions*,
not bodies. An agent loads a skill with `skill({"query":"example-workflow"})`.
`skill({"query":"workflow tests"})` searches name/description with **OR**
semantics, so more generic words can add results rather than narrow them.
Tau gives priority to an exact name match. Otherwise, it loads a skill
only if it matches more terms than every other hit. Read the loaded skill
body from the top-level `content` field and check `truncated` to see whether
Tau cut the body short.

A loaded filesystem skill includes `reference_path` when its file path can
be returned as text. Resolve relative links in `content` from that file's
parent directory on the owning filesystem. Built-in skills and entries in
`matches` do not include this field.

If several skills match, Tau returns ranked hits in `matches` and the full
count in `total_matches`, even when it loads a skill. If a tie prevents Tau
from loading a skill, it includes `guidance` alongside the match fields.
To break the tie, pass the exact name of the skill you want as `query`.
With no matches, Tau returns guidance as plain text.
Use `search_content: true` to search the bounded body prefix when necessary.

The harness captures user skill metadata at startup and checks it again on
normal activity after about ten minutes. New and active agents share the
refreshed inventory; idle agents pick it up when they resume. Each shell
captures project metadata on its own host. A workdir change refreshes only
that shell's project inventory. Each guide producer owns its package files.

Tau reads from the selected owner when it loads a skill or searches its
content. The next read sees edits to the body. If the owner is missing,
the read fails without opening the same path on another host.

From the terminal, `:skill example-workflow optional text` or
`:skill:example-workflow optional text` explicitly injects a user-invocable
skill into the next prompt. Arguments are appended as text, not substituted
into placeholders. `user-invocable: false` hides this route, while
`disable-model-invocation: true` hides model search/loading and leaves user
invocation enabled. Neither is a security boundary; `allowed-tools` in skill
frontmatter does not control Tau permissions.

Inspect a fresh snapshot with `tau --role engineer dev print-skills --format json`
(`--role` is optional). This starts extensions with possible state/external
side effects, but calls no provider. For duplicate names, newest mtime generally
wins; XDG user roots outrank alternate `~/.agents` roots before timestamp
comparison. Ties keep the earlier discovered candidate, not necessarily the
nearest project file. Reads/body search stop at 64 KiB. See `docs/skills.md`
for root precedence and inspection details.
