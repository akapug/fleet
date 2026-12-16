//! The native leak guard's hook texts (gen3 land/pushhook/leakhooks.py's leak profile, rendered by scripts/install_commithooks.py
//! `_render` and sealed by land/pushhook/scannercheck.py `seal`). Each hook runs its rungs through the gen5 estate's LIVE
//! fleetd (`<estate>/live/bin/fleetd commit-guard <rung>`), never a release-pinned path and never gen3's Python, and counts a
//! refusal or a skip through the live `fleet friction record` (fleetd-hooks friction_record.rs), as gen3's hooks did.
//!
//! THE SEAL. Line 2 is `# native guard body-sha256: <hex>`, the sha256 of every other byte of the hook; the managed line and
//! `MARK` sit in the first eight lines. A hand edit, a weakened body or another generation's hook does not read back armed
//! (the kept client's verifyGuardChain, go/kept-client/245-guard_native.patch).
//!
//! WHAT THE LEAK PROFILE RUNS, door by door, against gen3's v15/v9 hooks:
//! - pre-commit: extraction-carry, identity, conflict-marker, secret, never-track (gen3's order). Not rendered: retired-word,
//!   seam-declare, runner-manifest, change-note, help-companion, hardcode, private-name and devtool (gen3's house-style
//!   and fab-tree laws, whose scanners have no gen5 port yet; the land's own gates still judge the trees that carry them).
//! - pre-merge-commit: identity, extraction-carry, conflict-marker, never-track (FAB_NEVER_TRACK_DOOR=merge).
//! - commit-msg: the repository's own hook, then the Fleet-* provenance stamp (provenance.rs, gen3 cli.py --commit-message);
//!   a policy or message that does not read refuses the commit, as gen3's did.
//! - post-commit: the repository's own hook, then the commit -> session note (commit_note.rs, gen3 commit_note.py) when
//!   `work.commit_notes` is on, then an opted-out commit's identity record (gen3 --record-provenance); it never refuses.
//!   The rail profile's post-commit is this same body (PROVENANCE_RECORD).
//! - THE RAIL PROFILE (render_rail, install.rs install_rail): gen3's rail pre-commit v21, pre-merge-commit v9 and pre-push v19,
//!   every refusing rung native and in gen3's order, behind the rail companion chain (<door>.fab-user, else <door>.helm-user);
//!   and gen1's rail commit-msg v4 (the attribution rung, trailer.rs) and post-commit v1 (the commit -> session note), each
//!   carrying gen3's provenance doors as the leak profile's do: the commit-msg stamps (or strips) the Fleet-* trailers after
//!   the attribution rung, and the post-commit keeps an opted-out commit's identity beside its sha.
//!   The rail pre-push runs, after shared-history, gen3's trunk rungs natively (rail_push.rs): push-land, lease-fence with
//!   the rungs that ride it (lane-base, authorship), push-tests; then the host-path scan.
//! - pre-push: the repository's own hook on the same ref lines, then the shared-history rung (history.rs, gen3
//!   hostpath_guard.py --shared-history, no skip word, as gen3), then the host-path scan (hostpath.rs). Not rendered in the
//!   leak profile: gen3's trunk rungs push-land, lease-fence and push-tests, which gen5 runs at the land (fleetd-gates lander
//!   check_guards.rs, and the land door hook's `fleetd land-door push-hook push-tests`); the rail pre-push runs them. The
//!   authorship rider of lease-fence runs at the land as `fleetd commit-guard authorship` (rail_push.rs land_authorship),
//!   which scripts/land's build asks over every member's commits not on main (row 0b69aae5: before it, a leak-profile land
//!   clone ran no authorship rung anywhere and 6bcf8c9916's model credit reached main).

use std::fmt::Write as _;

/// The marker a native (fleetd) guard carries in its first eight lines.
pub const MARK: &str = "# native leak guard v2 (fleetd)";
pub const MANAGED: &str = "# fab work managed hook:";
pub const DIGEST: &str = "# native guard body-sha256: ";
/// The doors the leak profile writes: the four the verifier reads, and post-commit.
pub const DOORS: [&str; 5] = ["pre-commit", "pre-merge-commit", "commit-msg", "pre-push", "post-commit"];

/// What a render bakes in.
pub struct Subs {
    pub fleetd: String,
    pub fleet: String,
    pub hooks_dir: String,
    pub identity_allow: Vec<String>,
    pub secret_patterns: String,
    pub secret_admit: String,
    /// `shared_history.catch_up_timeout_s`, baked as gen3's hook did.
    pub catch_up: u64,
    /// The commit -> session note's settings, baked as gen3's post-commit did.
    pub notes: Notes,
}

/// `work.commit_notes` (on), `work.commit_notes_ref` (reference) and `work.commit_notes_carry` (carry).
pub struct Notes {
    pub on: bool,
    pub reference: String,
    pub carry: String,
}

/// The post-commit's note block (gen3 COMMIT_NOTE_HOOK): silent, never refusing, off when `work.commit_notes` is.
fn note_block(subs: &Subs) -> String {
    format!("commit_note_ref={}\ncommit_note_carry={}\ncommit_note_on={}\nif [ -x \"$user_hook\" ]; then\n  \"$user_hook\" \"$@\"\nfi\nif [ \"$commit_note_on\" = 1 ] && [ -x \"$native_fleetd\" ]; then\n  \"$native_fleetd\" commit-guard commit-note --ref \"$commit_note_ref\" --carry \"$commit_note_carry\" >/dev/null 2>&1 || true\nfi\n",
        q(&subs.notes.reference), q(&subs.notes.carry), u8::from(subs.notes.on))
}

/// Python's `shlex.quote`.
pub fn q(s: &str) -> String {
    super::secret::shell_quote(s)
}

/// gen3 REFUSAL_COUNT_CAPTURE_SH, recording through the live `fleet`: the refusal's first `REFUSED:` line goes to the
/// recorder as the rung's `<git dir>/FAB_REFUSAL_WHY` note (`<rung>\t<line>`), never in argv.
fn trap(reason: &str) -> String {
    TRAP.replace("@REASON@", reason)
}

const TRAP: &str = r#"# A REFUSAL IS COUNTED, AND ITS OWN LINE IS KEPT: see `fleet friction`. Silent, bounded, fail-open.
fab_rung=
fab_err=$(mktemp 2>/dev/null) || fab_err=
if [ -n "$fab_err" ]; then exec 3>&2; exec 2>"$fab_err"; fi
fab_refusal_counted() {
  fab_rc=$?
  if [ -n "$fab_err" ]; then
    exec 2>&3
    cat "$fab_err" >&2
  fi
  if [ "$fab_rc" != "0" ] && [ -n "$fab_rung" ] && [ -x "$native_fleet" ]; then
    if [ -n "$fab_err" ]; then
      fab_why=$(sed -n 's/.*REFUSED: //p' "$fab_err" | head -1)
      fab_note="$(git rev-parse --absolute-git-dir 2>/dev/null)/FAB_REFUSAL_WHY"
      [ -n "$fab_why" ] && printf '%s\t%s\n' "$fab_rung" "$fab_why" >"$fab_note" 2>/dev/null
    fi
    fab_stop=$(timeout 5 "$native_fleet" friction record "$fab_rung" --reason @REASON@ 2>/dev/null | sed -n '/RETRY STOP:/p')
    if [ -n "$fab_stop" ]; then
      printf '%s\n' "$fab_stop" >&2
    fi
  fi
  [ -n "$fab_err" ] && rm -f "$fab_err"
}
trap fab_refusal_counted EXIT
"#;

/// gen3 commithooks.LEASED: a skip is honoured only under the bypass lease naming it, and the lease's answer is printed.
const LEASED: &str = r#"fab_skip_leased() {
  fab_lease_rc=9
  fab_lease_line=
  if [ -x "$native_fleet" ]; then
    fab_lease_line=$(timeout 5 "$native_fleet" friction record "$2" --reason "bypass:$1" --lease 2>/dev/null)
    fab_lease_rc=$?
  fi
  [ -n "$fab_lease_line" ] || fab_lease_line="[fleet bypass-lease] $1 IGNORED for $2, so the rung runs: no lease answer (exit $fab_lease_rc)"
  echo "$fab_lease_line" >&2
  [ "$fab_lease_rc" = 0 ] && return 0
  unset "$1"
  return 1
}
"#;

/// The binary the hook cannot run without: missing, it refuses (gen3 task/4839: a commit that lands unscanned is the leak).
const NEED_FLEETD: &str = r#"if [ ! -x "$native_fleetd" ]; then
  echo "[fab guard] REFUSED: the native guard $native_fleetd is not an executable file, so nothing was scanned; a leak that reaches history stays there after a later delete. Restore it, then retry: fab work install-guard --apply --profile leak" >&2
  exit 2
fi
"#;

const USER_HOOK: &str = r#"if [ -x "$user_hook" ]; then
  "$user_hook" "$@" || exit $?
fi
"#;

fn head(door: &str, subs: &Subs) -> String {
    format!("#!/bin/sh\n{MANAGED} {door} leak-profile native v1\n{MARK}\nnative_fleetd={}\nnative_fleet={}\nuser_hook={}\n",
        q(&subs.fleetd), q(&subs.fleet), q(&format!("{}/{door}.fab-user", subs.hooks_dir)))
}

const IDENTITY: &str = r#"[ "$FAB_IDENTITY_SKIP" = "1" ] && fab_skip_leased FAB_IDENTITY_SKIP identity
if [ "$FAB_IDENTITY_SKIP" != "1" ]; then
  fab_rung=identity
  "$native_fleetd" commit-guard identity --allow "$identity_allow" || exit $?
  fab_rung=
fi
"#;

const CARRY: &str = r#"fab_rung=extraction-carry
"$native_fleetd" commit-guard verify-carry || exit $?
fab_rung=
"#;

const PRE_COMMIT_RUNGS: &str = r#"[ "$FAB_CONFLICT_MARKER_SKIP" = "1" ] && fab_skip_leased FAB_CONFLICT_MARKER_SKIP conflict-marker
if [ "$FAB_CONFLICT_MARKER_SKIP" != "1" ]; then
  fab_rung=conflict-marker
  "$native_fleetd" commit-guard conflict-marker --staged || exit $?
  fab_rung=
fi
[ "$FAB_SECRET_SKIP" = "1" ] && fab_skip_leased FAB_SECRET_SKIP secret
if [ "$FAB_SECRET_SKIP" != "1" ]; then
  fab_rung=secret
  "$native_fleetd" commit-guard secret --staged --patterns "$secret_patterns" --admit-file "$secret_admit" || exit $?
  fab_rung=
fi
if [ "$FAB_NEVER_TRACK_SKIP" = "1" ] && fab_skip_leased FAB_NEVER_TRACK_SKIP never-track; then
  exit 0
fi
fab_rung=never-track
"$native_fleetd" commit-guard never-track --staged || exit $?
exit 0
"#;

const MERGE_REFUSED: &str = r#"fab_merge_refused() {
  echo "[fab merge] the merge is NOT committed and HEAD did not move; git leaves it in progress, and \`git merge --abort\` backs it out." >&2
  echo "[fab merge] a blob over the size line is judged against HEAD at BOTH doors: \`git commit\` refuses it too unless the published trunk (origin/HEAD, else origin/main) already holds that same blob, and a legitimate one is declared fleet-bulk=ok in .gitattributes." >&2
  echo "[fab merge] needles, conflict markers and e-mail addresses are judged HERE against HEAD alone, but \`git merge --no-commit\` then \`git commit\` (or \`git commit\` on this merge) credits every parent: content a merged parent already carries is admitted there, content no parent carries is refused there too." >&2
  exit "$1"
}
"#;

const MERGE_RUNGS: &str = r#"[ "$FAB_CONFLICT_MARKER_SKIP" = "1" ] && fab_skip_leased FAB_CONFLICT_MARKER_SKIP conflict-marker
if [ "$FAB_CONFLICT_MARKER_SKIP" != "1" ]; then
  fab_rung=conflict-marker
  "$native_fleetd" commit-guard conflict-marker --staged || fab_merge_refused $?
  fab_rung=
fi
if [ "$FAB_NEVER_TRACK_SKIP" = "1" ] && fab_skip_leased FAB_NEVER_TRACK_SKIP never-track; then
  exit 0
fi
fab_rung=never-track
FAB_NEVER_TRACK_DOOR=merge "$native_fleetd" commit-guard never-track --staged || fab_merge_refused $?
exit 0
"#;

const PUSH: &str = r#"if ! fab_push_stdin=$(cat && printf x); then
  echo "[fab hostpath] REFUSED: cannot read git's pre-push ref lines — nothing was scanned" >&2
  exit 2
fi
fab_push_stdin=${fab_push_stdin%x}
if [ -x "$user_hook" ]; then
  printf '%s' "$fab_push_stdin" | "$user_hook" "$@" || exit $?
fi
fab_rung=shared-history
printf '%s' "$fab_push_stdin" | "$native_fleetd" commit-guard shared-history "--catch-up-timeout=$catch_up" "$@" || exit $?
fab_rung=
if [ "$FAB_HOSTPATH_SKIP" = "1" ] && fab_skip_leased FAB_HOSTPATH_SKIP hostpath; then
  exit 0
fi
fab_rung=hostpath
printf '%s' "$fab_push_stdin" | "$native_fleetd" commit-guard hostpath --pre-push "$@" || exit $?
exit 0
"#;

/// pre-commit (gen3 LEAK_PRECOMMIT_HOOK's native rungs, in its order).
pub fn pre_commit(subs: &Subs) -> String {
    let mut t = head("pre-commit", subs);
    let _ = write!(t, "identity_allow={}\nsecret_patterns={}\nsecret_admit={}\n", q(&subs.identity_allow.join("\n")), q(&subs.secret_patterns), q(&subs.secret_admit));
    for part in [NEED_FLEETD, &trap("pre-commit"), LEASED, USER_HOOK, CARRY, IDENTITY, PRE_COMMIT_RUNGS] {
        t.push_str(part);
    }
    t
}

/// pre-merge-commit (gen3 MERGE_COMMIT_HOOK's native rungs): a merge git completes itself never reaches pre-commit.
pub fn pre_merge_commit(subs: &Subs) -> String {
    let mut t = head("pre-merge-commit", subs);
    let _ = writeln!(t, "identity_allow={}", q(&subs.identity_allow.join("\n")));
    for part in [NEED_FLEETD, &trap("pre-merge-commit"), LEASED, USER_HOOK, IDENTITY, MERGE_REFUSED, CARRY, MERGE_RUNGS] {
        t.push_str(part);
    }
    t
}

/// The provenance stamp (provenance.rs, gen3 cli.py --commit-message): the Fleet-* trailers by the repository's policy. A
/// policy or message that does not read refuses (exit 2), and that exit is the door's.
const PROVENANCE_STAMP: &str = r#""$native_fleetd" commit-guard commit-message "$1""#;

/// The opted-out identity record (provenance.rs, gen3 cli.py --record-provenance), after the note; post-commit never refuses.
const PROVENANCE_RECORD: &str = "if [ -x \"$native_fleetd\" ]; then\n  \"$native_fleetd\" commit-guard record-provenance || true\nfi\nexit 0\n";

/// commit-msg: the repository's own message hook, first and with git's arguments, then the provenance stamp (gen3
/// COMMIT_MESSAGE_HOOK); its exit is the door's.
pub fn commit_msg(subs: &Subs) -> String {
    let mut t = head("commit-msg", subs);
    t.push_str(NEED_FLEETD);
    t.push_str(USER_HOOK);
    t.push_str(PROVENANCE_STAMP);
    t.push('\n');
    t
}

/// post-commit: the repository's own hook, the commit -> session note, the opted-out identity record; it can never refuse.
pub fn post_commit(subs: &Subs) -> String {
    let mut t = head("post-commit", subs);
    t.push_str(&note_block(subs));
    t.push_str(PROVENANCE_RECORD);
    t
}

/// pre-push: the repository's own hook on the same ref lines, then the shared-history and host-path rungs.
pub fn pre_push(subs: &Subs) -> String {
    let mut t = head("pre-push", subs);
    let _ = writeln!(t, "catch_up={}", subs.catch_up);
    for part in [NEED_FLEETD, &trap("pre-push"), LEASED, PUSH] {
        t.push_str(part);
    }
    t
}

/// gen3 scannercheck `seal`: the body digest on line 2.
pub fn seal(text: &str) -> String {
    let digest = fleetd_infra::crypto::sha256_hex(text.as_bytes());
    match text.find('\n') {
        Some(at) => format!("{}{DIGEST}{digest}\n{}", &text[..=at], &text[at + 1..]),
        None => format!("{text}\n{DIGEST}{digest}\n"),
    }
}

/// Whether `text` is a sealed native guard (leak or rail) whose body still matches its digest.
pub fn sealed(text: &str) -> bool {
    let head: Vec<&str> = text.lines().take(8).collect();
    if !head.contains(&MARK) && !head.contains(&RAIL_MARK) {
        return false;
    }
    let (mut stamps, mut body) = (Vec::new(), String::new());
    for line in text.split_inclusive('\n') {
        match line.strip_prefix(DIGEST) {
            Some(d) => stamps.push(d.trim().to_owned()),
            None => body.push_str(line),
        }
    }
    stamps.len() == 1 && fleetd_infra::crypto::sha256_hex(body.as_bytes()) == stamps[0]
}

/// gen3 commithooks `managed`: a hook an installer manages names itself in its first eight lines.
pub fn managed(text: &str) -> bool {
    text.split('\n').take(8).any(|l| l.starts_with(MANAGED))
}

/// Every door's sealed text.
pub fn render(subs: &Subs) -> Vec<(&'static str, String)> {
    DOORS.iter().map(|door| {
        let body = match *door {
            "pre-commit" => pre_commit(subs),
            "pre-merge-commit" => pre_merge_commit(subs),
            "commit-msg" => commit_msg(subs),
            "pre-push" => pre_push(subs),
            _ => post_commit(subs),
        };
        (*door, seal(&body))
    }).collect()
}

// ------------------------------------------------------------------------------------------------------------ the rail profile

/// The marker a native rail guard carries in its first eight lines.
pub const RAIL_MARK: &str = "# native rail guard v1 (fleetd)";
/// The doors the rail profile writes: gen3's rail pre-commit (v21), pre-merge-commit (v9) and pre-push (v19), and gen1's rail
/// commit-msg (v4) and post-commit (v1), whose every refusing rung has a native check (install.rs RAIL_RUNGS). Not written:
/// a rail repository's post-checkout and reference-transaction, which stay its rail owner's.
pub const RAIL_DOORS: [&str; 5] = ["pre-commit", "pre-merge-commit", "commit-msg", "pre-push", "post-commit"];

/// What a rail render bakes beyond the leak profile's.
pub struct RailSubs {
    pub base: Subs,
    /// The private-name rung's audience, LOCAL, TEAM or WORLD.
    pub audience: String,
    pub admit_id_len: usize,
    /// The retired-word ledger (retired_word.ratchet_file) and whether the installed local binding is enabled.
    pub ledger: String,
    pub binding_enabled: bool,
}

/// A rail door's head: gen3's rail hooks ran `<door>.fab-user`, else the older `<door>.helm-user`, first.
fn rail_head(door: &str, subs: &Subs) -> String {
    let own = |kind: &str| q(&format!("{}/{door}.{kind}-user", subs.hooks_dir));
    format!("#!/bin/sh\n{MANAGED} {door} rail-profile native v1\n{RAIL_MARK}\nnative_fleetd={}\nnative_fleet={}\nuser_hook={}\nif [ ! -e \"$user_hook\" ] && [ ! -L \"$user_hook\" ]; then\n  user_hook={}\nfi\n",
        q(&subs.fleetd), q(&subs.fleet), own("fab"), own("helm"))
}

/// One skippable rung: its skip is honoured only under the bypass lease that names it.
fn leased_rung(skip: &str, rung: &str, call: &str, on_refusal: &str) -> String {
    format!("[ \"${skip}\" = \"1\" ] && fab_skip_leased {skip} {rung}\nif [ \"${skip}\" != \"1\" ]; then\n  fab_rung={rung}\n  {call} || {on_refusal}\n  fab_rung=\nfi\n")
}

/// One rung with no skip.
fn bare_rung(rung: &str, call: &str, on_refusal: &str) -> String {
    format!("fab_rung={rung}\n{call} || {on_refusal}\nfab_rung=\n")
}

const RETIRED_WORD: &str = r#""$native_fleetd" commit-guard retired-word --staged --ledger "$retired_word_ledger" --binding-enabled "$retired_word_binding""#;
const HARDCODE: &str = r#""$native_fleetd" commit-guard hardcode --staged"#;

/// The rail pre-commit (gen3 rail pre-commit v21's refusing rungs, in its order: VENUE, IDENTITY, TIMING, then content).
/// Not carried: the WARN-only rungs (vacuous-assertion, silent-cap, orphaned-mock, seat-name, docref, world-prose, the
/// private-name advisory, retired-name, split-budget, devtool), which never refused a commit.
pub fn rail_pre_commit(r: &RailSubs) -> String {
    let s = &r.base;
    let mut t = rail_head("pre-commit", s);
    let _ = write!(t, "identity_allow={}\nsecret_patterns={}\nsecret_admit={}\nprivate_name_audience={}\nprivate_name_id_len={}\nretired_word_ledger={}\nretired_word_binding={}\n",
        q(&s.identity_allow.join("\n")), q(&s.secret_patterns), q(&s.secret_admit), q(&r.audience), r.admit_id_len, q(&r.ledger), u8::from(r.binding_enabled));
    let need = NEED_FLEETD.replace("--profile leak", "--profile rail");
    let staged = |verb: &str| format!("\"$native_fleetd\" commit-guard {verb} --staged");
    for part in [need.as_str(), &trap("pre-commit"), LEASED, USER_HOOK] {
        t.push_str(part);
    }
    t.push_str(&leased_rung("FAB_LANE_DISCIPLINE_SKIP", "lane-discipline", &staged("lane-discipline"), "exit $?"));
    t.push_str(IDENTITY);
    t.push_str(&leased_rung("FAB_INFLIGHT_GATE_SKIP", "in-flight-gate", r#""$native_fleetd" commit-guard in-flight-gate"#, "exit $?"));
    t.push_str(&bare_rung("retired-word", RETIRED_WORD, "exit $?"));
    t.push_str(CARRY);
    t.push_str(&leased_rung("FAB_CONFLICT_MARKER_SKIP", "conflict-marker", &staged("conflict-marker"), "exit $?"));
    t.push_str(&leased_rung("FAB_PRIVATE_NAME_SKIP", "private-name",
        r#""$native_fleetd" commit-guard private-name --staged --audience "$private_name_audience" --admit-id-len "$private_name_id_len""#, "exit $?"));
    t.push_str(&leased_rung("FAB_SECRET_SKIP", "secret",
        r#""$native_fleetd" commit-guard secret --staged --patterns "$secret_patterns" --admit-file "$secret_admit""#, "exit $?"));
    for (skip, rung) in [("FAB_SEAM_DECLARE_SKIP", "seam-declare"), ("FAB_RUNNER_MANIFEST_SKIP", "runner-manifest"),
        ("FAB_CHANGE_NOTE_SKIP", "change-note"), ("FAB_HELP_COMPANION_SKIP", "help-companion")] {
        t.push_str(&leased_rung(skip, rung, &staged(rung), "exit $?"));
    }
    // The hardcode rung has no skip (owner ruling, task/5318), and it sits above never-track's skip.
    t.push_str(&bare_rung("hardcode", HARDCODE, "exit $?"));
    t.push_str("if [ \"$FAB_NEVER_TRACK_SKIP\" = \"1\" ] && fab_skip_leased FAB_NEVER_TRACK_SKIP never-track; then\n  exit 0\nfi\nfab_rung=never-track\n\"$native_fleetd\" commit-guard never-track --staged || exit $?\nexit 0\n");
    t
}

/// The rail pre-merge-commit (gen3 rail pre-merge-commit v9: identity, retired-word, extraction-carry, conflict-marker,
/// hardcode, never-track over the merge result).
pub fn rail_pre_merge_commit(r: &RailSubs) -> String {
    let s = &r.base;
    let mut t = rail_head("pre-merge-commit", s);
    let _ = write!(t, "identity_allow={}\nretired_word_ledger={}\nretired_word_binding={}\n", q(&s.identity_allow.join("\n")), q(&r.ledger), u8::from(r.binding_enabled));
    let need = NEED_FLEETD.replace("--profile leak", "--profile rail");
    for part in [need.as_str(), &trap("pre-merge-commit"), LEASED, USER_HOOK, IDENTITY, MERGE_REFUSED] {
        t.push_str(part);
    }
    t.push_str(&bare_rung("retired-word", RETIRED_WORD, "fab_merge_refused $?"));
    t.push_str(CARRY);
    t.push_str(&leased_rung("FAB_CONFLICT_MARKER_SKIP", "conflict-marker", r#""$native_fleetd" commit-guard conflict-marker --staged"#, "fab_merge_refused $?"));
    t.push_str(&bare_rung("hardcode", HARDCODE, "fab_merge_refused $?"));
    t.push_str("if [ \"$FAB_NEVER_TRACK_SKIP\" = \"1\" ] && fab_skip_leased FAB_NEVER_TRACK_SKIP never-track; then\n  exit 0\nfi\nfab_rung=never-track\nFAB_NEVER_TRACK_DOOR=merge \"$native_fleetd\" commit-guard never-track --staged || fab_merge_refused $?\nexit 0\n");
    t
}

/// gen3 pre-push v19's rungs past the companion, in its order: shared-history (no skip), then the trunk rungs push-land and
/// lease-fence (no skip: gen3 retired both skips 11-21, no use in 30 days; lane-base and authorship ride lease-fence, which
/// gen3 handed git's remote alone), push-tests, and the host-path scan under its leased skip. gen3's seam-land rung was
/// deleted by gen3 itself (11-16, task/12352) and runs nothing.
const RAIL_PUSH: &str = r#"if ! fab_push_stdin=$(cat && printf x); then
  echo "[fab hostpath] REFUSED: cannot read git's pre-push ref lines — nothing was scanned" >&2
  exit 2
fi
fab_push_stdin=${fab_push_stdin%x}
fab_push_refs() { printf '%s' "$fab_push_stdin"; }
if [ -x "$user_hook" ]; then
  fab_push_refs | "$user_hook" "$@" || exit $?
fi
fab_rung=shared-history
fab_push_refs | "$native_fleetd" commit-guard shared-history "--catch-up-timeout=$catch_up" "$@" || exit $?
fab_rung=push-land
fab_push_refs | "$native_fleetd" commit-guard push-land "$@" || exit $?
fab_rung=lease-fence
fab_push_refs | "$native_fleetd" commit-guard lease-fence "$1" || exit $?
fab_rung=push-tests
fab_push_refs | "$native_fleetd" commit-guard push-tests "$@" || exit $?
fab_rung=
if [ "$FAB_HOSTPATH_SKIP" = "1" ] && fab_skip_leased FAB_HOSTPATH_SKIP hostpath; then
  exit 0
fi
fab_rung=hostpath
fab_push_refs | "$native_fleetd" commit-guard hostpath --pre-push "$@" || exit $?
exit 0
"#;

/// The rail pre-push (gen3 rail pre-push v19's refusing rungs, in its order, RAIL_PUSH).
pub fn rail_pre_push(r: &RailSubs) -> String {
    let s = &r.base;
    let mut t = rail_head("pre-push", s);
    let _ = writeln!(t, "catch_up={}", s.catch_up);
    let need = NEED_FLEETD.replace("--profile leak", "--profile rail");
    for part in [need.as_str(), &trap("pre-push"), LEASED, RAIL_PUSH] {
        t.push_str(part);
    }
    t
}

/// The rail commit-msg (gen1 rail commit-msg v4): the repository's own message hook first, with git's arguments, then the
/// attribution rung (trailer.rs) under its leased skip, judging the message as authored, then the provenance stamp (gen3's
/// leak commit-msg, which a rail repository also carried): the Fleet-* trailers by the repository's policy, idempotent, with
/// no skip, as gen3's had none. A missing fleetd WARNS and passes, as gen1's missing snapshot did: the pre-commit before it
/// already refused a commit with no native guard, so this door never disarms another.
pub fn rail_commit_msg(r: &RailSubs) -> String {
    let s = &r.base;
    let mut t = rail_head("commit-msg", s);
    for part in [&trap("commit-msg"), LEASED, USER_HOOK] {
        t.push_str(part);
    }
    t.push_str("if [ ! -x \"$native_fleetd\" ]; then\n  echo \"[fab trailer] WARNING: the native guard $native_fleetd is not an executable file, so the attribution check and the provenance stamp were SKIPPED; restore it: fab work install-guard --apply --profile rail\" >&2\n  exit 0\nfi\n");
    t.push_str(&leased_rung("FAB_TRAILER_SKIP", "trailer", r#""$native_fleetd" commit-guard trailer "$1""#, "exit $?"));
    t.push_str(&bare_rung("commit-message", PROVENANCE_STAMP, "exit $?"));
    t.push_str("exit 0\n");
    t
}

/// The rail post-commit (gen1 rail post-commit v1 and gen3's post-commit v1): the repository's own hook, the commit ->
/// session note, then the opted-out identity record; it never refuses.
pub fn rail_post_commit(r: &RailSubs) -> String {
    let mut t = rail_head("post-commit", &r.base);
    t.push_str(&note_block(&r.base));
    t.push_str(PROVENANCE_RECORD);
    t
}

/// Every rail door's sealed text.
pub fn render_rail(r: &RailSubs) -> Vec<(&'static str, String)> {
    RAIL_DOORS.iter().map(|door| {
        let body = match *door {
            "pre-commit" => rail_pre_commit(r),
            "pre-merge-commit" => rail_pre_merge_commit(r),
            "commit-msg" => rail_commit_msg(r),
            "post-commit" => rail_post_commit(r),
            _ => rail_pre_push(r),
        };
        (*door, seal(&body))
    }).collect()
}
