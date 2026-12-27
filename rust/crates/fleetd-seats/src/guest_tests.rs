use super::*;
use fleetd_infra::crypto::base64_encode;

/// Notes its words and its stdin, and answers a task's record as the task book does.
const STUB: &str = r#"#!/bin/sh
{ printf '%s' "$(basename "$0")"; for w in "$@"; do printf ' <%s>' "$w"; done; printf ' in <%s>\n' "$(cat)"; } >> "$HOME/calls"
case "$1 $2 $3" in
  "task show mine/1") echo '{"id":"mine/1","project":"mine"}';;
  "task show task/7") echo '{"id":"task/7","project":"other"}';;
  "task show task/8") echo '{"id":"task/8","project":"mine","about":"other"}';;
  "task show task/9") echo '{"id":"task/9","project":"other","about":"mine"}';;
  "task show task/5") echo '{"id":"task/5","project":"mine","owner":"sam"}';;
  "task show task/6") echo '{"id":"task/6","project":"mine","owner":"other"}';;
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

    fn gate(&self) -> Gate {
        let word = |s: &str| s.to_owned();
        Gate { seat: word("sam"), project: word("mine"), room: word("mine-room"), cwd: self.0.display().to_string(), chat: self.0.join("chat"),
            base: self.0.join("sam"), bin: self.0.clone(), global: self.0.clone(), rights: ["news", "tasks", "culture", "land", "tests", "lesson"].map(word).into(), behind: Vec::new(), lead: Some(word("lead")), land_by: word("ask"), program_waits: false, tests_reach_out: false, own: false,
            env: vec![("HOME", self.0.display().to_string()), ("PATH", word("/usr/bin:/bin"))] }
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
    assert_eq!(home.call("task claim task/9", "").0, 0, "filed under its about");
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

/// reached: a member was told a call the door refuses, and its answer stood without closing the ask.
#[test]
fn the_inbox_names_only_calls_the_door_knows() {
    let said = calls_of_the_door("  UNREAD  bbbb1111 [`fleet chat read --id bbbb11110003 --full` prints it whole]\n   next: answer it: fleet chat dm lead 'your answer'\n   next: fleet chat ack bbbb11110003 done\n  see: fleet chat pending\n");
    assert_eq!(said, "  UNREAD  bbbb1111 [`fleet chat show bbbb11110003` prints it whole]\n   next: answer it: fleet chat reply bbbb11110003, with the text on stdin\n   next: fleet chat ack bbbb11110003\n");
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
        "job status job_0123456789abcdef01234567", "job log --all", "job cancel job_0123456789abcdef01234567", "job list"] {
        assert_eq!(home.call(call, "").0, REFUSED, "{call}");
    }
    assert_eq!(home.ran(), "", "no call above ran a program of the fleet");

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
    let identity = home.0.join(".fab/mine/settings.json");
    fs::create_dir_all(identity.parent().unwrap()).unwrap();
    fs::write(&identity, json!({"identity_guard.allowed_identities": ["B <b@example.com>"]}).to_string()).unwrap();
    git("remote", &["switch", "-q", "-c", "sam/other"]);
    git("remote", &["commit", "-q", "--allow-empty", "-m", "five\n\nReady: yes"]);
    let (code, _, err) = home.call("land sam/other", "");
    assert_eq!(code, REFUSED, "an author the project does not declare is refused");
    assert!(err.contains("git config user.name B") && err.contains("git config user.email b@example.com"), "{err}");
    // a project that declares no identity says nothing and refuses nothing.
    fs::remove_file(&identity).unwrap();
    assert_eq!(home.call("land sam/other", "").0, 0, "a project that declares none refuses nothing");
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
    // danger: stuck: a member that goes on through its Stop hook or through wait has no other event to be asked at.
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

    fs::write(home.0.join("settings.json"), json!({RIGHTS_KEY: ["sam=culture,-tasks", "samuel=tests"]}).to_string()).unwrap();
    assert_eq!(member::rights(&home.0, "sam").into_iter().collect::<Vec<_>>(), ["culture"]);
    let usual = member::rights(&home.0, "pat");
    assert!(!usual.contains("tests") && !usual.contains("push"), "both are given by name");
    assert_eq!((member::behind(&home.0, "sam"), member::behind(&home.0, "pat").len()), (vec!["news", "land", "lesson"], 0));
    let old = Gate { rights: member::rights(&home.0, "sam"), behind: member::behind(&home.0, "sam"), ..home.gate() };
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
        return; // This machine's git is too old to check a bundle, and the gate takes none here.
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
    fs::write(home.0.join("settings.json"), json!({push::PUSH_KEY: 1, pull::PULL_KEY: 1}).to_string()).unwrap();
    assert!(pull("main").unwrap_err().contains("at most 1 MB"));
    assert!(push("fix", &vec![b'x'; (1 << 20) + 1]).unwrap_err().contains("at most 1 MB"));
    for _ in 0..8 {
        drop(push("fix", &vec![b'x'; 1 << 20]));
    }
    assert!(push("fix", &bundle).unwrap_err().contains("in a day"));
    assert!(home.call("push fix", "").2.contains("has not the right"), "push is given by name");
    assert!(home.call("pull", "").2.contains("has not the right"), "and pull with it");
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
    fs::write(home.0.join("settings.json"), json!({"incidents.board_owners": ["layer:members=fleet-demorc-expert"]}).to_string()).unwrap();
    let (code, _, err) = home.call("lesson", "a second lesson");
    assert_eq!(code, 0, "{err}");
    assert!(home.ran().contains("fleet <chat> <post> <--dm> <fleet-demorc-expert> <--stdin>"), "{}", home.ran());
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
    assert_eq!(home.call("task close task/6 abc1234 done", "").0, REFUSED, "another seat's row");
    assert_eq!(home.call("task close task/5 nothex done", "").0, REFUSED, "a sha is hex");
    assert_eq!(home.call("task close task/5 abc1234 --repo /x", "").0, REFUSED, "no flag in a reason");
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

// danger: login: a line from another person's computer files as somebody else, runs as a command or an option, links the
// owner to a host of its choice, or fills his page without end.
#[test]
fn a_members_wish_is_one_plain_line_on_the_owners_page_three_a_day() {
    let home = Home::new("wish");
    let gate = crate::guest::gate_file(&home.0, "sam");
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
    assert_eq!(home.ran(), format!("fleet <asks> <add> <{line}> <--needs> <your own look> <--do> <look at it> <--where> <kestrel> <--takes> <a minute> <--if-not> <nothing happens> <--source> <sam> in <>\n"));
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
