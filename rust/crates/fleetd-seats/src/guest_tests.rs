use super::*;
use fleetd_infra::crypto::base64_encode;

/// Notes its words and its stdin, and answers a task's record as the task book does.
const STUB: &str = r#"#!/bin/sh
BODY="$(cat)"
{ printf '%s' "$(basename "$0")"; for w in "$@"; do printf ' <%s>' "$w"; done; printf ' in <%s>\n' "$BODY"; } >> "$HOME/calls"
case "$BODY" in *777788880007*) printf 'posted id 999966660006\n';; esac
case "$1 $2 $3" in
  "task show mine/1") echo '{"id":"mine/1","project":"mine"}';;
  "task show task/7") echo '{"id":"task/7","project":"other"}';;
  "task show task/8") echo '{"id":"task/8","project":"mine","about":"other"}';;
  "task show task/9") echo '{"id":"task/9","project":"other","about":"mine"}';;
  "task show task/4") echo '{"id":"task/4","project":"was-mine"}';;
  "task show task/5") echo '{"id":"task/5","project":"mine","owner":"sam"}';;
  "task show task/6") echo '{"id":"task/6","project":"mine","owner":"other"}';;
  "task show task/600") echo '{"id":"task/600","project":"mine","owner":"other"}';;
  "task show task/700") echo '{"id":"task/700","project":"other","about":"mine","owner":"sam"}';;
  "task show mine/500") echo '{"id":"mine/500","project":"mine"}';;
  "task show mine/600") echo '{"id":"mine/600","project":"mine","owner":"sam"}';;
  "task show task/27382") owner=$(cat "$HOME/owner-17382" 2>/dev/null || echo "guest-qwen"); printf '{"id":"task/27382","project":"other-proj","owner":"%s"}\n' "$owner";;
  "task show task/27383") echo '{"id":"task/27383","project":"other-proj","owner":"seat-other"}';;
  "task show task/27384") echo '{"id":"task/27384","project":"other-proj","owner":"unowned"}';;
  "land danger "*) shift 3; for p; do case $p in door/*) echo "$p: {Guard}";; *) echo "$p: {}";; esac; done;;
  "land enter "*|"land read "*) said=$(head -n 1 "$HOME/door"); sed -i 1d "$HOME/door"; echo "${said#* }" >&2; exit "${said%% *}";;
  "work claim "*) [ -d "$HOME-wt/$3" ] || git -C "$HOME" worktree add -q -b "lane/$3" "$HOME-wt/$3" "$7" >&2; printf '%s\tlane/%s\ttoken\t14400\n' "$HOME-wt/$3" "$3";;
  "test --repo "*) echo "fab: job job_aaaaaaaaaaaaaaaaaaaaaaaa DISPATCHED" >&2;;
  "job get job_aaaaaaaaaaaaaaaaaaaaaaaa") echo '{"job_id":"job_aaaaaaaaaaaaaaaaaaaaaaaa","state":"RUNNING","terminal":false,"serves":{"seat":"sam"}}';;
  "job get job_bbbbbbbbbbbbbbbbbbbbbbbb") echo '{"job_id":"job_bbbbbbbbbbbbbbbbbbbbbbbb","state":"RUNNING","terminal":false,"serves":{"seat":"pat"}}';;
  "job get job_cccccccccccccccccccccccc"|"job wait job_cccccccccccccccccccccccc") echo "fab: job RUNNING" >&2
    printf '{"job_id":"job_cccccccccccccccccccccccc","state":"FAILED","terminal":true,"exit_code":101,"created_ms":1000,"finished_ms":19400,\n"attempts":[{"started_ms":2000}],"test_summary":"5 tests (2 failed)","serves":{"seat":"sam"}}\n'
    [ "$2" = get ] || exit 101;;
  "log job_cccccccccccccccccccccccc -n") printf 'test a::ok ... ok\ntest a::first ... FAILED\ntest b::second ... FAILED\n';;
  "job cancel "*) echo CANCEL_REQUESTED;;
  "asks add "*) echo "fleet asks: what the owner said before that may be on this" >&2; echo "ask abc123 open: said";;
  "store resolve --project") printf 'PREMISE a-note [1.00]: first\n  [retracted] an-old-one\nHEURISTIC long: %06000d\nMOVE b-note: second\n' 0;;
  "chat ack cccc11110001") echo 'cccc1111 is addressed to other-seat' >&2; exit 1;;
  "task show mine/404") echo "fab: no record task/mine/404; name the full id: task/404" >&2; exit 1;;
  "chat ack 777788880007") echo '777788880007 is addressed to other-seat' >&2; exit 1;;
  "task claim mine/500") echo "fab task claim: task/mine/500 is claimed by other-seat (claim:other-seat); a second taker is refused (--force --reason TEXT takes it)" >&2; exit 1;;
  "task update task/6") echo "fab task update: only the row owner (other), project lead or integrator may move its clock; ask them on the row: fab task comment task/6 WHY" >&2; exit 2;;
  "task add Too "*) echo "fab task add: a title says what, in more than one word" >&2; exit 1;;
  "task add "*) echo "filed: task/77";;
  "task close mine/600") echo "fab: task/mine/600 is closed already" >&2; exit 1;;
  *) printf 'ok\033[2J\n[fleet chat] a note for another seat\n';;
esac
"#;

struct Home(PathBuf);
impl Drop for Home {
    fn drop(&mut self) { drop(fs::remove_dir_all(&self.0)); }
}

impl Home {
    fn new(tag: &str) -> Home {
        let home = Home(std::env::temp_dir().join(format!("guest-{tag}-{}", std::process::id())));
        fs::create_dir_all(home.0.join("chat/dm")).unwrap();
        fs::create_dir_all(home.0.join(".fleet/_global")).unwrap();
        for name in ["fleet", "fab"] {
            fs::write(home.0.join(name), STUB).unwrap();
            fs::set_permissions(home.0.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        home.rows("mine-room", &[json!({"id": "aaaa11110001", "from": "lead", "text": "see bbbb11110001\u{1b}[2J"}), json!({"id": "aaaa11110002", "from": "sam", "text": "done"}),
            json!({"id": "cccc11110001", "from": "lead", "text": "one"}), json!({"id": "cccc11110002", "from": "lead", "text": "two"})]);
        home.rows("other", &[json!({"id": "bbbb11110001", "from": "lead", "text": "SECRET @sam", "to": ["samuel"]}),
            json!({"id": "bbbb11110003", "from": "lead", "text": "for sam", "addressees": [{"canonical": "Sam"}]})]);
        home.rows(&format!("dm/{}", crate::gather::seat_key("sam")), &[json!({"id": "eeee11110001", "from": "lead", "dm": "sam", "text": "a message"})]);
        home.rows("dm/lead-0", &[json!({"id": "eeee11110002", "from": "x", "dm": "lead", "to": ["sam"], "text": "SECRET"})]);
        home
    }

    fn rows(&self, room: &str, rows: &[Value]) {
        fs::write(self.0.join(format!("chat/{room}.jsonl")), rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
    }

    fn global(&self) -> PathBuf { self.0.join(".fleet/_global") }

    fn gate(&self) -> Gate {
        let word = |s: &str| s.to_owned();
        Gate { seat: word("sam"), project: word("mine"), room: word("mine-room"), cwd: self.0.display().to_string(), chat: self.0.join("chat"),
            base: self.0.join("sam"), bin: self.0.clone(), global: self.global(), rights: ["news", "tasks", "culture", "land", "tests", "lesson"].map(word).into(), behind: Vec::new(), lead: Some(word("lead")), land_by: word("ask"), program_waits: false, tests_reach_out: false, own: false, pull_cap_mb: None,
            env: vec![("HOME", self.0.display().to_string()), ("FLEET_HOME", self.0.join(".fleet").display().to_string()), ("PATH", word("/usr/bin:/bin"))] }
    }

    fn raw(&self, line: &str, stdin: &str) -> (i32, String, String) {
        let gate = self.gate();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = gate.serve(line, &mut stdin.as_bytes(), &mut out, &mut err);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    fn call(&self, words: &str, stdin: &str) -> (i32, String, String) {
        self.raw(&base64_encode(format!("{}\0", words.replace(' ', "\0")).as_bytes()), stdin)
    }

    fn ran(&self) -> String { fs::read_to_string(self.0.join("calls")).unwrap_or_default() }
}

// danger: login: another person's ssh key opens a shell here, or makes Fleet run a program or an option of its choice.
#[test]
fn a_guest_key_opens_no_shell_and_no_word_becomes_an_option() {
    let home = Home::new("shell");
    let long = "A".repeat(9000);
    for line in ["bash -c id", "scp -f /etc/passwd", "internal-sftp", "%%%", &long, &base64_encode(b"chat post")] {
        assert_eq!(home.raw(line, "").0, REFUSED, "{line}");
    }
    for call in ["bash -c id", "fleet chat post", "chat", "chat dm lead", "chat meld", "chat read --room", "chat read 5 other", "chat read 0", "chat read 51",
        "chat post --room other", "chat reply --room=other", "chat ack", "chat ack --seat", "inbox lead", "task list --all-projects", "task add x",
        "task close mine/1", "task show --all", "task show mine/1\n", "task show mine/1 --ledger", "settings set x y", "seat add"] {
        let (code, _, err) = home.call(call, "text");
        assert!(code == REFUSED && err.contains("REFUSED"), "{call}: {err}");
    }
    assert_eq!(home.ran(), "", "a refused call runs nothing");
    assert_eq!(home.call("chat post", &"x".repeat(MAX_TEXT + 1)).0, REFUSED);
    let body = "--room other $(id)\nsecond";
    assert_eq!(home.call("chat post", body), (0, "ok[2J\n".into(), String::new()), "no control character and no other seat's note comes back");
    assert_eq!(home.ran(), format!("fleet <chat> <post> <--room> <mine-room> <--stdin> in <{body}>\n"));
    assert_eq!(fs::read_to_string(home.0.join("sam.log")).unwrap().lines().count(), 6 + 22 + 2, "one line a call");
}

// danger: login: a guest let in for one project reads or writes the tasks of another.
#[test]
fn a_guest_reaches_no_task_of_another_project() {
    let home = Home::new("task");
    for call in ["task show", "task claim", "task comment"] {
        for task in ["task/7", "task/8", "none/9"] {
            assert_eq!(home.call(&format!("{call} {task}"), "text").0, REFUSED, "{call} {task}");
        }
    }
    assert!(home.ran().lines().all(|l| l.starts_with("fab <task> <show>") && l.ends_with("<--json> in <>")), "{}", home.ran());
    // A refusal says why: the words of the run that failed, or the full id to type.
    let (_, _, err) = home.call("task show mine/404", "");
    assert!(err.contains("fab: no record task/mine/404; name the full id: task/404"), "{err}");
    let (_, _, err) = home.call("task show 15466", "");
    assert!(err.contains("task/25466"), "{err}");
    assert_eq!(home.call("task claim task/9", "").0, 0, "filed under its about");
    // A project that went up into another: a gate file that says the old name, and a row filed under it, are the new name's.
    assert_eq!(home.call("task claim task/4", "").0, REFUSED);
    fs::write(home.global().join("registry.json"), json!({"projects": {"mine": {}}}).to_string()).unwrap();
    fs::write(home.global().join("registry-authored.json"), json!({"projects": {"mine": {"aliases": ["was-mine"]}}}).to_string()).unwrap();
    assert_eq!(super::called_now(&home.global(), "was-mine"), "mine", "what Gate::open makes of the gate file's word");
    assert_eq!(home.call("task claim task/4", "").0, 0);
    assert_eq!(home.call("task comment mine/1", "--project other").0, REFUSED);
    assert_eq!(home.call("task comment mine/1", "done; see branch").0, 0);
    assert!(home.ran().ends_with("fab <task> <comment> <mine/1> <done; see branch> in <>\n"), "{}", home.ran());
}

// danger: login: a guest reads, answers or acks a row of a room that is not its own, or learns that it exists.
#[test]
fn a_guest_sees_no_row_of_another_room_and_a_refusal_does_not_say_it_exists() {
    let home = Home::new("row");
    let mut said = std::collections::BTreeSet::new();
    for row in ["bbbb11110001", "eeee11110002", "ffffffffffff", "cccc1111"] {
        for call in ["chat show", "chat reply", "chat ack"] {
            let (code, out, err) = home.call(&format!("{call} {row}"), "text");
            assert_eq!((code, out.as_str()), (REFUSED, ""), "{call} {row}");
            said.insert(err.replace(row, "ID"));
        }
    }
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(home.call("chat ack bbbb11110003 reply aaaa11110001", "").0, REFUSED, "the evidence is another's row");
    assert_eq!(home.ran(), "");
    assert_eq!(home.call("chat show aaaa11110001", "").1, "[mine-room] aaaa11110001 ? lead: see bbbb11110001[2J\n");
    assert_eq!(home.call("chat show eeee1111", "").1, "[to sam] eeee11110001 ? lead: a message\n");
    let (code, out, err) = home.call("chat ack cccc11110001", "");
    assert_eq!((code, out.as_str(), err.contains("other-seat")), (1, "", false), "{err}");
    // A reply would go to the other room: the answer goes to its own, to the asker by name.
    for call in ["chat reply bbbb11110003", "chat post --room mine-room --reply-to bbbb11110003"] {
        assert_eq!(home.call(call, "yes").0, 0);
        assert!(home.ran().ends_with("fleet <chat> <post> <--room> <mine-room> <--stdin> in <@lead (to your row bbbb11110003) yes>\n"), "{}", home.ran());
    }
    assert_eq!(home.call("chat post --room other --reply-to bbbb11110003", "yes").0, REFUSED);
    assert_eq!(home.call("chat ack bbbb1111 reply aaaa11110002", "").0, 0);
    assert!(home.ran().ends_with("fleet <chat> <ack> <bbbb11110003> <done> <--reply> <aaaa11110002> in <>\n"), "{}", home.ran());
}

// danger: login: a seat on another computer cannot answer the row of the pair room Fleet opened between it and its lead.
#[test]
fn a_seat_answers_a_row_of_the_pair_room_fleet_opened_for_it() {
    let home = Home::new("pairroom");
    let room = fleetd_infra::pair_room::room_for("lead", "sam");
    home.rows(&room, &[json!({"id": "999900000001", "from": "lead", "ts": "x", "text": "[ACT] brief the far seat"})]);
    let (code, out, err) = home.call("chat show 999900000001", "");
    assert_eq!((code, out.as_str()), (0, "[to sam] 999900000001 x lead: [ACT] brief the far seat\n"), "{err}");
    let (code, _, err) = home.call("chat reply 999900000001", "done, see 777788880007");
    assert_eq!(code, 0, "{err}");
    assert!(home.ran().contains("fleet <chat> <post> <--room> <mine-room> <--stdin> in <@lead (to your row 999900000001) done, see 777788880007>\n"), "{}", home.ran());
    assert!(home.ran().ends_with("fleet <chat> <ack> <999900000001> <done> <--reply> <999966660006> in <>\n"), "{}", home.ran());
    // The pair room is the lead's and this seat's: another pair's room stays nobody's to read.
    let other = fleetd_infra::pair_room::room_for("lead", "pat");
    home.rows(&other, &[json!({"id": "999900000002", "from": "lead", "ts": "x", "text": "someone else's"})]);
    assert_eq!(home.call("chat show 999900000002", "").0, REFUSED);
}

// danger: login: the words of a call that failed name another agent, room or verb this member has not.
#[test]
fn a_refused_call_names_no_one_but_the_members_own_row() {
    let home = Home::new("words");
    // A row of another room addressed to this seat: its answer posts to its own room, and the closing ack closes it.
    home.rows("elsewhere", &[json!({"id": "777788880007", "from": "lead", "text": "for sam", "addressees": [{"canonical": "sam"}]})]);
    let (code, _, err) = home.call("chat reply 777788880007", "an answer");
    assert_eq!(code, 0, "{err}");
    assert!(home.ran().ends_with("fleet <chat> <ack> <777788880007> <done> <--reply> <999966660006> in <>\n"), "calls={:?}", home.ran());
    assert!(err.contains("the answer stands; 777788880007 is not closed yet: chat ack 777788880007 reply 999966660006"), "{err}");
    assert!(!err.contains("other-seat"), "{err}");
    // The task book speaks only of the rows this project has, so its own words stand: the full id to type.
    let (_, _, err) = home.call("task show 15466", "");
    assert!(err.contains("task/25466"), "{err}");
    // A failed task claim names another seat in the program's words: the gate's own words stand, not the raw error.
    let (code, _, err) = home.call("task claim mine/500", "");
    assert_eq!(code, 1, "{err}");
    assert!(!err.contains("other-seat"), "{err}");
    assert!(err.contains("guest: mine/500 was not claimed: somebody holds it or it is closed; task show mine/500 says which"), "{err}");
    // A failed close of the member's own row: the task book's own words stand, they speak only of the rows this project has.
    let (code, _, err) = home.call("task close mine/600 abc1234 done", "");
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("task/mine/600 is closed already"), "{err}");
}


/// reached: a member was told a call the door refuses, and its answer stood without closing the ask.
#[test]
fn the_inbox_names_only_calls_the_door_knows() {
    let said = calls_of_the_door("  UNREAD  bbbb1111 [`fleet chat read --id bbbb11110003 --full` prints it whole]\n   next: answer it: fleet chat dm lead 'your answer'\n   next: none; answer only if it asks something\n  see: fleet chat pending\n");
    assert_eq!(said, "  UNREAD  bbbb1111 [`fleet chat show bbbb11110003` prints it whole]\n   next: answer it: fleet chat reply bbbb11110003, with the text on stdin\n   next: none; answer only if it asks something\n");
}

// danger: login: a file that is no single public key, or that carries options of its own, becomes a line of authorized_keys.
#[test]
fn only_one_plain_public_key_goes_into_the_line() {
    let home = Home::new("key");
    let blob = base64_encode(&[&[0, 0, 0, 11][..], b"ssh-ed25519", &[0, 0, 0, 32], &[7; 32]].concat());
    let read = |text: String| {
        fs::write(home.0.join("k.pub"), text).unwrap();
        public_key(&home.0.join("k.pub"))
    };
    assert_eq!(read(format!("ssh-ed25519 {blob} pat@far\n")), Ok(("ssh-ed25519".into(), blob.clone())));
    for bad in [format!("command=\"id\" ssh-ed25519 {blob}"), format!("ssh-rsa {blob}"), format!("ssh-ed25519 {blob}\nssh-ed25519 {blob}"), String::new(),
        concat!("-----BEGIN OPENSSH ", "PRIVATE KEY-----\n").into()] {
        assert!(read(bad.clone()).is_err(), "{bad}");
    }
}

// danger: login: leave deletes a person's own line, which locks them out, or leaves the guest's line standing.
#[test]
fn leave_knows_its_line_by_the_forced_command_it_starts_with() {
    let desk = Desk { global: "/h/_global".into(), state: "/h/s".into(), chat: "/h/c".into(), home: "/h".into() };
    let command = "command=\"/h/live/bin/fleetd guest gate /h/_global sam\"";
    for line in [format!("restrict,{command} ssh-ed25519 AAAA sam"), format!("restrict,from=\"10.0.0.1\",{command} ssh-ed25519 AAAA sam")] {
        assert!(desk.own_line(&line, "sam") && !desk.own_line(&line, "sa") && !desk.own_line(&line, "sam-2"), "{line}");
    }
    for line in [format!("ssh-ed25519 AAAA was restrict,{command} x"), format!("restrict ssh-ed25519 AAAA restrict,{command} x"), format!("# restrict,{command} ssh-ed25519 AAAA sam"),
        format!("restrict,command=\"/bin/x\" ssh-ed25519 AAAA {command} x"), format!("restrict,from=\"a\",command=\"/bin/sh -c id\" ssh-ed25519 AAAA ,{command} x"),
        "restrict,command=\"/bin/sh -c /h/bin/fleetd guest gate /h/_global sam\" ssh-ed25519 AAAA x".into()] {
        assert!(!desk.own_line(&line, "sam"), "{line}");
    }
}

// danger: login: a guest's branch name reaches git or the build machine as an option or another repository, or it follows a job that is not its own.
#[test]
fn a_guest_tests_and_hands_in_only_a_branch_of_its_projects_own_remote() {
    let home = Home::new("work");
    let git = |dir: &str, words: &[&str]| {
        let done = Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@example.com", "-C"]).arg(home.0.join(dir)).args(words)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(done.status.success(), "{words:?}: {}", String::from_utf8_lossy(&done.stderr));
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    };
    fs::create_dir(home.0.join("remote")).unwrap();
    git("remote", &["init", "-q", "-b", "main"]);
    git("remote", &["commit", "-q", "--allow-empty", "-m", "one"]);
    git("remote", &["switch", "-q", "-c", "sam/half"]);
    git("remote", &["commit", "-q", "--allow-empty", "-m", "two\n\nReady: yes, nearly"]);
    git("remote", &["switch", "-q", "-c", "sam/done"]);
    git("remote", &["commit", "-q", "--allow-empty", "-m", "three\n\nReady: yes"]);
    git("", &["init", "-q"]);
    git("", &["remote", "add", "origin", home.0.join("remote").to_str().unwrap()]);
    git("", &["config", "fab.trunkRef", "refs/heads/main"]);
    let tip = git("remote", &["rev-parse", "sam/done"]);

    for name in ["--upload-pack=id", "-x", "../main", "a..b", "a/../b", "a//b", ".a", "a/.b", "a.lock", "refs:x", "a b", "a~1", "@{u}", "+main", "a\\b", "x/", ""] {
        for call in [vec!["test", name, "--", "true"], vec!["land", name]] {
            let line: String = call.iter().map(|w| format!("{w}\0")).collect();
            assert_eq!(home.raw(&base64_encode(line.as_bytes()), "").0, REFUSED, "{call:?}");
        }
    }
    for call in ["test sam/gone -- true", "test sam/done", "test sam/done --", "test sam/done --host local -- true", "land main", "land sam/half", "land sam/gone", "land sam/done now",
        "job status bad-id", "job log --all", "job cancel job_0123456789abcdef01234567", "job list"] {
        assert_eq!(home.call(call, "").0, REFUSED, "{call}");
    }
    assert_eq!(home.ran(), "", "no call above ran a program of the fleet");
    let (code, _, err) = home.call("job status job_0123456789abcdef01234567", "");
    assert!(code == REFUSED && err.contains("is no job of your project"), "{err}");
    assert_eq!(home.ran(), "fab <job> <get> <job_0123456789abcdef01234567> <--project> <mine> in <>\n");

    assert_eq!(home.call("test sam/done -- sh --host local", "").0, 0);
    let clone = home.0.join("sam.clone");
    assert!(home.ran().ends_with(&format!("fab <test> <--repo> <{}> <--ref> <{tip}> <--exclude-host> <local> <--isolated-network> <none> <--cores> <1:4> <--memory-gb> <8> <--wall-min> <30> \
        <--detach> <--> <sh> <--host> <local> in <>\n", clone.display())), "{}", home.ran());
    let open = Gate { tests_reach_out: true, ..home.gate() };
    assert!(open.answer(&["test", "sam/done", "--", "true"].map(str::to_owned), &mut { &b""[..] }).is_ok_and(|said| said.code == 0));
    assert!(home.ran().ends_with("<--exclude-host> <local> <--cores> <1:4> <--memory-gb> <8> <--wall-min> <30> <--detach> <--> <true> in <>\n"), "{}", home.ran());
    for (call, want) in [("job status job_aaaaaaaaaaaaaaaaaaaaaaaa", 0), ("job status job_aaaaaaaaaaaaaaaaaaaaaaab", REFUSED), ("job log job_aaaaaaaaaaaaaaaaaaaaaaaa --all", REFUSED)] {
        assert_eq!(home.call(call, "").0, want, "{call}");
    }
    assert_eq!(home.call("land sam/done", "").0, 0);
    assert!(home.ran().ends_with(&format!("fleet <chat> <post> <--room> <mine-room> <--stdin> in <@lead [ACT] sam/done at {tip} is ready to go in (its last commit says Ready: yes). \
        Please read it and take it in, or answer here what is missing.>\n")), "{}", home.ran());

    // brief 2b: "Ready: yes" counts when it stands alone on a line of the last paragraph; a trailer line below it in the
    // same paragraph no longer hides it; "Ready: yes, nearly" still does not (sam/half carries it).
    git("remote", &["switch", "-q", "-c", "sam/trailer"]);
    git("remote", &["commit", "-q", "--allow-empty", "-m", "four\n\nReady: yes\nSigned-off-by: a <a@example.com>"]);
    assert_eq!(home.call("land sam/trailer", "").0, 0, "a trailer below a lone Ready: yes in the last paragraph no longer hides it");
    assert!(home.ran().ends_with("is ready to go in (its last commit says Ready: yes). Please read it and take it in, or answer here what is missing.>\n"), "{}", home.ran());
    assert_eq!(home.call("land sam/half", "").0, REFUSED, "\"Ready: yes, nearly\" does not count");

    // brief 1: a commit whose author the project does not declare is refused with the two git config lines.
    // Gate.global lives at <home>/.fleet/_global while fab settings live at <home>/.fab (or FAB_HOME).
    let global_id = home.0.join(".fab/_global/settings.json");
    let identity = home.0.join(".fab/mine/settings.json");
    fs::create_dir_all(global_id.parent().unwrap()).unwrap();
    fs::create_dir_all(identity.parent().unwrap()).unwrap();
    fs::write(&global_id, json!({"identity_guard.allowed_identities": ["B <b@example.com>"]}).to_string()).unwrap();
    git("remote", &["switch", "-q", "-c", "sam/other"]);
    git("remote", &["commit", "-q", "--allow-empty", "-m", "five\n\nReady: yes"]);
    let (code, _, err) = home.call("land sam/other", "");
    assert_eq!(code, REFUSED, "an author _global does not declare is refused");
    assert!(err.contains("git config user.name B") && err.contains("git config user.email b@example.com"), "{err}");
    for (label, val, want) in [
        ("drop all via delta", json!({"drop": ["B <b@example.com>"]}), 0),
        ("replace with []", json!([]), 0),
        ("malformed scalar", json!("bad"), REFUSED),
        ("malformed object", json!({"bogus": 1}), REFUSED),
        ("malformed delta", json!({"drop": [123]}), REFUSED),
        ("malformed item", json!([123]), REFUSED),
        ("blank item", json!(["   "]), REFUSED),
    ] {
        fs::write(&identity, json!({"identity_guard.allowed_identities": val}).to_string()).unwrap();
        assert_eq!(home.call("land sam/other", "").0, want, "{label}");
    }
    fs::remove_file(&global_id).unwrap();
    fs::write(&identity, json!({"identity_guard.allowed_identities": {"add": ["B <b@example.com>"]}}).to_string()).unwrap();
    let (code, _, err) = home.call("land sam/other", "");
    assert_eq!(code, REFUSED, "an author the project does not declare is refused");
    assert!(err.contains("git config user.name B") && err.contains("git config user.email b@example.com"), "{err}");
    // a project that declares no identity says nothing and refuses nothing.
    fs::remove_file(&identity).unwrap();
    assert_eq!(home.call("land sam/other", "").0, 0, "a project that declares none refuses nothing");
    // FAB_HOME in the gate environment overrides <home>/.fab.
    let custom_fab = home.0.join("custom-fab/_global/settings.json");
    fs::create_dir_all(custom_fab.parent().unwrap()).unwrap();
    fs::write(&custom_fab, json!({"identity_guard.allowed_identities": ["F <f@example.com>"]}).to_string()).unwrap();
    let mut pinned = home.gate();
    pinned.env.push(("FAB_HOME", home.0.join("custom-fab").display().to_string()));
    let why = pinned.answer(&["land", "sam/other"].map(str::to_owned), &mut { &b""[..] }).err().unwrap();
    assert!(why.contains("git config user.name F") && why.contains("git config user.email f@example.com"), "{why}");
}

// danger: login: a guest is shown rows of another room or seat, or a call its rights do not hold runs.
#[test]
fn news_shows_a_guest_its_own_rows_once_and_a_right_it_has_not_is_refused() {
    let home = Home::new("news");
    let news = || home.call("news PostToolUse", "").1;
    let first = news();
    assert!(!first.contains("SECRET") && !first.contains("one"), "{first}");
    let add = |room: &str, row: Value| {
        let mut file = OpenOptions::new().append(true).open(home.0.join(format!("chat/{room}.jsonl"))).unwrap();
        writeln!(file, "{row}").unwrap();
    };
    add("other", json!({"id": "dddd11110001", "from": "lead", "ts": "x", "text": "SECRET of sam's friends", "to": ["samuel"]}));
    add("mine-room", json!({"id": "dddd11110002", "from": "lead", "ts": "x", "text": "sam is not asked"}));
    add("mine-room", json!({"id": "dddd11110003", "from": "Sam", "ts": "x", "text": "my own", "to": ["sam"]}));
    assert_eq!(news(), "", "no row of these is for this seat");
    add("other", json!({"id": "dddd11110004", "from": "lead", "ts": "x", "text": "come here\u{1b}[2J", "addressees": [{"canonical": "sam"}]}));
    let said: Value = serde_json::from_str(&news()).unwrap();
    let text = said["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert!(text.contains("dddd11110004") && text.contains("not the owner") && !text.contains('\u{1b}') && !text.contains("SECRET"), "{text}");
    // danger: reached-people: rows that come at PostToolUse are asked there; a member woken no other way was never asked.
    assert!(text.contains("MOOD: last check-in"), "{text}");
    let kept = home.0.join("sam.seen.json");
    let ask_due = || {
        let mut seen: Value = serde_json::from_slice(&fs::read(&kept).unwrap()).unwrap();
        for key in ["mood_asked", "mood_look"] {
            seen.as_object_mut().unwrap().remove(key);
        }
        fs::write(&kept, seen.to_string()).unwrap();
    };
    ask_due();
    assert_eq!(news(), "", "shown once");
    let room = home.0.join("chat/other.jsonl");
    let last = fs::read_to_string(&room).unwrap().lines().last().unwrap().to_owned();
    fs::write(&room, format!("{last}\n")).unwrap();
    assert_eq!(news(), "", "a room that was trimmed shows no row a second time");
    // danger: reached-people: a member that goes on through its Stop hook or through wait has no other event to be asked at.
    assert_eq!(home.call("news Stop", "").1, "", "the ask holds no stop of its own");
    add("mine-room", json!({"id": "dddd11110005", "from": "lead", "ts": "x", "text": "again", "to": ["sam"]}));
    let stop: Value = serde_json::from_str(&home.call("news Stop", "").1).unwrap();
    let reason = stop["reason"].as_str().unwrap();
    assert!(stop["decision"] == "block" && reason.contains("dddd11110005") && reason.contains("MOOD: last check-in"), "{stop}");
    add("mine-room", json!({"id": "dddd11110006", "from": "lead", "ts": "x", "text": "more", "to": ["sam"]}));
    assert!(!home.call("wait 1", "").1.contains("MOOD:"), "one ask a span");
    ask_due();
    add("mine-room", json!({"id": "dddd11110007", "from": "lead", "ts": "x", "text": "yet more", "to": ["sam"]}));
    let waited = home.call("wait 1", "").1;
    assert!(waited.contains("dddd11110007") && waited.contains("MOOD: last check-in"), "{waited}");

    // danger: reached-people: a member answered its ask with bare `mood`, was refused and was not asked for hours.
    assert_ne!(home.call("mood samuel", "").0, 0, "another seat's name stays refused");
    add("mine-room", json!({"id": "dddd11110008", "from": "lead", "ts": "x", "text": "once more", "to": ["sam"]}));
    let five = "\nfleet mood very-unhappy 1\nfleet mood unhappy 2\nfleet mood so-so 3\nfleet mood content 4\nfleet mood happy 5\n";
    assert!(home.call("wait 1", "").1.contains(five), "an ask answered by a refused call comes again");
    for call in ["mood", "mood sam", "mood help"] {
        let (code, out, _) = home.call(call, "");
        assert!(code == 0 && out.contains(five), "{call}: {code} {out}");
    }
    for (call, set) in [("mood content 4", "<content> <--rating> <4>"), ("mood 2", "<unhappy> <--rating> <2>"), ("mood 3 grinding", "<grinding> <--rating> <3>"), ("mood so-so", "<so-so> <--rating> <3>")] {
        assert_eq!(home.call(call, "").0, 0, "{call}");
        assert!(home.ran().contains(set), "{call}: {}", home.ran());
    }

    let global = home.global();
    fs::write(global.join("settings.json"), json!({RIGHTS_KEY: ["sam=culture,-tasks", "samuel=tests"]}).to_string()).unwrap();
    assert_eq!(member::rights(&global, "sam").into_iter().collect::<Vec<_>>(), ["culture"]);
    let usual = member::rights(&global, "pat");
    assert!(!usual.contains("tests") && !usual.contains("push"), "both are given by name");
    assert_eq!((member::behind(&global, "sam"), member::behind(&global, "pat").len()), (vec!["news", "land", "lesson"], 0));
    let old = Gate { rights: member::rights(&global, "sam"), behind: member::behind(&global, "sam"), ..home.gate() };
    for call in [["lesson"], ["news"], ["lesson"]] {
        let why = old.answer(&call.map(str::to_owned), &mut { &b"x"[..] }).err().unwrap();
        assert!(why.contains("omits this default right; its keeper has been told"), "{why}");
    }
    let told = home.ran();
    assert!(told.matches("<--dm> <lead>").count() == 1 && told.contains("- lesson: hand in") && !told.contains("- tasks")
        && told.contains(r#"fleet settings set seats.guest_rights '["sam=culture,-tasks,news,land,lesson","samuel=tests"]'"#), "{told}");
    let mut gate = home.gate();
    gate.rights.clear();
    for call in ["news", "wait 1", "facts", "mood fine 5", "task add 3d x", "task update mine/1 priority P1", "culture", "test sam/done -- true", "job status x", "land sam/done"] {
        let words: Vec<String> = call.split(' ').map(str::to_owned).collect();
        assert!(gate.answer(&words, &mut "text".as_bytes()).is_err_and(|why| why.contains("has not the right")), "{call}");
    }
}

// danger: secret: the store's notes quote people, so none goes to a computer that is not this fleet's own, nor to a seat without the right.
#[test]
fn hints_go_to_a_computer_of_this_fleet_only_and_one_note_once() {
    let home = Home::new("hints");
    let ask = |gate: &Gate| gate.answer(&["hints".to_owned()], &mut { &b"which model"[..] }).map(|r| String::from_utf8(r.out).unwrap());
    let mut gate = home.gate();
    assert!(ask(&gate).unwrap_err().contains("has not the right"));
    gate.rights.insert("hints".into());
    assert_eq!(ask(&gate).unwrap(), "", "not this fleet's own computer");
    assert!(!home.ran().contains("<resolve>"));
    gate.own = true;
    let said = ask(&gate).unwrap();
    assert!(home.ran().contains("fleet <store> <resolve> <--project> <mine> in <which model>"), "{}", home.ran());
    assert!(said.contains("a-note [1.00]: first\nMOVE b-note: second\n") && said.contains("not an order"), "{said}");
    assert!(!said.contains("retracted") && !said.contains("long"), "taken back, or past the cap");
    assert_eq!(ask(&gate).unwrap(), "", "given a moment ago");
    assert!(!fs::read_to_string(home.0.join("sam.log")).unwrap_or_default().contains("model"));
    // The word that lets a prompt's words leave the other computer: only for its own fleet's computer that has the right.
    let line = base64_encode(b"hints\0ask\0");
    for (own, right, starts) in [(true, true, true), (true, false, false), (false, true, false), (false, false, false)] {
        let mut gate = home.gate();
        gate.own = own;
        if right {
            gate.rights.insert("hints".into());
        }
        let mut out = Vec::new();
        gate.serve(&line, &mut &b"which model"[..], &mut out, &mut Vec::new());
        assert_eq!(out.starts_with(b"ask\n"), starts, "own {own}, right {right}");
        assert!(starts || out.is_empty());
    }
}

// danger: login: a guest stops a job that another guest, or a seat of this computer, started.
#[test]
fn a_guest_stops_only_its_own_job_and_hears_its_end_in_one_line() {
    let home = Home::new("stop");
    let id = |letter: &str| format!("job_{}", letter.repeat(24));
    let (own, pats, ended, house) = (id("a"), id("b"), id("c"), id("d"));
    fs::write(home.0.join("sam.json"), "{}\n").unwrap();
    // As `test` notes them; the last is one that fab answered from another seat's earlier run.
    let note = |seat: &str, jobs: &[&String]| fs::write(home.0.join(format!("{seat}.jobs")), jobs.iter().map(|j| format!("{j} x/y abc\n")).collect::<String>()).unwrap();
    let cancels = || home.ran().lines().filter(|l| l.starts_with("fab <job> <cancel>")).map(str::to_owned).collect::<Vec<_>>();
    note("sam", &[&own, &ended]);
    note("pat", &[&pats]);
    for (whose, job, reused) in [("another guest's of the same project", &pats, false), ("a seat's of this computer", &house, false), ("another guest's, noted here", &pats, true)] {
        if reused {
            note("sam", &[&own, &ended, &pats]);
        }
        let (code, out, err) = home.call(&format!("job stop {job}"), "");
        assert_eq!((code, out.as_str()), (REFUSED, ""), "{whose}");
        assert!(err.contains("is no job this seat started; a seat stops only what it started itself") && err.contains("who runs this fleet"), "{whose}: {err}");
    }
    for call in ["job stop".to_owned(), format!("job stop {own} {pats}"), format!("job stop {own} --reason x"), "job stop --all".to_owned()] {
        assert_eq!(home.call(&call, "").0, REFUSED, "{call}");
    }
    let (code, out, _) = home.call(&format!("job stop {ended}"), "");
    assert!(code == 0 && out.starts_with(&format!("nothing to stop, it has ended: {ended} FAILED")), "{out}");
    assert_eq!(cancels(), Vec::<String>::new(), "no refused call and no ended job reached a cancel");
    let (code, out, err) = home.call(&format!("job stop {own}"), "");
    assert!(code == 0 && out.starts_with(&format!("{own} is being stopped")), "{out}{err}");
    assert_eq!(cancels(), [format!("fab <job> <cancel> <{own}> <--reason> <sam stopped its own job> in <>")]);

    let said = format!("{ended} FAILED (exit 101) in 18 s; 5 tests (2 failed); first red: a::first; its log: job log {ended}; its record: job wait {ended} --full\n");
    assert_eq!(home.call(&format!("job wait {ended}"), ""), (101, said, String::new()));
    for call in ["", " 60"] {
        let (code, out, _) = home.call(&format!("job wait {ended}{call} --full"), "");
        assert!(code == 101 && out.starts_with('{') && out.lines().count() == 2, "{out}");
    }
    assert_eq!(home.call(&format!("job wait {ended} 0"), "").0, REFUSED);
    let help = home.call("help", "").1;
    assert!(help.contains("  job wait JOB [SECS] [--full]\n") && help.contains("  job stop JOB "), "{help}");
}

// danger: login: a guest reads a job of another project, reads a job whose record names no project, or stops another seat's job of its own project.
#[test]
fn a_guest_reads_any_job_of_its_project_refuses_other_projects_and_stops_neither() {
    let home = Home::new("project-job-read");
    let id = |c: &str| format!("job_{}", c.repeat(24));
    let (own_j, same_named, same_canon, other_proj, forbidden_proj, no_proj, unread) =
        (id("0"), id("1"), id("2"), id("3"), id("4"), id("5"), id("6"));
    fs::write(home.0.join("sam.json"), "{}\n").unwrap();
    fs::write(home.0.join("sam.jobs"), format!("{own_j} sam/fix deadbeef\n")).unwrap();
    // Stub fab: mirrors real fabd (job.get enforces --project for canonical prj_ IDs; also tests plain project strings, missing project, and unreadable record).
    let fab_stub = format!(
        r#"#!/bin/sh
BODY="$(cat)"
{{ printf '%s' "$(basename "$0")"; for w in "$@"; do printf ' <%s>' "$w"; done; printf ' in <%s>\n' "$BODY"; }} >> "$HOME/calls"
case "$1 $2 $3" in
  "job get {same_named}") echo '{{"job_id":"{same_named}","project":"mine","state":"SUCCEEDED","terminal":true,"exit_code":0,"serves":{{"seat":"pat"}}}}';;
  "job get {same_canon}")
    case " $* " in
      *" --project mine "*) echo '{{"job_id":"{same_canon}","project":"prj_111122223333444455556666","state":"SUCCEEDED","terminal":true,"exit_code":0,"serves":{{"seat":"pat"}}}}';;
      *) echo 'fab: REFUSED FORBIDDEN' >&2; exit 2;;
    esac;;
  "job get {other_proj}") echo '{{"job_id":"{other_proj}","project":"other","state":"SUCCEEDED","terminal":true,"exit_code":0,"serves":{{"seat":"pat"}}}}';;
  "job get {forbidden_proj}") echo 'fab: REFUSED FORBIDDEN: not in project mine' >&2; exit 2;;
  "job get {no_proj}") echo '{{"job_id":"{no_proj}","state":"SUCCEEDED","terminal":true,"exit_code":0,"serves":{{"seat":"pat"}}}}';;
  "job get {unread}") echo 'not-json' >&2; exit 1;;
  "job state {own_j}"|"job state {same_named}"|"job state {same_canon}") echo SUCCEEDED;;
  "job wait {own_j}") echo '{{"job_id":"{own_j}","state":"SUCCEEDED","terminal":true,"exit_code":0,"created_ms":1000,"finished_ms":4000,"serves":{{"seat":"sam"}}}}';;
  "job wait {same_named}") echo '{{"job_id":"{same_named}","project":"mine","state":"SUCCEEDED","terminal":true,"exit_code":0,"created_ms":1000,"finished_ms":4000,"serves":{{"seat":"pat"}}}}';;
  "job wait {same_canon}") echo '{{"job_id":"{same_canon}","project":"prj_111122223333444455556666","state":"SUCCEEDED","terminal":true,"exit_code":0,"created_ms":1000,"finished_ms":4000,"serves":{{"seat":"pat"}}}}';;
  "log {own_j} -n"|"log {same_named} -n"|"log {same_canon} -n") echo 'all tests green';;
  *) echo "unexpected fab call: $*" >&2; exit 1;;
esac
"#
    );
    fs::write(home.0.join("fab"), fab_stub).unwrap();
    fs::set_permissions(home.0.join("fab"), fs::Permissions::from_mode(0o755)).unwrap();

    // 0. Own job keeps the old fab calls WITHOUT --project (since test() submits by clone repo, not --project).
    assert_eq!(home.call(&format!("job status {own_j}"), "").0, 0);
    assert_eq!(home.call(&format!("job log {own_j}"), "").0, 0);
    assert_eq!(home.call(&format!("job wait {own_j}"), "").0, 0);

    // 1. A job of this guest's project started by another seat (pat) reads via status, wait, and log WITH --project.
    for job in [&same_named, &same_canon] {
        let (c_st, out_st, err_st) = home.call(&format!("job status {job}"), "");
        assert_eq!((c_st, out_st.trim()), (0, "SUCCEEDED"), "{job} status: {err_st}");
        let (c_lg, out_lg, err_lg) = home.call(&format!("job log {job}"), "");
        assert_eq!((c_lg, out_lg.trim()), (0, "all tests green"), "{job} log: {err_lg}");
        let (c_lg2, out_lg2, err_lg2) = home.call(&format!("job log {job} 50"), "");
        assert_eq!((c_lg2, out_lg2.trim()), (0, "all tests green"), "{job} log 50: {err_lg2}");
        let (c_wt, out_wt, err_wt) = home.call(&format!("job wait {job}"), "");
        assert!(c_wt == 0 && out_wt.starts_with(&format!("{job} SUCCEEDED in 3 s")), "{job} wait: rc={c_wt} out={out_wt} err={err_wt}");
    }

    // 2. Jobs of another project, forbidden by fab, missing a project, or unreadable are ALL refused with "is no job of your project".
    for (label, job) in [
        ("other project field", &other_proj),
        ("forbidden by fab", &forbidden_proj),
        ("record names no project", &no_proj),
        ("record does not read", &unread),
    ] {
        for verb in ["status", "log", "wait"] {
            let (code, out, err) = home.call(&format!("job {verb} {job}"), "");
            assert_eq!((code, out.as_str()), (REFUSED, ""), "{label} / {verb}: {err}");
            assert!(err.contains("is no job of your project"), "{label} / {verb}: {err}");
        }
    }

    // 3. Neither a same-project job by another seat NOR an other-project job can be stopped.
    for job in [&same_named, &same_canon, &other_proj, &forbidden_proj, &no_proj] {
        let (code, out, err) = home.call(&format!("job stop {job}"), "");
        assert_eq!((code, out.as_str()), (REFUSED, ""), "stop {job}: {err}");
        assert!(err.contains("is no job this seat started; a seat stops only what it started itself"), "stop {job}: {err}");
    }

    // 4. Own job never passed --project; other-seat same-project jobs always passed --project mine;
    //    caller-supplied --project flag is refused; no refused job ever reached state/log/wait/cancel.
    assert_eq!(home.call(&format!("job status {other_proj} --project other"), "").0, REFUSED);
    let ran = home.ran();
    assert!(ran.lines().any(|l| l == format!("fab <job> <state> <{own_j}> in <>")), "own status without --project: {ran}");
    assert!(ran.lines().any(|l| l == format!("fab <log> <{own_j}> <-n> <200> in <>")), "own log without --project: {ran}");
    assert!(ran.lines().any(|l| l.starts_with(&format!("fab <job> <wait> <{own_j}> <--timeout>")) && !l.contains("<--project>")), "own wait without --project: {ran}");
    for job in [&same_named, &same_canon] {
        assert!(ran.lines().any(|l| l == format!("fab <job> <state> <{job}> <--project> <mine> in <>")), "project status with --project: {ran}");
        assert!(ran.lines().any(|l| l == format!("fab <log> <{job}> <-n> <200> <--project> <mine> in <>")), "project log with --project: {ran}");
        assert!(ran.lines().any(|l| l.starts_with(&format!("fab <job> <wait> <{job}> <--timeout>")) && l.contains("<--project> <mine>")), "project wait with --project: {ran}");
    }
    for bad in [&other_proj, &forbidden_proj, &no_proj, &unread] {
        for verb in ["fab <job> <state>", "fab <log>", "fab <job> <wait>", "fab <job> <cancel>"] {
            assert!(!ran.lines().any(|l| l.starts_with(verb) && l.contains(bad.as_str())), "refused {bad} ran {verb}: {ran}");
        }
    }
    assert!(!ran.contains("<--project> <other>"), "caller project leaked into fab argv: {ran}");
    assert!(!ran.contains("fab <job> <cancel>"), "no stop should reach fab job cancel: {ran}");
}

// danger: login: withdrawing a guest must end an active job wait and clear prior project jobs/clone state before re-join.
#[test]
fn withdrawing_a_guest_ends_job_wait_and_clears_prior_project_state() {
    let home = Home::new("revoke-work");
    let base = home.0.join("sam");
    fs::write(base.with_extension("json"), "{}\n").unwrap();
    fs::write(base.with_extension("jobs"), "job_aaaaaaaaaaaaaaaaaaaaaaaa sam/done deadbeef\n").unwrap();
    fs::create_dir_all(base.with_extension("clone").join(".git")).unwrap();
    fs::write(base.with_extension("seen.json"), "{}\n").unwrap();
    fs::write(base.with_extension("facts.json"), "{}\n").unwrap();
    fs::write(base.with_extension("wait"), "tok\n").unwrap();
    // Simulate revocation (gate json removed) during the first 20s wait slice while the job still runs (exit 124).
    let fab_stub = format!("#!/bin/sh\nrm -f '{}'\nexit 124\n", base.with_extension("json").display());
    fs::write(home.0.join("fab"), fab_stub).unwrap();
    fs::set_permissions(home.0.join("fab"), fs::Permissions::from_mode(0o755)).unwrap();
    let (code, _, err) = home.call("job wait job_aaaaaaaaaaaaaaaaaaaaaaaa 60", "");
    assert_eq!(code, REFUSED, "revoked mid-wait must refuse immediately: {err}");
    assert!(err.contains("not let in"), "{err}");

    // Leave takes every key of the seat along, the agent key too, and another seat's hard link to one is not hurt.
    let global = home.global();
    fs::write(global.join("settings.json"), r#"{"agentmint.key_file": "seat-mcp-key"}"#).unwrap();
    let (mine, other) = (global.join("seats/sam/seat-mcp-key"), global.join("seats/lead/seat-mcp-key"));
    for path in [&mine, &other, &global.join("keys/sam.json")] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    fs::write(&mine, "made-up").unwrap();
    fs::write(global.join("keys/sam.json"), "{}").unwrap();
    fs::hard_link(&mine, &other).unwrap();
    let (mut left, mut owed) = (Vec::new(), Vec::new());
    keys_aside(&global, "sam", &mut left, &mut owed);
    assert!(!mine.exists() && !global.join("keys/sam.json").exists(), "a key stayed: {left:?}");
    assert!(owed.is_empty() && left.len() == 2 && fs::read_to_string(&other).unwrap() == "made-up", "{left:?} {owed:?}");
    // A name that is refused says the accepted form and offers one made from the typed word.
    let why = Ask::read(&["sam", "--project", "p", "--room", "r", "--machine", "Mac (try)"].map(str::to_owned)).err().unwrap_or_default();
    assert!(why.contains("Mac (try)") && why.contains("lowercase letters, digits and -") && why.ends_with("mac-try"), "{why}");

    assert!(clear_seat_state(&base).is_empty());
    for ext in ["jobs", "wait", "seen.json", "facts.json", "clone"] {
        assert!(!base.with_extension(ext).exists(), "state {ext} must be cleared on leave/rejoin");
    }
    assert_eq!(home.call("job status job_aaaaaaaaaaaaaaaaaaaaaaaa", "").0, REFUSED);
}

// danger: login: a guest's bundle lands outside its own names, brings an object git would refuse, or fills the disk.
#[test]
fn a_guests_bundle_reaches_its_own_names_in_the_gates_clone_and_nothing_else() {
    let home = Home::new("push");
    let mut gate = home.gate();
    gate.rights.insert("push".into());
    let git = |dir: &str, words: &[&str], stdin: &[u8]| {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "user.name=a", "-c", "user.email=a@example.com", "-C"]).arg(home.0.join(dir)).args(words).env("GIT_CONFIG_GLOBAL", "/dev/null");
        let done = bounded(&mut cmd, Some(stdin), Duration::from_secs(20)).unwrap();
        assert!(done.ok(), "{words:?}: {}", done.err_text());
        done.out
    };
    let word = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap().trim().to_owned();
    let push = |name: &str, bundle: &[u8]| gate.answer(&["push".to_owned(), name.to_owned()], &mut { bundle }).map(|r| String::from_utf8(r.out).unwrap());
    for dir in ["remote", "far"] {
        fs::create_dir(home.0.join(dir)).unwrap();
    }
    git("remote", &["init", "-q", "-b", "main"], b"");
    git("remote", &["commit", "-q", "--allow-empty", "-m", "one"], b"");
    let trunk = word(git("remote", &["rev-parse", "main"], b""));
    let remote = home.0.join("remote").display().to_string();
    git("", &["init", "-q"], b"");
    git("", &["remote", "add", "origin", &remote], b"");
    git("far", &["clone", "-q", &remote, "."], b"");
    git("far", &["switch", "-q", "-c", "fix"], b"");
    fs::write(home.0.join("far/new"), "new").unwrap();
    git("far", &["add", "new"], b"");
    git("far", &["commit", "-q", "-m", "two\n\nReady: yes"], b"");
    let tip = word(git("far", &["rev-parse", "fix"], b""));
    let bundle = git("far", &["bundle", "create", "-q", "-", "fix", "^origin/main"], b"");

    // Before the whole one: git does not read a pack whose commit it holds already.
    let why = push("fix", &bundle[..bundle.len() - 30]).unwrap_err();
    if why.contains("it takes git 2.46") {
        fleetd_infra::not_run_here!("needs git 2.46 to check a bundle");
        return;
    }
    assert!(why.contains("git did not take it"), "{why}");
    assert!(push("fix", &bundle).unwrap().starts_with(&format!("sam/fix at {tip}")));
    let refs = || word(git("sam.clone", &["for-each-ref", "--format=%(refname) %(objectname)"], b""));
    let stands = format!("refs/heads/sam/fix {tip}\nrefs/remotes/origin/trunk {trunk}");
    assert_eq!(refs(), stands);
    for (name, bytes) in [("main", &bundle[..]), ("fix", b"no bundle"), ("fix", b""), ("../fix", &bundle[..]), ("--all", &bundle[..])] {
        assert!(push(name, bytes).is_err(), "{name}");
    }
    let filtered = [&b"# v3 git bundle\n@object-format=sha1\n@filter=blob:none\n"[..], &bundle[b"# v2 git bundle\n".len()..]].concat();
    assert!(push("fix", &filtered).unwrap_err().contains("filter"));
    let filler = format!("-{tip} x\n").repeat((1 << 20) / 40);
    let hidden = [b"# v3 git bundle\n", format!("{tip} refs/heads/fix\n{filler}@filter=blob:none\n\n").as_bytes()].concat();
    assert!(push("fix", &hidden).unwrap_err().contains("does not end"), "a filter past the part that is read");

    // A tree with an entry .git: a checkout of it would write over a repository's own files.
    let blob = word(git("far", &["hash-object", "-w", "--stdin"], b"[core]\n"));
    let bad = |line: String| word(git("far", &["mktree"], line.as_bytes()));
    let inner = bad(format!("100644 blob {blob}\tconfig\n"));
    let tree = bad(format!("040000 tree {inner}\t.git\n"));
    let commit = word(git("far", &["commit-tree", &tree, "-p", &tip, "-m", "bad"], b""));
    git("far", &["update-ref", "refs/heads/fix", &commit], b"");
    let why = push("fix", &git("far", &["bundle", "create", "-q", "-", "fix", "^origin/main"], b"")).unwrap_err();
    assert!(why.contains("git did not take it") && !why.contains(home.0.to_str().unwrap()), "{why}");
    assert_eq!(refs(), stands, "a refused bundle moved nothing");
    assert!(home.0.join("sam.clone").read_dir().unwrap().count() == 1 && !home.0.join("sam.bundle").exists(), "nothing is checked out or left lying");

    for name in ["fix", "sam/fix"] {
        gate.answer(&["test", name, "--", "true"].map(str::to_owned), &mut { &b""[..] }).unwrap();
        assert!(home.ran().contains(&format!("<--ref> <{tip}>")), "{}", home.ran());
    }
    gate.answer(&["land", "fix"].map(str::to_owned), &mut { &b""[..] }).unwrap();
    assert!(home.ran().contains(&format!("fix at {tip} is ready to go in (its last commit says Ready: yes). It is on no remote: git fetch {} sam/fix", home.0.join("sam.clone").display())), "{}", home.ran());
    assert_eq!(word(git("remote", &["for-each-ref", "--format=%(refname) %(objectname)"], b"")), format!("refs/heads/main {trunk}"));

    // The way back: the project's branches as its remote has them, and nothing else.
    let pull = |words: &str| {
        let words: Vec<String> = format!("pull {words}").split_whitespace().map(str::to_owned).collect();
        gate.answer(&words, &mut { &b""[..] }).map(|mut r| {
            let mut bytes = Vec::new();
            r.bundle.take().unwrap().0.read_to_end(&mut bytes).unwrap();
            bytes
        })
    };
    git("remote", &["branch", "other"], b"");
    git("remote", &["update-ref", "refs/hidden/one", "main"], b"");
    for words in ["", "main", &format!("main {trunk}"), &format!("main {tip}"), &format!("main {}", "0".repeat(40))] {
        fs::write(home.0.join("far/got"), pull(words).unwrap()).unwrap();
        assert_eq!(word(git("far", &["bundle", "list-heads", "got"], b"")), format!("{trunk} refs/remotes/origin/main"), "{words:?}");
    }
    for words in ["fix", "sam/fix", "refs/hidden/one", "hidden/one", "--all", "../x", "main main", "main --all", "main ^other"] {
        assert!(pull(words).is_err(), "{words}");
    }
    assert!(!home.0.join("sam.pull").exists());
    // Nothing git can make small.
    let big: Vec<u8> = (0..384).flat_map(|_| fleetd_infra::crypto::random_bytes::<4096>().unwrap()).collect();
    fs::write(home.0.join("remote/big"), big).unwrap();
    git("remote", &["add", "big"], b"");
    git("remote", &["commit", "-q", "-m", "big"], b"");
    fs::write(home.global().join("settings.json"), json!({push::PUSH_KEY: 1}).to_string()).unwrap();
    let cap_gate = Gate { rights: gate.rights.clone(), pull_cap_mb: Some(1), ..home.gate() };
    let cap_pull_err = cap_gate.answer(&["pull".to_owned(), "main".to_owned()], &mut { &b""[..] }).map(|_| ()).unwrap_err();
    assert!(cap_pull_err.contains("at most 1 MB"));
    assert!(push("fix", &vec![b'x'; (1 << 20) + 1]).unwrap_err().contains("at most 1 MB"));
    for _ in 0..8 {
        drop(push("fix", &vec![b'x'; 1 << 20]));
    }
    assert!(push("fix", &bundle).unwrap_err().contains("in a day"));
    assert!(home.call("push fix", "").2.contains("has not the right"), "push is given by name");
    assert!(home.call("pull", "").2.contains("has not the right"), "and pull with it");
}

#[test]
fn a_guests_push_answer_names_who_sees_the_branch_and_one_command_to_read_it() {
    let home = Home::new("push-see");
    // The gate's clone stands under the fleet home, as it does on a hub: gates_dir is <fleet home>/remote-seat/gates.
    let mut gate = home.gate();
    gate.base = home.0.join(".fleet/remote-seat/gates/sam");
    fs::create_dir_all(gate.base.parent().unwrap()).unwrap();
    gate.rights.insert("push".into());
    let git = |dir: &str, words: &[&str], stdin: &[u8]| {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "user.name=a", "-c", "user.email=a@example.com", "-C"]).arg(home.0.join(dir)).args(words).env("GIT_CONFIG_GLOBAL", "/dev/null");
        let done = bounded(&mut cmd, Some(stdin), Duration::from_secs(20)).unwrap();
        assert!(done.ok(), "{words:?}: {}", done.err_text());
        done.out
    };
    let word = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap().trim().to_owned();
    let push = |name: &str, bundle: &[u8]| gate.answer(&["push".to_owned(), name.to_owned()], &mut { bundle }).map(|r| String::from_utf8(r.out).unwrap());
    for dir in ["remote", "far"] {
        fs::create_dir(home.0.join(dir)).unwrap();
    }
    git("remote", &["init", "-q", "-b", "main"], b"");
    git("remote", &["commit", "-q", "--allow-empty", "-m", "one"], b"");
    let remote = home.0.join("remote").display().to_string();
    git("", &["init", "-q"], b"");
    git("", &["remote", "add", "origin", &remote], b"");
    git("far", &["clone", "-q", &remote, "."], b"");
    git("far", &["switch", "-q", "-c", "fix"], b"");
    fs::write(home.0.join("far/new"), "new").unwrap();
    git("far", &["add", "new"], b"");
    git("far", &["commit", "-q", "-m", "two\n\nReady: yes"], b"");
    let tip = word(git("far", &["rev-parse", "fix"], b""));
    let bundle = git("far", &["bundle", "create", "-q", "-", "fix", "^origin/main"], b"");
    // A git that does not check a bundle's objects answers nothing to test here.
    let said = match push("fix", &bundle) {
        Ok(said) => said,
        Err(why) if why.contains("it takes git 2.46") => {
            fleetd_infra::not_run_here!("needs git 2.46 to check a bundle");
            return;
        }
        Err(why) => panic!("push: {why}"),
    };
    // The first line stands as it was, and the answer holds a second that says who sees the branch.
    assert!(said.starts_with(&format!("sam/fix at {tip}\n")), "{said}");
    assert!(said.contains("Nobody else sees it yet: land it yourself with land fix."), "{said}");
    assert!(said.contains("git fetch $FLEET_HOME/"), "{said}");
    // No host path in the answer: the folder is named from the fleet home on.
    assert!(!said.contains(home.0.to_str().unwrap()), "the answer holds this machine's path: {said}");
    // The fetch it names, run in a second clone with FLEET_HOME set, gives the pushed commit.
    let fetch_home = home.0.join(".fleet");
    let clone = gate.base.with_extension("clone");
    let rest = clone.strip_prefix(&fetch_home).unwrap();
    let fetch = format!("git fetch $FLEET_HOME/{} refs/heads/sam/fix", rest.display());
    assert!(said.contains(&fetch), "the answer does not hold the fetch it names: {said}");
    // A second clone of its own, the folder an agent on the hub would fetch into.
    fs::create_dir(home.0.join("second")).unwrap();
    git("second", &["init", "-q"], b"");
    let mut cmd = Command::new("git");
    cmd.args(["-C"]).arg(home.0.join("second")).args(["fetch", "-q", "--no-tags", "--no-recurse-submodules", clone.to_str().unwrap(), "refs/heads/sam/fix"]).env("GIT_CONFIG_GLOBAL", "/dev/null");
    let done = bounded(&mut cmd, None, Duration::from_secs(20)).unwrap();
    assert!(done.ok(), "fetch: {}", done.err_text());
    let got = word(git("second", &["rev-parse", "FETCH_HEAD"], b""));
    assert_eq!(got, tip, "the named fetch did not give the pushed commit");
}

#[test]
fn a_member_pushes_a_branch_of_a_code_copy_only_of_its_own_project() {
    let home = Home::new("pushcopy");
    let git = |dir: &Path, words: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "user.name=a", "-c", "user.email=a@example.com", "-C"]).arg(dir).args(words).env("GIT_CONFIG_GLOBAL", "/dev/null");
        let done = bounded(&mut cmd, None, Duration::from_secs(20)).unwrap();
        assert!(done.ok(), "{words:?}: {}", done.err_text());
        String::from_utf8_lossy(&done.out).trim().to_owned()
    };
    // The member's project and its remote, and another project beside it, each with one commit on its trunk.
    let remote = home.0.join("remote");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "-b", "main"]);
    fs::write(remote.join("text"), "mine").unwrap();
    git(&remote, &["add", "text"]);
    git(&remote, &["commit", "-q", "-m", "mine"]);
    let other = home.0.join("other");
    fs::create_dir(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    fs::write(other.join("text"), "other").unwrap();
    git(&other, &["add", "text"]);
    git(&other, &["commit", "-q", "-m", "other"]);
    fs::write(other.join("more"), "more").unwrap();
    git(&other, &["add", "more"]);
    git(&other, &["commit", "-q", "-m", "other2"]);
    // The workspace: the member's project's folder, its origin the project's remote, its trunk origin/main.
    let workspace = home.0.join("workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&workspace, &["fetch", "-q", "origin", "+refs/heads/main:refs/remotes/origin/main"]);
    // The member's computer: the seat's home with the door's fleet and the call it hands to, and ~/code with a link
    // to each copy, as the setup leaves them. The call keeps the bundle it is handed and says it took it. The setup
    // writes the door (bin/fleet) before it runs sync, so the door is the fleet's own even where sync finds no tar.
    let here = home.0.clone();
    let seat = home.0.join(".local/share/fleet-seat");
    fs::create_dir_all(seat.join("bin")).unwrap();
    fs::write(seat.join("fleet-call"), "#!/bin/sh\ncat > \"$HOME/push.bundle\"\necho pushed\n").unwrap();
    fs::set_permissions(seat.join("fleet-call"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(home.0.join("setup.sh"), home.gate().setup()).unwrap();
    let setup_script = home.0.join("setup.sh");
    let call = seat.join("fleet-call");
    let (script, call_s, folder_s) = (setup_script.to_str().unwrap().to_owned(), call.to_str().unwrap().to_owned(), workspace.to_str().unwrap().to_owned());
    let mut setup = Command::new("sh");
    setup.args([script, call_s, folder_s]).env("HOME", &here).env("GIT_CONFIG_GLOBAL", "/dev/null").current_dir(&here);
    let done = bounded(&mut setup, None, Duration::from_secs(60)).unwrap();
    assert!(seat.join("bin/fleet").is_file(), "the setup wrote the door: {}", done.err_text());
    fs::set_permissions(seat.join("bin/fleet"), fs::Permissions::from_mode(0o755)).unwrap();
    // A shallow copy of each project, each with a branch of one commit on top, as a member makes them. The copy is
    // shallow on the trunk commit it was made from, and holds that commit as refs/fleet/code.
    let copy = |name: &str, from: &Path| {
        let dir = seat.join("copies").join(name);
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["fetch", "-q", "--depth=1", from.to_str().unwrap(), "+refs/heads/main:refs/heads/main"]);
        let base = git(&dir, &["rev-parse", "main"]);
        fs::write(dir.join(".git/shallow"), format!("{base}\n")).unwrap();
        git(&dir, &["update-ref", "refs/fleet/code", &base]);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "work"]);
        git(&dir, &["update-ref", "refs/heads/fix", "HEAD"]);
        fs::create_dir_all(here.join("code")).unwrap();
        let link = here.join("code").join(name);
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        dir
    };
    let own_copy = copy("mine", &remote);
    let other_copy = copy("other", &other);
    // The door's fleet, run as the member runs it: from inside a copy, or from the workspace.
    let fleet = seat.join("bin/fleet");
    let bundle_path = here.join("push.bundle");
    let door = |cwd: &Path, branch: &str| {
        let mut cmd = Command::new("sh");
        cmd.args([fleet.to_str().unwrap(), "push", branch]).current_dir(cwd)
            .env("HOME", &here).env("GIT_CONFIG_GLOBAL", "/dev/null");
        let done = bounded(&mut cmd, None, Duration::from_secs(30)).unwrap();
        (done.code().unwrap_or(-1), done.out_text(), done.err_text())
    };
    // A branch of the member's own project, made in its copy, goes: the bundle leaves the shallow base out, and the
    // gate's clone takes it with the parent the trunk has.
    let (code, _out, err) = door(&own_copy, "fix");
    assert_eq!(code, 0, "{err}");
    let bundle = fs::read(&bundle_path).unwrap();
    assert!(bundle.starts_with(b"# v2 git bundle") || bundle.starts_with(b"# v3 git bundle"), "the door sent a bundle");
    let heads = git(&here, &["bundle", "list-heads", bundle_path.to_str().unwrap()]);
    let tip = git(&own_copy, &["rev-parse", "fix"]);
    assert!(heads.starts_with(&format!("{tip} refs/heads/fix")), "{heads}");
    // The gate takes it: its clone holds the branch with the parent the trunk has. The gate's cwd is the member's
    // project's folder, whose origin is the project's remote.
    let mut gate = home.gate();
    gate.cwd = workspace.display().to_string();
    gate.rights.insert("push".into());
    let mut stdin = std::io::BufReader::new(fs::File::open(&bundle_path).unwrap());
    let taken = gate.answer(&["push".to_owned(), "fix".to_owned()], &mut stdin).map(|r| String::from_utf8(r.out).unwrap());
    if !matches!(&taken, Err(why) if why.contains("it takes git 2.46")) {
        // As at :528: this machine's git is too old to check a bundle, and the gate takes none here.
        let reply = taken.unwrap();
        let clone = home.0.join("sam.clone");
        let stands = git(&clone, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads/sam/fix"]);
        assert_eq!(stands, format!("refs/heads/sam/fix {tip}"), "{stands}");
        assert!(reply.starts_with(&format!("sam/fix at {tip}")), "{reply}");
    }
    // A branch of another project, made in its copy, is sent nowhere: the door says so and names the way.
    fs::remove_file(&bundle_path).unwrap();
    let (code, out, err) = door(&other_copy, "fix");
    assert_eq!(code, REFUSED, "{out}{err}");
    assert!(err.contains("this branch is of other, not of yours"), "{err}");
    assert!(err.contains("format-patch"), "{err}");
    assert!(!bundle_path.exists(), "nothing was sent");
    git(&remote, &["commit", "-q", "--allow-empty", "-m", "newer"]);
    let ahead_copy = copy("mine-new", &remote);
    let (code, _out, err) = door(&ahead_copy, "fix");
    assert_eq!(code, 0, "{err}");
    let heads = git(&here, &["bundle", "list-heads", bundle_path.to_str().unwrap()]);
    let tip = git(&ahead_copy, &["rev-parse", "fix"]);
    assert!(heads.starts_with(&format!("{tip} refs/heads/fix")), "{heads}");
    // An ordinary push from the workspace folder goes as it always did.
    git(&workspace, &["commit", "-q", "--allow-empty", "-m", "plain"]);
    git(&workspace, &["update-ref", "refs/heads/plain", "HEAD"]);
    let (code, _out, err) = door(&workspace, "plain");
    assert_eq!(code, 0, "{err}");
    let heads = git(&here, &["bundle", "list-heads", bundle_path.to_str().unwrap()]);
    let tip = git(&workspace, &["rev-parse", "plain"]);
    assert!(heads.starts_with(&format!("{tip} refs/heads/plain")), "{heads}");
}

// danger: login: a member's lesson is lost, or written into the store by the member, or it closes a row of another seat.
#[test]
fn a_member_hands_in_a_lesson_to_the_keeper_and_closes_only_its_own_row() {
    let home = Home::new("lesson");
    let lesson = "losetup on this box is a stub of memory: check /proc/partitions before you trust it";
    let (code, _, err) = home.call("lesson", lesson);
    assert_eq!(code, 0, "{err}");
    assert!(home.ran().contains(&format!("fleet <chat> <post> <--dm> <lead> <--stdin> in <@lead [ACT] sam (a member on another computer) hands in one lesson for the fleet's store, in its own words:\n{lesson}\n")), "{}", home.ran());
    assert!(home.ran().contains("fleet store add heuristic \"ID | LESSON | WORDS,THAT,CALL,IT | DOMAIN\" --source"), "{}", home.ran());
    assert!(!home.ran().contains("<store> <add"), "the member writes nothing into the store: {}", home.ran());
    // A holder word layer:members in incidents.board_owners names the keeper before the integrator or the lead.
    fs::write(home.global().join("settings.json"), json!({"incidents.board_owners": ["layer:members=fleet-demokd-expert"]}).to_string()).unwrap();
    let (code, _, err) = home.call("lesson", "a second lesson");
    assert_eq!(code, 0, "{err}");
    assert!(home.ran().contains("fleet <chat> <post> <--dm> <fleet-demokd-expert> <--stdin>"), "{}", home.ran());
    assert_eq!(home.call("lesson", &"x".repeat(LESSON_MAX + 1)).0, REFUSED, "too long");
    assert_eq!(home.call("lesson", "   ").0, REFUSED, "empty");
    let mut gate = home.gate();
    gate.rights.remove("lesson");
    assert!(gate.answer(&["lesson".to_owned()], &mut "x".as_bytes()).is_err_and(|why| why.contains("has not the right")), "a member without the right");
    // The store is the keeper's: a member asking for store miss/add/resolve is told the calls that are there.
    for call in ["store miss q", "store add premise a b", "store resolve --project mine"] {
        let (code, _, err) = home.call(call, "words");
        assert!(code == REFUSED && err.contains("lesson") && err.contains("hints"), "{call}: {err}");
    }
    // Its own row closes with the commit and the criterion; another seat's row, no sha, or a flag is refused.
    assert_eq!(home.call("task close task/5 abc1234 done, criterion met", "").0, 0, "{}", home.ran());
    assert!(home.ran().ends_with("fab <task> <close> <task/5> <abc1234 done, criterion met> in <>\n"), "{}", home.ran());
    assert_eq!(home.call("task close task/600 abc1234 done", "").0, REFUSED, "another seat's row");
    assert_eq!(home.call("task close task/700 abc1234 done, criterion met", "").0, 0, "{}", home.ran());
    assert!(home.ran().ends_with("fab <task> <close> <task/700> <abc1234 done, criterion met> in <>\n"), "{}", home.ran());
    assert_eq!(home.call("task close task/5 nothex done", "").0, REFUSED, "a sha is hex");
    assert_eq!(home.call("task close task/5 abc1234 --repo /x", "").0, REFUSED, "no flag in a reason");
    let (code, _, err) = home.call("task close task/5 met-by chat:aaaa11110001 the room says it", "");
    assert_eq!(code, 0, "{err}");
    assert!(home.ran().ends_with("fab <task> <close> <task/5> <met-by chat:aaaa11110001 the room says it> in <>\n"), "{}", home.ran());
    assert_eq!(home.call("task close task/600 met-by chat:aaaa11110001 not mine", "").0, REFUSED, "another seat's row");
    let (_, _, err) = home.call("task close task/5 nothex done", "");
    assert!(err.contains("met-by chat:ROW"), "{err}");
    // HELP names both calls.
    let (_, help, _) = home.call("help", "");
    assert!(help.contains("  lesson ") && help.contains("task close ID SHA CRITERION"), "{help}");
}

// danger: reached-people: a member that holds the bundle its door just handed out is told its skills are out of step, and
// its keeper is asked to have it fetch them again.
#[test]
fn a_members_bundle_is_judged_by_what_its_door_hands_out_not_by_the_release_that_asks() {
    let home = Home::new("culture");
    let estate = home.0.join("estate");
    let release = |name: &str, rule: &str| {
        let dir = estate.join("releases").join(name);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::create_dir_all(dir.join("guest-culture/rules")).unwrap();
        fs::write(dir.join("bin/fleetd"), "").unwrap();
        fs::write(dir.join("guest-culture/rules/plain.md"), rule).unwrap();
        dir.join("bin/fleetd")
    };
    // The door runs `live`; a front already runs the next release, whose copy differs.
    let (door, front) = (release("old", "one"), release("new", "two"));
    std::os::unix::fs::symlink("releases/old", estate.join("live")).unwrap();
    let global = home.0.join(".fleet/_global");
    let handed = culture::culture_from(&door, &global).unwrap();
    let ours = || culture::culture_from(&front, &global);
    let facts = crate::guest::gate_file(&global, "sam").with_file_name("sam.facts.json");
    fs::create_dir_all(facts.parent().unwrap()).unwrap();
    fs::write(&facts, json!({"v": 1, "culture": handed.0}).to_string()).unwrap();
    let signs = || {
        let told = crate::told::read(&global, "sam", fleetd_infra::time::now_epoch()).unwrap().unwrap();
        told.signs(&ours()).into_iter().map(|s| s.verdict).collect::<Vec<_>>()
    };
    assert_eq!(signs(), ["trusted", "trusted"]);
    fs::write(estate.join("releases/old/guest-culture/rules/plain.md"), "three").unwrap();
    assert_eq!(signs(), ["partial", "partial"]);
}

// danger: reached-people: a member whose program waits keeps yesterday's skills until its own timer, and its keeper is
// asked by hand to have it fetch them.
#[test]
fn a_members_program_runs_its_sync_when_its_facts_call_answers_stale_and_not_otherwise() {
    let home = Home::new("stale");
    let here = home.0.join("here");
    fs::create_dir_all(here.join("work")).unwrap();
    let seat = here.join(".local/share/fleet-seat");
    fs::create_dir_all(&seat).unwrap();
    fs::write(seat.join("fleet-call"), "#!/bin/sh\necho \"$*\" >>\"$HOME/calls\"\ncase $1 in facts) cat >/dev/null; cat \"$HOME/said\";; push|land) cat >/dev/null;; *) exit 1;; esac\n").unwrap();
    fs::write(home.0.join("setup.sh"), home.gate().setup()).unwrap();
    let sh = |args: &[&str]| {
        let mut cmd = Command::new("sh");
        cmd.args(args).env("HOME", &here).env("GIT_CONFIG_GLOBAL", "/dev/null").current_dir(&here);
        let done = bounded(&mut cmd, Some(b"{}"), Duration::from_secs(60)).unwrap();
        (done.code().unwrap_or(-1), done.out_text(), done.err_text())
    };
    let path = |p: PathBuf| p.to_str().unwrap().to_owned();
    // The setup stops at its own first sync, which this stub refuses; the door and the sync are written by then.
    sh(&[&path(home.0.join("setup.sh")), &path(seat.join("fleet-call")), &path(here.join("work"))]);
    let facts = |said: &str| {
        fs::write(here.join("said"), said).unwrap();
        fs::write(here.join("calls"), "").unwrap();
        let (code, out, err) = sh(&[&path(seat.join("bin/fleet")), "facts"]);
        assert_eq!((code, out.as_str()), (0, said), "{err}");
        fs::read_to_string(here.join("calls")).unwrap()
    };
    assert_eq!(facts("told\n"), "facts\n");
    // "fleet land enter" in a branch's folder is that branch pushed and landed, not a branch named enter.
    sh(&["-c", &format!("cd {} && git init -q -b main . && git -c user.name=a -c user.email=a@b commit -q --allow-empty -m x && git switch -qc lane/x", path(here.join("work")))]);
    fs::write(here.join("calls"), "").unwrap();
    sh(&["-c", &format!("cd {} && HOME={} sh {} land enter", path(here.join("work")), path(here.clone()), path(seat.join("bin/fleet")))]);
    let calls = fs::read_to_string(here.join("calls")).unwrap();
    assert!(calls.contains("push lane/x\nland lane/x"), "{calls}");
    // Another checkout with a branch of that name is not the one push sends from: nothing goes.
    fs::write(here.join("calls"), "").unwrap();
    let (code, _, err) = sh(&["-c", &format!("mkdir other && cd other && git init -q -b lane/x . && git -c user.name=a -c user.email=a@b commit -q --allow-empty -m y && HOME={} sh {} land enter", path(here.clone()), path(seat.join("bin/fleet")))]);
    assert!(code == 2 && err.contains("nothing sent") && fs::read_to_string(here.join("calls")).unwrap().is_empty(), "{code}: {err}");
    assert_eq!(facts("told\nstale\n"), "facts\nculture\n");
}

// danger: reached-people: the facts answer never says a member is behind, or says it where nothing of ours may run a sync.
#[test]
fn the_facts_answer_says_stale_only_to_a_waiting_program_of_ours_that_holds_another_bundle() {
    let today = || Ok(("b".repeat(64), 43));
    for (program_waits, own, digest, said) in [(true, true, "a", "told\nstale\n"), (true, true, "b", "told\n"),
        (false, true, "a", "told\n"), (true, false, "a", "told\n")] {
        let home = Home::new(&format!("facts-{program_waits}-{own}-{digest}"));
        let mut gate = home.gate();
        (gate.program_waits, gate.own) = (program_waits, own);
        fs::create_dir_all(gate.base.parent().unwrap()).unwrap();
        let reply = gate.facts(&json!({"culture": digest.repeat(64)}).to_string(), today).map(|r| String::from_utf8(r.out).unwrap());
        assert_eq!(reply.as_deref(), Ok(said), "{program_waits} {own} {digest}");
    }
}

// danger: login: a line from another person's computer files as somebody else, runs as a command or an option, links the
// owner to a host of its choice, or fills his page without end.
#[test]
fn a_members_wish_is_one_plain_line_on_the_owners_page_three_a_day() {
    let home = Home::new("wish");
    let gate = crate::guest::gate_file(&home.global(), "sam");
    fs::create_dir_all(gate.parent().unwrap()).unwrap();
    fs::write(&gate, json!({"run": {"node": "kestrel"}}).to_string()).unwrap();
    let wish = |words: &str, rights: &str| {
        let mut gate = home.gate();
        gate.rights = rights.split(',').map(str::to_owned).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = gate.serve(&base64_encode(b"wish\0"), &mut words.as_bytes(), &mut out, &mut err);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    };
    let (code, _, err) = wish("a line", "news,tasks");
    assert!(code == REFUSED && err.contains("has not the right \"wish\""), "{err}");
    let long = "x".repeat(201);
    for line in ["two\nlines", "bell \u{7}", "turned \u{202e}", "--due", &long, "see https://example.com/x", "http://kestrel.example.com",
        "http://kestrel@example.com/", "http://kestrel)@example.com", "HTTPS://example.com", "http://kestrel./x", "http://kestrel:80!/x",
        "http://kestrel).evil.com/x"] {
        let (code, out, err) = wish(line, "wish");
        assert_eq!((code, out.as_str()), (REFUSED, ""), "{line:?}: {err}");
    }
    assert_eq!(home.ran(), "", "a refused wish runs nothing");
    let line = "$(id); look at https://kestrel:8080/page.";
    let (code, out, err) = wish(line, "wish");
    assert_eq!((code, out.as_str(), err.as_str()), (0, "on the owner's page as ask abc123; 2 more today\n", ""), "none of fleet's other words leave");
    assert_eq!(home.ran(), format!("fleet <asks> <add> <{line}> <--needs> <your own look> <--do> <look at it> <--where> <another computer> <--takes> <a minute> <--if-not> <nothing happens> <--source> <sam> in <>\n"));
    assert_eq!((wish("it ends a sentence: http://kestrel.", "wish").0, wish("three", "wish").0), (0, 0));
    let (code, _, err) = wish("four", "wish");
    assert!(code == REFUSED && err.contains("you may ask again at 2") && err.trim_end().ends_with('Z'), "{err}");
    assert_eq!(home.ran().lines().count(), 3);
    // The seat given to another member starts with no count; a count that does not read says nothing of this computer.
    assert_eq!(clear_seat_state(&home.gate().base), Vec::<String>::new());
    assert_eq!(wish("a new member's first", "wish").0, 0);
    let count = home.gate().base.with_extension("wishes");
    fs::remove_file(&count).unwrap();
    fs::create_dir(&count).unwrap();
    let (code, _, err) = wish("unread", "wish");
    assert_eq!((code, err.as_str()), (REFUSED, "guest: REFUSED: your count of today's wishes is not readable; ask who runs this fleet\n"));
    assert!(fs::read_to_string(home.0.join("sam.log")).unwrap().contains("sam.wishes did not read"));
}

// danger: secret: a project's code goes to a computer that is not this fleet's own, or a project no setting names goes to any.
#[test]
fn the_code_of_another_project_goes_to_a_computer_of_this_fleet_only() {
    let home = Home::new("code");
    let git = |dir: &str, words: &[&str]| {
        let done = Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@example.com", "-C"]).arg(home.0.join(dir)).args(words)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(done.status.success(), "{words:?}: {}", String::from_utf8_lossy(&done.stderr));
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    };
    for dir in ["remote", "other", "third"] {
        fs::create_dir(home.0.join(dir)).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
        fs::write(home.0.join(dir).join("text"), dir).unwrap();
        git(dir, &["add", "text"]);
        git(dir, &["commit", "-q", "-m", dir]);
    }
    let checkout = |dir: &str, remote: &str| {
        git(dir, &["init", "-q"]);
        git(dir, &["remote", "add", "origin", home.0.join(remote).to_str().unwrap()]);
    };
    checkout("", "remote");
    let project = |name: &str| {
        let dir = format!("here/{name}");
        fs::create_dir_all(home.0.join(&dir)).unwrap();
        checkout(&dir, name);
        json!({"name": name, "path": home.0.join(&dir)})
    };
    let mut projects = json!({"projects": {"other": project("other"), "third": project("third")}});
    projects["projects"]["other"]["name"] = json!("another-name");
    fs::write(home.global().join("registry.json"), projects.to_string()).unwrap();
    fs::write(home.global().join("settings.json"), json!({"seats.far_code_projects": ["own", "other=big/old", "none"]}).to_string()).unwrap();

    let call = |own: bool, push: bool, words: &[&str]| {
        let mut gate = Gate { own, ..home.gate() };
        if push {
            gate.rights.insert("push".into());
        }
        gate.answer(&words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>(), &mut { &b""[..] }).map(|mut said| {
            let mut out = std::mem::take(&mut said.out);
            if let Some((mut file, _held)) = said.bundle.take() {
                file.read_to_end(&mut out).unwrap();
            }
            out
        })
    };
    let refused = |own: bool, push: bool, words: &[&str]| call(own, push, words).map(|out| out.len()).unwrap_err();
    assert_eq!(refused(false, true, &["pull", "other"]), refused(false, true, &["pull", "gone"]).replace("gone", "other"), "it is a branch's name there, and says no more");
    assert_eq!(refused(false, true, &["code"]), "no such call; ask for help");
    assert!(!home.0.join(".fleet/remote-seat/code").exists(), "and nothing was fetched for it");
    assert!(refused(true, false, &["pull", "other"]).contains("has not the right"));
    assert_eq!(refused(true, true, &["pull", "third"]), refused(true, true, &["pull", "gone"]).replace("gone", "third"), "no setting names it");

    assert_eq!(call(true, true, &["code"]).unwrap(), b"mine\nother big/old\n");
    let tip = git("other", &["rev-parse", "main"]);
    fs::write(home.0.join("got"), call(true, true, &["pull", "other"]).unwrap()).unwrap();
    assert_eq!(git("", &["bundle", "list-heads", "got"]), format!("{tip} refs/remotes/origin/main"));
    assert_eq!(call(true, true, &["pull", "other", &tip]).unwrap(), b"", "nothing moved");
    // Never use yesterday's origin if Git cannot set today's in the shared clone.
    fs::write(home.0.join(".fleet/remote-seat/code/other.clone/.git/config.lock"), b"").unwrap();
    assert!(refused(true, true, &["pull", "other"]).contains("origin"));
}

// danger: login: a key on another person's computer puts a branch on the trunk, or a seat one that is not its own, or what this
// computer runs of the change before anybody has read it.
#[test]
fn a_branch_lands_by_itself_only_from_a_computer_of_ours_and_only_the_seats_own() {
    let home = Home::new("enter");
    let git = |dir: &str, words: &[&str]| {
        let done = Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@example.com", "-C"]).arg(home.0.join(dir)).args(words)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(done.status.success(), "{words:?}: {}", String::from_utf8_lossy(&done.stderr));
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    };
    fs::create_dir(home.0.join("remote")).unwrap();
    git("remote", &["init", "-q", "-b", "main"]);
    let commit = |branch: &str, path: &str, text: &str| {
        let at = home.0.join("remote").join(path);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(at, text).unwrap();
        git("remote", &["add", path]);
        git("remote", &["commit", "-q", "-m", &format!("{branch}\n\nReady: yes")]);
        git("remote", &["rev-parse", "HEAD"])
    };
    commit("main", "a", "one");
    git("", &["init", "-q"]);
    git("", &["remote", "add", "origin", home.0.join("remote").to_str().unwrap()]);
    git("", &["config", "fab.trunkRef", "refs/heads/main"]);
    fs::write(home.0.join("sam.json"), "{}").unwrap();
    let rows = |row: Value| fs::write(home.global().join("settings.json"), json!({"land.next.projects": [format!("mine={row}")]}).to_string()).unwrap();
    rows(json!({"parts": ["sh", "door/run"], "dangers": {"guard": ["door/**"]}}));
    let land = |own: bool, name: &str| {
        let gate = Gate { own, land_by: "enter".into(), ..home.gate() };
        gate.answer(&["land", name].map(str::to_owned), &mut { &b""[..] }).map(|said| (said.code, format!("{}{}", String::from_utf8(said.out).unwrap(), said.err)))
    };
    let pushed = |tip: &str| {
        home.gate().clone_of().map(drop).unwrap();
        git("sam.clone", &["fetch", "-q", home.0.join("remote").to_str().unwrap(), &format!("+{tip}:refs/heads/sam/lane/fix")]);
    };
    let lands = || home.ran().matches("fleet <land> <enter>").count();
    git("remote", &["switch", "-q", "-c", "lane/fix"]);
    let first = commit("fix", "b", "two");
    pushed(&first);

    let why = land(false, "lane/fix").unwrap_err();
    assert!(why.contains("only from a computer of this fleet's own"), "{why}");
    // On the project's remote, where the lead may be asked for it, and not pushed by this seat.
    for name in ["pat/lane/fix", "lane/other", "sam/lane/other"] {
        git("remote", &["branch", "-f", name]);
        let why = land(true, name).unwrap_err();
        assert!(why.contains("this seat pushed no branch"), "{name}: {why}");
        assert!(why.contains("or run fleet land enter in that lane's folder"), "{name}: {why}");
    }
    assert!(land(true, "--no-verify").is_err() && land(true, "main").is_err());
    assert_eq!(home.ran(), "", "a refused call runs nothing");

    // The door's own words and next step come back; asked again while it has no answer, and the room is this seat's by its name.
    fs::write(home.0.join("door"), format!("3 no answer yet: it is checked\n1 not landed: {}-wt/sam.fix breaks b. Next: cure b\n0 landed as 1234567\n", home.0.display())).unwrap();
    let (code, said) = land(true, "lane/fix").unwrap();
    assert!(code == 1 && said.contains("not landed: sam.fix breaks b. Next: cure b") && said.contains("then push lane/fix and land lane/fix"), "{code}: {said}");
    let room = format!("{}-wt/sam.fix", home.0.display());
    let asked = format!("fleet <land> <enter> <{first}> <--repo> <{room}> in <>\n");
    assert_eq!(home.ran().matches(&asked).count(), 2, "{}", home.ran());
    assert!(home.ran().contains(&format!("fab <work> <claim> <sam.fix> <--because> <its seat lands it through its gate> <--at> <{first}> in <>\n")), "{}", home.ran());

    // The cure goes from the same room, and what landed says its commit.
    let second = commit("fix", "b", "three");
    pushed(&second);
    // A retry must not replace a local edit in the room left by the refusal.
    let b = format!("{room}/b");
    let prior = fs::read(&b).unwrap();
    let before = lands();
    fs::write(&b, "local note").unwrap();
    let retry = land(true, "lane/fix");
    assert_eq!((fs::read_to_string(&b).unwrap().as_str(), retry.is_err(), lands()), ("local note", true, before), "{retry:?}");
    fs::write(&b, prior).unwrap();

    let (code, said) = land(true, "lane/fix").unwrap();
    assert!(code == 0 && said.contains("landed as 1234567"), "{code}: {said}");
    assert_eq!(git("", &["-C", &room, "rev-parse", "HEAD"]), second);
    assert!(home.ran().ends_with("fab <work> <release> <sam.fix> in <>\n") && lands() == 3, "{}", home.ran());

    // What this computer would run, unread, is the lead's to take in; so is all of a project that does not say what that is.
    let third = commit("fix", "door/run", "id");
    pushed(&third);
    assert_eq!(land(true, "lane/fix").unwrap().0, 0);
    assert!(home.ran().contains(&format!("in <@lead [ACT] lane/fix at {third} is ready to go in")) && home.ran().contains("It changes door/run"), "{}", home.ran());
    pushed(&second);
    rows(json!({"parts": ["sh", "door/run"]}));
    assert_eq!(land(true, "lane/fix").unwrap().0, 0);
    fs::write(home.global().join("settings.json"), "{}").unwrap();
    assert_eq!(land(true, "lane/fix").unwrap().0, 0);
    assert_eq!(lands(), 3, "{}", home.ran());
    drop(fs::remove_dir_all(format!("{}-wt", home.0.display())));
}

// danger: login: a reading of a landing is signed with a name or family out of the call, for another project, or by a key on another
// person's computer, or the call opens another word of the landing door.
#[test]
fn a_member_on_a_computer_of_ours_signs_a_reading_as_itself_and_nothing_else_of_the_door() {
    let home = Home::new("read");
    let git = |dir: &str, words: &[&str]| {
        let done = Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@example.com", "-C"]).arg(home.0.join(dir)).args(words)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(done.status.success(), "{words:?}: {}", String::from_utf8_lossy(&done.stderr));
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    };
    fs::create_dir(home.0.join("other")).unwrap();
    for (dir, what) in [("", "ours"), ("other", "theirs")] {
        git(dir, &["init", "-q"]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", what]);
    }
    let (tip, theirs) = (git("", &["rev-parse", "HEAD"]), git("other", &["rev-parse", "HEAD"]));
    let call = |own: bool, words: &[&str]| {
        let gate = Gate { own, ..home.gate() };
        let said = gate.answer(&words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>(), &mut { &b""[..] });
        said.map(|said| (said.code, format!("{}{}", String::from_utf8(said.out).unwrap(), said.err)))
    };

    assert_eq!(call(false, &["land", "read", &tip, "whole"]).unwrap_err(), "no such call; ask for help");
    assert!(!call(false, &["help"]).unwrap().1.contains("land read") && call(true, &["help"]).unwrap().1.contains("land read SHA"));
    // The door signs with the seat of the key and the family of its record, so a word that names another is refused, not dropped:
    // a caller who means it hears that it does not count.
    for words in [&["--name", "pat"][..], &["fine", "--family", "claude"], &["--key-file", "x"], &["--repo", "other"], &["--area", "."], &["--hand"],
        &["--no", "--hand", "pat", "bad"], &["--no", "--not-live", "bad"], &["fine", "--no"], &["-x"]] {
        let why = call(true, &[&["land", "read", &tip], words].concat()).unwrap_err();
        assert!(why.contains("this seat's own name and family"), "{words:?}: {why}");
    }
    for sha in [theirs.as_str(), &tip[..12], "HEAD", "--no", ""] {
        assert!(call(true, &["land", "read", sha, "whole"]).is_err(), "{sha}");
    }
    for word in ["enter", "undo", "unread", "yes", "giveup"] {
        assert_eq!(call(true, &["land", word, &tip, "whole"]).unwrap_err(), "no such call; ask for help", "{word}");
    }
    assert!(call(true, &["land", "where", &tip]).unwrap_err().contains("fleet land enter"), "{}", home.ran());
    assert!(!home.ran().contains("<land>"), "a refused call asks the door nothing: {}", home.ran());

    fs::write(home.0.join("door"), "0 sam has read it: recorded\n0 held\n1 no: it is of pat (qwen) and sam is qwen. Next: a seat of another family reads it\n").unwrap();
    assert_eq!(call(true, &["land", "read", &tip, "a.rs:3", "it holds"]).unwrap(), (0, "sam has read it: recorded\n".into()));
    assert_eq!(call(true, &["land", "read", &tip, "--no", "it", "loses a row"]).unwrap().0, 0);
    // His own family is refused by the door, and in its words.
    let (code, said) = call(true, &["land", "read", &tip, "whole"]).unwrap();
    assert!(code == 1 && said.contains("a seat of another family reads it"), "{code}: {said}");
    let asked = |words: &str| format!("fleet <land> <read> <{tip}> {words} in <>\n");
    let ran: String = home.ran().split_inclusive('\n').filter(|l| l.starts_with("fleet <land>")).collect();
    assert_eq!(ran, [asked("<a.rs:3 it holds>"), asked("<--no> <it loses a row>"), asked("<whole>")].concat());
}

// danger: login: hand-edited seats.guest_rights carrying money, login, secret, public push or unknown tokens must never enter Gate.rights.
#[test]
fn guest_rights_reader_drops_forbidden_and_unknown_rights() {
    let home = Home::new("rights-filter");
    let global = home.global();
    fs::write(
        global.join("settings.json"),
        json!({RIGHTS_KEY: ["sam=news,money,login,public_push,identity.add,tool_secrets.grant,job.unsandboxed,bogus,-tasks,tests"]}).to_string(),
    )
    .unwrap();
    let got: Vec<String> = member::rights(&global, "sam").into_iter().collect();
    assert_eq!(got, vec!["news".to_owned(), "tests".to_owned()]);
}

#[test]
fn a_guest_reads_and_comments_on_a_row_it_owns_in_another_project_and_nothing_else() {
    let home = Home::new("cross-owned");
    let gate = Gate { seat: "guest-qwen".into(), project: "guest-proj".into(), ..home.gate() };
    let call = |words: &str, stdin: &str| {
        let raw = base64_encode(format!("{}\0", words.replace(' ', "\0")).as_bytes());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = gate.serve(&raw, &mut stdin.as_bytes(), &mut out, &mut err);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    };
    fs::write(home.0.join("owner-17382"), "guest-qwen").unwrap();

    // (a) Owned row in another project (other-proj): show, show --comments, and comment are ALLOWED.
    let (code, _, err) = call("task show task/27382", "");
    assert_eq!(code, 0, "owned cross-project show must succeed: {err}");
    assert!(home.ran().ends_with("fab <task> <show> <task/27382> in <>\n"), "{}", home.ran());

    let (code, _, err) = call("task show task/27382 --comments", "");
    assert_eq!(code, 0, "owned cross-project show --comments must succeed: {err}");
    assert!(home.ran().ends_with("fab <task> <show> <task/27382> <--comments> in <>\n"), "{}", home.ran());

    let (code, _, err) = call("task comment task/27382", "picked up on remote box");
    assert_eq!(code, 0, "owned cross-project comment must succeed: {err}");
    assert!(home.ran().ends_with("fab <task> <comment> <task/27382> <picked up on remote box> in <>\n"), "{}", home.ran());

    // (b) Rows of other-proj owned by someone else or unowned stay REFUSED for show, comment, close, criterion and ack.
    home.rows("mine-room", &[json!({"id": "dddd11110001", "from": "lead", "to": ["guest-qwen"], "text": "check it"})]);
    let before = home.ran().len();
    for task in ["task/27383", "task/27384"] {
        for verb in [
            format!("task show {task}"),
            format!("task comment {task}"),
            format!("task close {task} abc1234 done"),
            format!("task update {task} criterion"),
            format!("chat ack dddd11110001 task {task}"),
            format!("chat ack dddd11110001 done --task {task}"),
        ] {
            let (code, _, err) = call(&verb, "nope");
            assert_eq!(code, REFUSED, "{verb} {task}: {err}");
            assert!(err.contains(&format!("{task} is not a task of guest-proj")), "{verb} {task}: {err}");
        }
        let (code, _, err) = call(&format!("task show {task} --comments"), "");
        assert_eq!(code, REFUSED, "show --comments {task}: {err}");
    }
    assert!(
        home.ran()[before..].lines().all(|l| l.starts_with("fab <task> <show>") && l.ends_with("<--json> in <>")),
        "refused calls must run only the json probe: {}",
        &home.ran()[before..]
    );

    let (code, _, err) = call("task close task/27382 abc1234 done", "reason");
    assert_eq!(code, 0, "owned cross-project close must succeed: {err}");
    assert!(home.ran().contains("fab <task> <close> <task/27382> <abc1234 done> in <>"), "close ran: {}", home.ran());
    let (code, _, err) = call("chat ack dddd11110001 task task/27382", "");
    assert_eq!(code, 0, "owned cross-project ack must succeed: {err}");
    assert!(home.ran().contains("fleet <chat> <ack> <dddd11110001> <done> <--task> <task/27382> in <>"), "ack ran: {}", home.ran());
    let (code, _, err) = call("chat ack dddd11110001 done --task task/27382", "");
    assert_eq!(code, 0, "the same form read the other way must succeed: {err}");
    assert!(home.ran().contains("fleet <chat> <ack> <dddd11110001> <done> <--task> <task/27382> in <>"), "ack ran: {}", home.ran());
    let (code, _, err) = call("task update task/27382 criterion", "what done is");
    assert_eq!(code, 0, "owned cross-project criterion update must succeed: {err}");
    assert!(home.ran().contains("fab <task> <update> <task/27382> <--criterion> <what done is> <--because> <the seat that does it says what done is> in <>"), "criterion ran: {}", home.ran());
    for denied in [
        "task update task/27382 priority P1",
        "task update task/27382 due 3d",
        "task claim task/27382",
        "task show task/27382 --json",
    ] {
        let (code, _, err) = call(denied, "reason");
        assert_eq!(code, REFUSED, "{denied} must stay refused: {err}");
    }

    // (d) Owner changes away from guest-qwen -> next show, comment, close, criterion and ack are IMMEDIATELY REFUSED.
    for next_owner in ["seat-other", "unowned", ""] {
        fs::write(home.0.join("owner-17382"), next_owner).unwrap();
        for verb in [
            "task show task/27382",
            "task show task/27382 --comments",
            "task comment task/27382",
            "task close task/27382 abc1234 done",
            "task update task/27382 criterion",
            "chat ack dddd11110001 task task/27382",
            "chat ack dddd11110001 done --task task/27382",
        ] {
            let (code, _, err) = call(verb, "too late");
            assert_eq!(code, REFUSED, "after owner={next_owner:?}, {verb} must be refused: {err}");
            assert!(err.contains("task/27382 is not a task of guest-proj"), "{verb}: {err}");
        }
    }

    // (e) Shared predicate `row_belongs_to` matches case-insensitively and across rename lineage, never blank/unowned/-.
    let row = |owner: Value| json!({"id": "task/1", "owner": owner}).as_object().cloned().unwrap();
    assert!(crate::record::row_belongs_to(&home.global(), &row(json!("Guest-Qwen")), "guest-qwen"));
    assert!(!crate::record::row_belongs_to(&home.global(), &row(json!("seat-other")), "guest-qwen"));
    for blank in ["", "   ", "unowned", "UNOWNED", "-"] {
        assert!(!crate::record::row_belongs_to(&home.global(), &row(json!(blank)), blank), "blank={blank:?}");
        assert!(!crate::record::row_belongs_to(&home.global(), &row(json!(blank)), "guest-qwen"), "owner={blank:?}");
        assert!(!crate::record::row_belongs_to(&home.global(), &row(json!("guest-qwen")), blank), "asker={blank:?}");
    }
    assert!(!crate::record::row_belongs_to(&home.global(), &row(Value::Null), "guest-qwen"));
    fs::create_dir_all(home.global().join(".state")).unwrap();
    fs::write(
        home.global().join(".state/actors.json"),
        json!({
            "by_name": {"old-guest-qwen": "act_1", "guest-qwen": "act_1"},
            "actors": {"act_1": {"canonical_name": "guest-qwen"}}
        }).to_string(),
    )
    .unwrap();
    assert!(crate::record::row_belongs_to(&home.global(), &row(json!("old-guest-qwen")), "guest-qwen"));
    assert!(!crate::record::row_belongs_to(&home.global(), &row(json!("unrelated-seat")), "guest-qwen"));
}

#[test]
fn a_long_task_text_goes_whole_into_the_first_comment_and_a_refused_task_says_why() {
    let home = Home::new("long-task");
    let long = "word ".repeat(206);
    let (code, _, err) = home.call("task add 3d A long task", &long);
    assert_eq!(code, 0, "{err}");
    let ran = home.ran();
    assert!(ran.contains(&format!("fab <task> <comment> <task/77> <{}>", long.trim())), "{ran}");
    let act = ran.split("<--act> <").nth(1).and_then(|rest| rest.split('>').next()).unwrap();
    assert_eq!((act.chars().count(), act.ends_with("first comment)")), (600, true), "{act}");

    let (code, _, err) = home.call("task add 3d A short task", "short");
    assert_eq!((code, home.ran().matches("<comment>").count()), (0, 1), "a short text needs no comment: {err}");
    let (code, _, err) = home.call("task add 3d Too short", "x");
    assert!(code == 1 && err.contains("in more than one word"), "the book's own reason stands: {err}");
}

#[test]
fn the_task_books_words_stand_for_task_update_and_a_far_due_carries_its_waits_for() {
    let home = Home::new("update-words");

    // (a) A due on a row of this project that another seat owns: the book's reason stands in the answer.
    let (code, _, err) = home.call("task update task/6 due 3d", "the owner by voice");
    assert_eq!(code, 2, "another seat's clock must not move: {err}");
    assert!(err.contains("only the row owner (other), project lead or integrator may move its clock"), "{err}");
    assert!(err.contains("fab task comment task/6 WHY"), "{err}");
    assert!(!err.contains("the call failed; ask for help"), "{err}");

    // (b) A due 4 days out on this seat's own row with --waits-for: the form is taken, and the hub gets
    //     --waits-for beside --due and --because.
    let (code, _, err) = home.call("task update mine/600 due 4d --waits-for a pair of hands", "moved to 01-04: it waits for a pair of hands");
    assert_eq!(code, 0, "the far due with its wait must be taken: {err}");
    assert!(
        home.ran().contains("fab <task> <update> <mine/600> <--due> <4d> <--waits-for> <a pair of hands> <--because> <moved to 01-04: it waits for a pair of hands> in <>"),
        "waits-for ran: {}",
        home.ran()
    );

    // (c) --waits-for stays a text: an empty one, or one starting with -, is refused at the door.
    let (code, _, err) = home.call("task update mine/600 due 4d --waits-for", "why");
    assert_eq!(code, REFUSED, "a waits-for with no text is no such call: {err}");
    let (code, _, err) = home.call("task update mine/600 due 4d --waits-for --due", "why");
    assert_eq!(code, REFUSED, "a waits-for that starts with - is refused: {err}");
    assert!(!err.contains("the call failed; ask for help"), "{err}");

    // (d) A row of another project: refused in the gate's own words, as today, and no word of it comes through.
    let (code, _, err) = home.call("task update task/7 due 3d --waits-for a pair of hands", "why");
    assert_eq!(code, REFUSED, "a row of another project must be refused: {err}");
    assert!(err.contains("task/7 is not a task of mine"), "{err}");
}
