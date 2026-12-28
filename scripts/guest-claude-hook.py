#!/usr/bin/env python3
"""Project-folder Claude Code hook for a Fleet guest seat on another machine.

Contract (ffe9106f0ef9, 43c14ea93d78):
- Wired in <PROJECT>/.claude/settings.local.json for SessionStart, UserPromptSubmit, PostToolUse, Stop.
- Calls `<fleet> news <EVENT>` within a strict <1s wall budget (default 0.8s, clamped <= 0.95s):
  - Swallows all stderr and converts EVERY non-zero exit (including exit 2 refusal) into exit 0 with silence.
  - Passes valid single-line JSON through (merging cleanly if local rules #2 or #7 also fire).
- Rule #2 (carried second-time reader, OFF by default until the member opts in via
  `guest-hooks-install.sh --record-wishes` / `config.json` `{"record_wishes": true}` / `FLEET_GUEST_RECORD_WISHES=1`):
  reuses fleetd-infra/src/ownerwords.rs (STOP, fold) and fleetd-hooks/src/secondtime.rs (terms, IDF-weighted alike,
  clip, answered semantics) over a bounded project-local prompt ring (<PROJECT>/.claude/.fleet-guest-state/wishes.jsonl)
  that NEVER leaves the box. When OFF (the default), wishes.jsonl is never created, read, or written.
- At a prompt, on a computer the fleet called its own (join --own): `<fleet> hints ask`, beside the news and inside the same limit.
  The prompt's words are written only after the fleet has answered that this seat has the right to hints: without either, no word
  of a prompt leaves this computer. On any other computer they stay where they are, and are matched there against the fleet's general notes
  that came with its work rules (culture/rules/notes.json): at most two a prompt, each once a session.
- Rule #7 (browser look for page work): tracks edited UI/page files per turn on PostToolUse, clears on any
  browser/Playwright/CDP/screenshot check, re-arms if edited again afterwards, reminds at most once on Stop
  (never loops), and stays silent on non-UI backend edits.
- Tells the gate this seat's facts (`<fleet> facts`): at session start, after a turn at most once in five minutes, and at
  session end ("asleep"). Sent by a detached child after the answer, so a turn never waits for it and never sees it fail.
  Only the state, the harness and its version, the model, how full the context is, the digest of the skills this computer
  fetched and whether a wait stands: never a path, an account, a limit or a text.
- At session start the same child runs `<fleet> seat-sync`: this computer's copy of the skills and work rules is brought up to
  the fleet's (about 0.3 s when nothing changed).
- Never writes outside <PROJECT>/.claude/.fleet-guest-state/.
"""
# A member's computer may run Python 3.9 (a Mac ships it), which evaluates `str | None` at def time without this.
from __future__ import annotations

import json
import math
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

VALID_EVENTS = ("SessionStart", "UserPromptSubmit", "PostToolUse", "Stop", "SessionEnd")
# SessionEnd hands its agent nothing, so it asks for no news.
FACTS_STATE = {"SessionStart": "waiting", "Stop": "waiting", "SessionEnd": "asleep"}
FACTS_EVERY_S = 300
# The gate takes facts at most every 10 s; a goodbye right after a turn is tried once more.
FACTS_RETRY_S = 11
DEFAULT_TIMEOUT_S = 0.8
MAX_TIMEOUT_S = 0.95
MIN_TIMEOUT_S = 0.05

# Carried verbatim from rust/crates/fleetd-infra/src/ownerwords.rs:212-222 (STOP) and fold_char.
STOP_WORDS = frozenset({
    "the", "and", "for", "that", "this", "with", "you", "your", "are", "was", "were", "but", "not", "have", "has",
    "had", "his", "her", "him", "she", "they", "them", "their", "there", "then", "than", "what", "when", "where",
    "which", "who", "why", "how", "all", "any", "can", "could", "would", "should", "will", "shall", "just", "about",
    "into", "from", "over", "under", "also", "its", "it's", "i'm", "im", "dont", "don't", "doesnt", "doesn't", "did",
    "does", "been", "being", "our", "ours", "out", "off", "too", "very", "more", "most", "some", "such", "only", "own",
    "same", "other", "each", "few", "both", "here", "now", "get", "got", "let", "lets", "make", "made", "like", "well",
    "yes", "yeah", "okay", "ok", "please",
})

# Carried from rust/crates/fleetd-hooks/src/secondtime.rs:76-82 (QUESTION repeat cues).
REPEAT_CUES = (
    "already asked",
    "we had this",
    "said before",
    "asked before",
    "told you",
    "thought we fixed",
    "did that again",
    "keep asking",
    "still waiting",
    "still not",
    "still haven't",
    "still havent",
    "still broken",
    "still missing",
    "again",
)

WISH_RING_MAX = 200
NOTES_A_PROMPT = 2
NOTES_SESSIONS = 20
REPLY_MIN_CHARS = 40

UI_EXTENSIONS = frozenset({
    ".tsx", ".jsx", ".css", ".scss", ".sass", ".less",
    ".html", ".htm", ".svelte", ".vue", ".astro", ".mdx",
})

EDIT_TOOL_NAMES = frozenset({
    "edit", "write", "multiedit", "notebookedit", "write_file", "edit_file",
})

BROWSER_TOOL_MARKERS = (
    "playwright", "browser", "chrome", "devtools", "screenshot", "puppeteer", "cdp", "snapshot",
)

BROWSER_CMD_MARKERS = (
    "playwright", "orca browser", "chromium", "google-chrome", "firefox", "webkit",
    "agent-browser", "puppeteer", "cypress",
)


def fold_text(text: str) -> str:
    """Carry rust/crates/fleetd-infra/src/ownerwords.rs fold_char + fold."""
    table = str.maketrans({"\u2018": "'", "\u2019": "'", "\u201c": '"', "\u201d": '"', "\u2013": "-", "\u2014": "-"})
    return " ".join(text.translate(table).split())


def extract_terms(text: str) -> set[str]:
    """Carry rust/crates/fleetd-hooks/src/secondtime.rs:226 terms() minus ownerwords.rs STOP."""
    lowered = fold_text(text).lower()
    raw = re.split(r"[^a-z0-9_./-]+", lowered)
    return {w.strip(".-/") for w in raw if len(w.strip(".-/")) >= 3 and w.strip(".-/") not in STOP_WORDS}


def clip_text(text: str, limit: int = 160) -> str:
    """Carry rust/crates/fleetd-hooks/src/secondtime.rs:312 clip()."""
    flat = fold_text(text)
    if len(flat) <= limit:
        return flat
    return flat[: (limit * 2) // 3] + " [...] " + flat[-(limit // 3) :]


def alike_best(query: set[str], docs: list[set[str]]) -> tuple[int | None, float]:
    """Carry rust/crates/fleetd-hooks/src/secondtime.rs:233 alike() IDF-weighted rare-word scorer."""
    if not query or not docs:
        return None, 0.0
    df: dict[str, int] = {}
    for doc in docs:
        for w in doc:
            df[w] = df.get(w, 0) + 1
    total = float(max(len(docs), 100))
    best_idx: int | None = None
    best_score = 0.0
    for idx, doc in enumerate(docs):
        shared = 0.0
        for w in query & doc:
            freq = df.get(w, 0)
            if 0 < freq < total / 20.0:
                shared += math.log(total / float(freq))
        if shared > 0.0:
            score = shared / math.sqrt(20.0 + float(len(doc)))
            if score > best_score or (score == best_score and best_idx is not None and idx > best_idx):
                best_score = score
                best_idx = idx
    return best_idx, best_score


def project_dir_of(payload: dict) -> Path:
    for candidate in (os.environ.get("CLAUDE_PROJECT_DIR"), payload.get("cwd")):
        if isinstance(candidate, str) and candidate.strip():
            p = Path(candidate).resolve()
            if p.is_dir():
                return p
    return Path.cwd().resolve()


def state_dir_for(project_dir: Path) -> Path:
    d = project_dir / ".claude" / ".fleet-guest-state"
    d.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(d, 0o700)
    except OSError:
        pass
    return d


def atomic_write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=".tmp-", dir=str(path.parent))
    try:
        os.chmod(tmp_name, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(text)
        os.replace(tmp_name, path)
    except OSError:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass


def read_json_dict(path: Path) -> dict:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except (OSError, ValueError):
        return {}


def wishes_recording_enabled(state_dir: Path) -> bool:
    """Rule #2 local wishes.jsonl recording is OFF by default until explicitly enabled by the member."""
    raw_env = os.environ.get("FLEET_GUEST_RECORD_WISHES", "").strip().lower()
    if raw_env in ("1", "true", "yes", "on"):
        return True
    if raw_env in ("0", "false", "no", "off"):
        return False
    cfg = read_json_dict(state_dir / "config.json")
    return cfg.get("record_wishes") is True


def resolve_fleet_cmd() -> str | None:
    env_cmd = os.environ.get("FLEET_GUEST_CMD", "").strip()
    if env_cmd:
        return env_cmd
    home = os.environ.get("HOME", "").strip()
    if not home:
        return None
    default_cmd = Path(home) / ".local" / "share" / "fleet-seat" / "bin" / "fleet"
    if default_cmd.is_file() and os.access(default_cmd, os.X_OK):
        return str(default_cmd)
    return None


def timeout_seconds() -> float:
    raw = os.environ.get("FLEET_GUEST_TIMEOUT_S", "").strip()
    if not raw:
        return DEFAULT_TIMEOUT_S
    try:
        val = float(raw)
    except ValueError:
        return DEFAULT_TIMEOUT_S
    if not math.isfinite(val):
        return DEFAULT_TIMEOUT_S
    return max(MIN_TIMEOUT_S, min(MAX_TIMEOUT_S, val))


def fetch_news(event: str) -> str | None:
    """Call `<fleet> news <EVENT>` under strict timeout, swallowing stderr and non-zero exits."""
    cmd = resolve_fleet_cmd()
    if not cmd:
        return None
    try:
        res = subprocess.run(
            [cmd, "news", event],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=timeout_seconds(),
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if res.returncode != 0:
        return None
    raw = res.stdout.strip()
    if not raw:
        return None
    try:
        doc = json.loads(raw)
    except ValueError:
        return None
    if not isinstance(doc, dict):
        return None
    if event == "Stop":
        if doc.get("decision") == "block" and isinstance(doc.get("reason"), str) and doc["reason"].strip():
            return doc["reason"].strip()
        return None
    hso = doc.get("hookSpecificOutput")
    if isinstance(hso, dict) and isinstance(hso.get("additionalContext"), str) and hso["additionalContext"].strip():
        return hso["additionalContext"].strip()
    return None


def ask_hints(payload: dict) -> tuple | None:
    """Asks `<fleet> hints ask` on a computer the fleet called its own at setup. The prompt's words go out only once the fleet
    has said "ask", which it says to a seat with that right; with no such line nothing is sent."""
    prompt, cmd = payload.get("prompt"), resolve_fleet_cmd()
    try:
        own = (Path.home() / ".local/share/fleet-seat/own").read_text(encoding="utf-8").strip() == "yes"
        if not own or not cmd or not isinstance(prompt, str) or len(prompt.strip()) < 12:
            return None
        asked = subprocess.Popen([cmd, "hints", "ask"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    except (OSError, RuntimeError):
        return None
    said: list[str] = []

    def talk() -> None:
        try:
            if asked.stdout.readline(8) == b"ask\n":
                asked.stdin.write(prompt.encode("utf-8", "ignore")[:16000])
                asked.stdin.close()
                said.append(asked.stdout.read().decode("utf-8", "ignore").strip())
        except (OSError, ValueError):
            pass

    talking = threading.Thread(target=talk, daemon=True)
    talking.start()
    return asked, talking, said


def take_hints(asked: tuple, until: float) -> str:
    """The answer when it came in time, else nothing."""
    program, talking, said = asked
    talking.join(max(0.01, until - time.monotonic()))
    program.kill()
    return said[0] if said else ""


def notes_here(state_dir: Path, payload: dict) -> str:
    """The fleet's general notes on this prompt, found on this computer; nothing is sent and no word of the prompt is kept.
    Carries rust/crates/fleetd-store/src/store_resolve.rs: whole words and phrases, an ending allowed on a lone word, and
    the fewer notes hold a match the more it weighs. The notes' words are picked to be rare, so there is no count of common ones."""
    seat = Path.home() / ".local/share/fleet-seat"
    prompt = payload.get("prompt")
    try:
        own = seat / "own"
        if not isinstance(prompt, str) or (own.is_file() and own.read_text(encoding="utf-8").strip() == "yes"):
            return ""
        notes = json.loads((seat / "culture/rules/notes.json").read_text(encoding="utf-8"))
    except (OSError, ValueError, RuntimeError):
        return ""
    low = fold_text(prompt[:16000]).lower()
    held: dict[str, int] = {}
    for note in notes:
        for word in note["words"]:
            held[word] = held.get(word, 0) + 1

    def hit(word: str) -> bool:
        ending = "(?:e?s|ed|ing)?" if len(word) >= 4 and word.isalpha() else ""
        return word in low and re.search(f"(?<![a-z0-9]){re.escape(word)}{ending}(?![a-z0-9])", low) is not None

    path, session = state_dir / "notes.json", str(payload.get("session_id") or "")
    shown = read_json_dict(path)
    seen = shown.pop(session, [])
    found = []
    for note in notes:
        weight = sum(1 / held[w] for w in note["words"] if hit(w))
        if weight and note["id"] not in seen:
            found.append((-weight, note["id"], note["text"]))
    found = sorted(found)[:NOTES_A_PROMPT]
    if found:
        shown[session] = seen + [name for _, name, _ in found]
        atomic_write_text(path, json.dumps(dict(list(shown.items())[-NOTES_SESSIONS:])))
    return "\n".join(f"A general note of the fleet ({name}): {text}" for _, name, text in found)


def transcript_has_reply_after(transcript_path: str | None, offset: int) -> bool:
    """Carry rust/crates/fleetd-hooks/src/secondtime.rs:201 answered() check on local transcript."""
    if not transcript_path:
        return False
    p = Path(transcript_path)
    if not p.is_file():
        return False
    try:
        with p.open("rb") as fh:
            if offset > 0:
                fh.seek(offset)
            chunk = fh.read(2 << 20)
    except OSError:
        return False
    for line in chunk.decode("utf-8", errors="ignore").splitlines():
        if '"assistant"' not in line:
            continue
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if not isinstance(row, dict):
            continue
        msg = row.get("message") if isinstance(row.get("message"), dict) else row
        if msg.get("role") != "assistant":
            continue
        content = msg.get("content")
        text_len = 0
        if isinstance(content, str):
            text_len = len(content.strip())
        elif isinstance(content, list):
            for block in content:
                if isinstance(block, dict) and block.get("type") == "text" and isinstance(block.get("text"), str):
                    text_len += len(block["text"].strip())
        if text_len >= REPLY_MIN_CHARS:
            return True
    return False


def load_wishes(state_dir: Path) -> list[dict]:
    path = state_dir / "wishes.jsonl"
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return []
    out: list[dict] = []
    for line in lines[-WISH_RING_MAX:]:
        try:
            obj = json.loads(line)
            if isinstance(obj, dict) and isinstance(obj.get("text"), str):
                out.append(obj)
        except ValueError:
            continue
    return out


def save_wishes(state_dir: Path, wishes: list[dict]) -> None:
    trimmed = wishes[-WISH_RING_MAX:]
    body = "".join(json.dumps(w, ensure_ascii=False, separators=(",", ":")) + "\n" for w in trimmed)
    atomic_write_text(state_dir / "wishes.jsonl", body)


def handle_rule_2_prompt(state_dir: Path, payload: dict) -> str | None:
    """Rule #2: carry secondtime matching over local unanswered wishes."""
    prompt = payload.get("prompt")
    if not isinstance(prompt, str):
        return None
    flat = fold_text(prompt)
    if len(flat) < 12:
        return None
    query_terms = extract_terms(flat)
    if len(query_terms) < 2:
        return None

    wishes = load_wishes(state_dir)
    transcript = payload.get("transcript_path") if isinstance(payload.get("transcript_path"), str) else None
    changed_answered = False
    for w in wishes:
        if not w.get("answered") and w.get("transcript") and w.get("transcript") == transcript:
            if transcript_has_reply_after(transcript, int(w.get("offset") or 0)):
                w["answered"] = True
                changed_answered = True

    lowered = flat.lower()
    has_cue = any(cue in lowered for cue in REPEAT_CUES)

    docs = [extract_terms(w["text"]) for w in wishes]
    match: dict | None = None

    # Path A: explicit repeat cue paired with the closest earlier wish sharing >= 1 rare term.
    if has_cue and wishes:
        idx, score = alike_best(query_terms, docs)
        if idx is not None and score > 0.0 and len(query_terms & docs[idx]) >= 1:
            match = wishes[idx]

    # Path B: high topic-term overlap with an earlier UNANSWERED wish (even without an explicit cue word).
    if match is None and wishes:
        unanswered_indices = [i for i, w in enumerate(wishes) if not w.get("answered")]
        if unanswered_indices:
            unanswered_docs = [docs[i] for i in unanswered_indices]
            rel_idx, _ = alike_best(query_terms, unanswered_docs)
            if rel_idx is not None:
                cand_idx = unanswered_indices[rel_idx]
                shared = query_terms & docs[cand_idx]
                denom = min(len(query_terms), len(docs[cand_idx]))
                if len(shared) >= 3 and denom > 0 and (len(shared) / float(denom)) >= 0.5:
                    match = wishes[cand_idx]

    t_offset = 0
    if transcript:
        try:
            t_offset = Path(transcript).stat().st_size
        except OSError:
            t_offset = 0

    wishes.append({
        "ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "text": flat[:2000],
        "answered": False,
        "transcript": transcript or "",
        "offset": t_offset,
    })
    save_wishes(state_dir, wishes)

    if match is None:
        return None
    ts = match.get("ts") or "earlier"
    excerpt = clip_text(match["text"], 140)
    return (
        f'Second-time wish (#2): this looks like an earlier wish without a closed answer '
        f'([{ts}]: "{excerpt}"). Check what stopped it and finish the whole wish cleanly '
        f"rather than repeating a partial attempt."
    )


def mark_latest_wish_answered_if_replied(state_dir: Path, payload: dict) -> None:
    transcript = payload.get("transcript_path") if isinstance(payload.get("transcript_path"), str) else None
    if not transcript:
        return
    wishes = load_wishes(state_dir)
    if not wishes:
        return
    last = wishes[-1]
    if not last.get("answered") and last.get("transcript") == transcript:
        if transcript_has_reply_after(transcript, int(last.get("offset") or 0)):
            last["answered"] = True
            save_wishes(state_dir, wishes)


def reset_turn(state_dir: Path) -> None:
    atomic_write_text(
        state_dir / "turn.json",
        json.dumps({"ui_files": [], "browser_checked": False, "reminded_this_turn": False}),
    )


def edited_paths_from(tool_input: dict) -> list[str]:
    paths: list[str] = []
    for k in ("file_path", "path", "target_file", "notebook_path"):
        v = tool_input.get(k)
        if isinstance(v, str) and v.strip():
            paths.append(v.strip())
    edits = tool_input.get("edits")
    if isinstance(edits, list):
        for item in edits:
            if isinstance(item, dict):
                v = item.get("file_path") or item.get("path")
                if isinstance(v, str) and v.strip():
                    paths.append(v.strip())
    return paths


def is_ui_file(path_str: str) -> bool:
    return Path(path_str).suffix.lower() in UI_EXTENSIONS


def is_browser_check(tool_name: str, tool_input: dict) -> bool:
    low = tool_name.lower()
    if any(m in low for m in BROWSER_TOOL_MARKERS):
        return True
    if low == "bash":
        cmd = str(tool_input.get("command") or "").lower()
        if any(m in cmd for m in BROWSER_CMD_MARKERS):
            return True
    return False


def handle_rule_7_post_tool(state_dir: Path, project_dir: Path, payload: dict) -> None:
    tool_name = str(payload.get("tool_name") or "")
    tool_input = payload.get("tool_input") if isinstance(payload.get("tool_input"), dict) else {}
    if not tool_name:
        return

    turn_path = state_dir / "turn.json"
    turn = read_json_dict(turn_path)
    ui_files = list(turn.get("ui_files") or [])
    browser_checked = bool(turn.get("browser_checked", False))
    reminded = bool(turn.get("reminded_this_turn", False))
    dirty = False

    if is_browser_check(tool_name, tool_input):
        browser_checked = True
        dirty = True
    else:
        low = tool_name.lower()
        is_edit = low in EDIT_TOOL_NAMES or low.endswith(("_edit", "_write", "_file"))
        if is_edit:
            for raw_p in edited_paths_from(tool_input):
                if is_ui_file(raw_p):
                    try:
                        rel = str(Path(raw_p).resolve().relative_to(project_dir))
                    except ValueError:
                        rel = Path(raw_p).name
                    if rel not in ui_files and len(ui_files) < 20:
                        ui_files.append(rel)
                    # A new UI edit invalidates an earlier browser check in the same turn.
                    browser_checked = False
                    reminded = False
                    dirty = True

    if dirty:
        atomic_write_text(
            turn_path,
            json.dumps({
                "ui_files": ui_files,
                "browser_checked": browser_checked,
                "reminded_this_turn": reminded,
            }),
        )


def handle_rule_7_stop(state_dir: Path, payload: dict) -> str | None:
    if payload.get("stop_hook_active"):
        return None
    turn_path = state_dir / "turn.json"
    turn = read_json_dict(turn_path)
    ui_files = list(turn.get("ui_files") or [])
    if not ui_files or turn.get("browser_checked") or turn.get("reminded_this_turn"):
        return None
    turn["reminded_this_turn"] = True
    atomic_write_text(turn_path, json.dumps(turn))
    shown = ", ".join(ui_files[:5])
    if len(ui_files) > 5:
        shown += f" (+{len(ui_files) - 5} more)"
    return (
        f"Browser look (#7): you edited page/UI file(s) ({shown}) this turn without looking at the "
        f"rendered page in the person's browser/screen size yet. Open the page and verify layout and "
        f"behavior (or note why a browser look is not applicable) before stopping."
    )


def transcript_facts(path: object) -> dict:
    """The program's version, the last model and the tokens it was given, off the end of the session's own record."""
    found: dict = {}
    try:
        with open(str(path), "rb") as fh:
            fh.seek(max(0, os.fstat(fh.fileno()).st_size - (1 << 20)))
            lines = fh.read().decode("utf-8", errors="ignore").splitlines()
    except OSError:
        return found
    for line in reversed(lines):
        if len(found) == 3:
            break
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if not isinstance(row, dict) or row.get("isSidechain"):
            continue
        if isinstance(row.get("version"), str):
            found.setdefault("harness_version", row["version"])
        msg = row.get("message")
        if row.get("type") != "assistant" or not isinstance(msg, dict) or not isinstance(msg.get("usage"), dict):
            continue
        if isinstance(msg.get("model"), str) and not msg["model"].startswith("<"):
            found.setdefault("model", msg["model"])
            parts = ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
            found.setdefault("tokens", sum(n for n in map(msg["usage"].get, parts) if isinstance(n, int)))
    return found


def facts_of(event: str, payload: dict, model: str) -> dict:
    """What is known and nothing guessed: a fact that does not read is left out."""
    seen = transcript_facts(payload.get("transcript_path"))
    facts: dict = {"v": 1, "state": FACTS_STATE[event], "since": 0, "harness": "claude-code", "hooks": "ok", "hooks_last_s": 0}
    if re.fullmatch(r"[0-9.]{1,24}", str(seen.get("harness_version", ""))):
        facts["harness_version"] = seen["harness_version"]
    plain = str(seen.get("model") or model).split("[")[0].lower()
    if re.fullmatch(r"[a-z0-9.-]{1,48}", plain):
        facts["model"] = plain
    # The window is said nowhere but in a model's name; over 200,000 tokens it can only be the large one.
    tokens = seen.get("tokens")
    if isinstance(tokens, int) and ("[1m]" in model or tokens > 200_000):
        facts["context_pct"] = min(100, tokens // 10_000)
    try:
        digest, skills = (Path.home() / ".local/share/fleet-seat/culture.digest").read_text(encoding="utf-8").split()
        if re.fullmatch(r"[0-9a-f]{64}", digest) and skills.isdigit():
            facts.update(culture=digest, skills=int(skills))
    except (OSError, ValueError, RuntimeError):
        pass
    try:
        listed = subprocess.run(["ps", "-U", str(os.getuid()), "-o", "args="], stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=5)
        if listed.returncode == 0:
            standing = any("ControlMaster=yes" in line and "/.ssh/fleet-" in line for line in listed.stdout.splitlines())
            facts["wake"] = "armed" if standing and event != "SessionEnd" else "off"
    except (OSError, subprocess.TimeoutExpired):
        pass
    return facts


def tell_child() -> None:
    """The detached half: gathers and sends; nobody waits for it and nobody hears of a failure."""
    said = json.loads(sys.stdin.read())
    cmd = resolve_fleet_cmd()
    if not cmd:
        return
    if said["event"] == "SessionStart":
        # Skills and work rules as the fleet has them today, before the digest of them is told.
        try:
            subprocess.run([cmd, "seat-sync"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120)
        except (OSError, subprocess.TimeoutExpired):
            pass
    body = json.dumps(facts_of(said["event"], said["payload"], said["model"]))
    for wait_s in (0, FACTS_RETRY_S):
        time.sleep(wait_s)
        try:
            if subprocess.run([cmd, "facts"], input=body, text=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=20).returncode == 0:
                return
        except (OSError, subprocess.TimeoutExpired):
            pass


def tell_facts(event: str, state_dir: Path, payload: dict) -> None:
    if event not in FACTS_STATE or not resolve_fleet_cmd():
        return
    path = state_dir / "told.json"
    kept = read_json_dict(path)
    if event == "SessionStart" and isinstance(payload.get("model"), str):
        kept["model"] = payload["model"]
    at = kept.get("at")
    if event == "Stop" and isinstance(at, (int, float)) and 0 <= time.time() - at < FACTS_EVERY_S:
        return
    kept["at"] = time.time()
    atomic_write_text(path, json.dumps(kept))
    said = {"event": event, "payload": {"transcript_path": payload.get("transcript_path")}, "model": str(kept.get("model") or "")}
    child = subprocess.Popen([sys.executable, "-S", os.path.abspath(__file__), "--tell"], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL, start_new_session=True, cwd="/")
    if child.stdin:
        child.stdin.write(json.dumps(said).encode())
        child.stdin.close()


def main() -> int:
    if sys.argv[1:] == ["--tell"]:
        tell_child()
        return 0
    if len(sys.argv) < 2 or sys.argv[1] not in VALID_EVENTS:
        return 0
    event = sys.argv[1]

    try:
        raw_in = sys.stdin.read()
        payload = json.loads(raw_in) if raw_in.strip() else {}
        if not isinstance(payload, dict):
            payload = {}
    except (OSError, ValueError):
        payload = {}

    project_dir = project_dir_of(payload)
    state_dir = state_dir_for(project_dir)

    parts: list[str] = []
    until = time.monotonic() + timeout_seconds()
    asked = ask_hints(payload) if event == "UserPromptSubmit" else None
    news = None if event == "SessionEnd" else fetch_news(event)
    if news:
        parts.append(news)
    hints = take_hints(asked, until) if asked else ""
    if hints:
        parts.append(hints)
    noted = notes_here(state_dir, payload) if event == "UserPromptSubmit" else ""
    if noted:
        parts.append(noted)

    if event == "SessionStart":
        reset_turn(state_dir)
    elif event == "UserPromptSubmit":
        reset_turn(state_dir)
        if wishes_recording_enabled(state_dir):
            repeat_note = handle_rule_2_prompt(state_dir, payload)
            if repeat_note:
                parts.append(repeat_note)
    elif event == "PostToolUse":
        handle_rule_7_post_tool(state_dir, project_dir, payload)
    elif event == "Stop":
        browser_note = handle_rule_7_stop(state_dir, payload)
        if browser_note:
            parts.append(browser_note)
        elif wishes_recording_enabled(state_dir):
            mark_latest_wish_answered_if_replied(state_dir, payload)

    if not parts:
        tell_facts(event, state_dir, payload)
        return 0

    combined = "\n\n".join(parts)
    if event == "Stop":
        out = {"decision": "block", "reason": combined}
    else:
        out = {"hookSpecificOutput": {"hookEventName": event, "additionalContext": combined}}
    sys.stdout.write(json.dumps(out, ensure_ascii=False, separators=(",", ":")) + "\n")
    sys.stdout.flush()
    tell_facts(event, state_dir, payload)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception:
        # Never exit non-zero to Claude Code on any unexpected hook failure.
        sys.exit(0)
