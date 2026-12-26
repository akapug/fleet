---
name: sessions
description: Find, read, or make an independent copy of an agent session with Clustervision.
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.1.0"
---

# Sessions

This skill uses the separately installed `cv` (Clustervision) command. Check the installed `cv port --help` before copying and `cv show --help` before reading. If `cv` cannot resolve the session from its configured sources, stop; do not move its transcript manually or claim the session is missing from a seat home that was not read.

## Find or read a session

```text
cv ls
cv search "refresh chain"
cv show <id> --range 650..700
```

Use the harness-qualified ID to disambiguate. Use a bounded read rather than loading the whole session, and `--frozen` when the read must leave cv's stores untouched.

## Preview a portable copy before writing to a harness

1. Resolve the source with `cv show` and note its ID and working directory. Use a distinct worktree for each live lane; do not share another agent’s active cwd or memory channel.
2. Choose a fresh scratch output directory. Preview a relocated copy with `cv port <id> --cwd <target-worktree> --no-context --out <scratch> --strict --json`. Add `--harness <target>` only when changing harnesses. Keeping context files out of the copy avoids overwriting the target project’s instructions or carrying unrelated memory.
3. Read the preview’s new ID, output path, and fidelity warnings. `--strict` refuses avoidable loss, not all cross-harness loss. Do not rely on the preview as proof that a real copy exists.
4. Only when authorized to write to the target harness store, repeat the verified command without `--out`. Verify the new ID resolves in the target harness and that the source ID still resolves from its original directory. Use the returned `resume_hint` only after both checks.

This copies, never deletes, the source. It does not transplant a live pane, mix per-seat identity, or guarantee that a harness-specific memory plugin will attach the right channel. Check that separately before resuming in a new home.

For more operations, read the installed `cv --help` or the [Clustervision documentation](https://github.com/emberian/cv).
