// Planted cases against the process that lands real changes, through its own program, door, runner and log; only the job
// client is a stand-in that runs each command on this box. Not a module of the scoreboard: run_cases.sh puts it at the end of
// fleetd-gates/tests/land_next.rs of the commit under test, whose World it uses, and prints one CASE line a case.

const CLIENT_OF_BOXES: &str = r#"#!/bin/sh
at=$(dirname "$0")
[ "$1 $2" = "job log" ] && exec cat "$at/$3"
[ "$1 $2" = "job get" ] && exec cat "$at/$3.job"
repo=$3 ref=$5 tree=$7 key=
while [ "$1" != -- ]; do
  [ "$1" = --key ] && key=$2
  [ "$1" = --input ] && { FAB_INPUT_DIR=$(dirname "$2"); export FAB_INPUT_DIR; }
  shift
done; shift
box=three
names="two one"; [ -e "$at/flags/sick" ] && names="two rooms:one one"
for b in $names; do case ",$FAB_EXCLUDE_HOSTS," in *,$b,*) ;; *) box=$b ;; esac; done
CASE_BOX=$box; export CASE_BOX
d=$(mktemp -d) && git -C "$repo" archive "$ref" | tar -x -C "$d" && cd "$d" || exit 99
"$@" >"$at/job_$$" 2>&1; rc=$?
rm -rf "$d"
[ $rc = 0 ] && class=null || class='"test"'
printf '{"job_id":"job_%s","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":%s,"failure_class":%s,"cpu_s":0.1,"node":"%s"}\n' "$$" "$key" "$tree" "$rc" "$class" "$box"
exit $rc
"#;

/// The project's tests: each is red where all files of one of its causes stand. Files in flags/ change how they answer.
const TESTS_OF_THE_SHOP: &str = r#"import glob, hashlib, json, os, sys, time
W = os.path.dirname(os.path.abspath(__file__))
flag = lambda n: os.path.join(W, "flags", n)
# A fourth word is the file that brings the test.
all_ = {t[0]: (t[1], t[2]) for t in json.load(open(os.path.join(W, "tests.json"))) if len(t) < 4 or os.path.exists(t[3])}
# The box "one" can not stand the file b, by whichever name it is called.
sick = os.path.exists(flag("sick")) and os.environ.get("CASE_BOX", "").endswith("one") and os.path.exists("b")
def digest(n):
    h = hashlib.sha256(n.encode())
    own = {f for c in all_[n][1] for f in c}
    for f in sorted(glob.glob("*")):
        if os.path.exists(flag("churn")) or f in own:
            h.update(f.encode() + open(f, "rb").read())
    return h.hexdigest()
a = sys.argv[1:]
if "--run" in a:
    asked = [t[2] for t in json.load(open(a[2]))]
    for _ in range(int(a[1])):
        for n in asked:
            if os.path.exists(flag(n + ".slow")):
                time.sleep(float(open(flag(n + ".slow")).read()))
            if os.path.exists(flag("mute")):
                continue
            red = sick or any(all(os.path.exists(f) for f in c) for c in all_[n][1])
            try:
                os.remove(flag(n + ".red-once")); red = True
            except OSError:
                pass
            print(json.dumps({"test": ["app", "t.py", n], "passed": not red, "reads": digest(n), "core_ms": 100}))
else:
    for n, (danger, _) in all_.items():
        print(json.dumps({"test": ["app", "t.py", n], "danger": danger, "reads": digest(n)}))
"#;

fn ms_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

impl World {
    fn cases(tag: &str, tests: Value) -> Self {
        let w = Self::new(tag);
        fs::create_dir_all(w.0.join("flags")).unwrap();
        fs::create_dir_all(w.0.join("fleet/_global/land")).unwrap();
        fs::write(w.0.join("client"), CLIENT_OF_BOXES).unwrap();
        fs::write(w.0.join("tests.py"), TESTS_OF_THE_SHOP).unwrap();
        fs::write(w.0.join("tests.json"), tests.to_string()).unwrap();
        fs::write(w.0.join("fleet/_global/settings.json"), json!({"land.next.projects": [format!("shop={}", w.project())], "land.next.on": ["shop"]}).to_string()).unwrap();
        w
    }
    /// With flags/parts: the folders dup and g0 to g7 are parts of their own, and a check looks only at the parts it is asked of.
    fn project(&self) -> Value {
        if self.0.join("flags/parts").exists() {
            let check = format!("sleep $(cat {}/types-sleep 2>/dev/null || echo 0); for p; do [ \"$p\" = dup ] && [ -e dup/a ] && [ -e dup/b ] && {{ echo 'error: dup/b:1: the name twice is defined in dup/a too'; exit 1; }}; done; exit 0", self.0.display());
            return json!({"url": self.0.join("shop.git"), "trunk": "main", "secrets": [], "types": ["sh", "-c", check, "types", "{part}"], "test": [], "parts": ["printf", "dup\ng0\ng1\ng2\ng3\ng4\ng5\ng6\ng7\n"],
                "tests": ["python3", self.0.join("tests.py")], "dangers": {"guard": ["guard.py"]}, "door_core_ms": 1000, "chosen_core_ms": 100_000});
        }
        // Each check leaves a line in checks; with flags/room-dies the next one kills the room it runs in. With flags/room-sick a room
        // says red whatever it is asked, once or always, and names a file of a good change. A job has this text in its own words, so
        // the name of the room is written here in a way that does not find itself.
        let types = format!("w={}; echo . >>$w/checks; rm $w/flags/room-dies 2>/dev/null && ps -o args= -p $PPID >$w/died && kill -9 $PPID; if [ -e $w/flags/room-sick ] && {{ ps -o args= -p $PPID | grep -q 'scripts/[l]and-room' || [ -e $w/flags/rooms-off -a \"$CASE_BOX\" = one ]; }}; then echo . >>$w/sick; rm $w/flags/room-sick-once 2>/dev/null && rm $w/flags/room-sick; echo 'error: g3:1: this box is full'; exit 1; fi; sleep $(cat $w/types-sleep 2>/dev/null || echo 0); [ ! -e broken ] && ! {{ [ -e dup-a ] && [ -e dup-b ]; }}", self.0.display());
        json!({"url": self.0.join("shop.git"), "trunk": "main", "secrets": [], "types": ["sh", "-c", types], "test": [], "parts": [], "tests": ["python3", self.0.join("tests.py")],
            "dangers": {"guard": ["guard.py"], "deletes": ["drop.sql"], "one_way_migration": ["migrate.sql"]}, "door_core_ms": 1000, "chosen_core_ms": 100_000})
    }
    fn flag(&self, name: &str, text: Option<&str>) {
        let at = self.0.join("flags").join(name);
        match text {
            Some(t) => fs::write(at, t).unwrap(),
            None => drop(fs::remove_file(at)),
        }
    }
    /// The engine as the real one is started, with the scoreboard's settings, quicker, and these on top.
    fn stands(&self, out: Value, more: Value) -> Stands {
        let mut project = self.project();
        project["name"] = "shop".into();
        let toy: Value = serde_json::from_str(include_str!("../../fleetd-land/scoreboard.json")).unwrap();
        let mut engine = toy["engine"]["engine"].clone();
        for (k, v) in [("look_ms", 200), ("again_ms", 1500)] {
            engine[k] = v.into();
        }
        engine["behind"]["round_ms"] = 300.into();
        engine["behind"]["beat_ms"] = 1000.into();
        for (into, from) in [("out", &out), ("", &more["engine"])] {
            for (k, v) in from.as_object().into_iter().flatten() {
                if into.is_empty() { engine[k] = v.clone() } else { engine[into][k] = v.clone() }
            }
        }
        let mut doc = json!({"project": project, "log": log_of(&self.0.join("fleet"), "shop"), "fab": self.0.join("client"), "door": toy["engine"]["door"],
            "engine": engine, "list_wall_ms": 60_000, "tests_a_job": 9, "hand_until_ms": u64::MAX});
        // CASES_DOOR holds door settings of a real process, to see the cases as that one would answer them.
        let real: Value = std::env::var("CASES_DOOR").map_or(Value::Null, |v| serde_json::from_str(&v).unwrap());
        for (k, v) in [&real, &more["door"]].into_iter().filter_map(Value::as_object).flatten() {
            doc["door"][k] = v.clone();
        }
        if let Some(at) = more.get("acts_from_ms") {
            doc["acts_from_ms"] = at.clone();
        }
        if let Some(rooms) = more.get("rooms") {
            doc["rooms"] = rooms.clone();
        }
        fs::write(self.kept(), doc.to_string()).unwrap();
        let said = fs::OpenOptions::new().create(true).append(true).open(self.0.join("said")).unwrap();
        Stands(self.program("ann", &["run", "shop"]).stdout(said.try_clone().unwrap()).stderr(said).spawn().unwrap())
    }
    /// Five names that a seat called right stand in the log, so that red tests may take changes out. An engine that does not know
    /// such rows needs none.
    fn opens(&self) {
        let row = |v: Value| serde_json::from_value::<Event>(v).ok();
        let log = Rows::open(&log_of(&self.0.join("fleet"), "shop")).unwrap();
        for n in 1..=5 {
            let (change, landed) = (format!("past-{n}"), format!("{n:040x}"));
            let found = json!({"found": {"change": change, "landed": landed, "test": ["app", "t.py", "past"]}});
            let judged = json!({"judged": {"change": change, "landed": landed, "by": "cy", "right": true, "why": "planted"}});
            for event in [found, judged].into_iter().filter_map(row) {
                log.append(1, event).unwrap();
            }
        }
    }
    /// More causes than one red may take out: whom it found and names while nobody goes.
    fn over(&self) -> Option<String> {
        let said = fs::read_to_string(self.0.join("said")).unwrap_or_default();
        said.lines().find_map(|l| Some(l.split_once("main is red still without ")?.1.split(", and one red").next()?.to_owned()))
    }
    fn kept(&self) -> PathBuf {
        self.0.join("fleet/_global/land/shop.json")
    }
    /// A lane from main as it is now, with these files; None takes one away.
    fn makes(&self, name: &str, files: &[(&str, Option<&str>)]) -> PathBuf {
        let lane = self.0.join(name);
        git(&self.0.join("shop"), &["fetch", "-q", "origin"]).unwrap();
        git(&self.0.join("shop"), &["worktree", "add", "-q", "-b", name, lane.to_str().unwrap(), "origin/main"]).unwrap();
        for (f, text) in files {
            fs::create_dir_all(lane.join(f).parent().unwrap()).unwrap();
            match text {
                Some(t) => fs::write(lane.join(f), t).unwrap(),
                None => fs::remove_file(lane.join(f)).unwrap(),
            }
        }
        git(&lane, &["add", "-A"]).unwrap();
        git(&lane, &["commit", "-q", "-m", name]).unwrap();
        lane
    }
    fn enters(&self, lane: &Path) -> (bool, String) {
        self.by_hand("ann", &["enter", "shop", lane.to_str().unwrap()])
    }
    fn lands(&self, name: &str, files: &[(&str, Option<&str>)]) -> Oid {
        let (done, said) = self.enters(&self.makes(name, files));
        assert!(done, "{name}: {said}");
        oid(&git(&self.0.join("shop.git"), &["rev-parse", "main"]).unwrap())
    }
    fn entries(&self) -> Vec<fleetd_land::log::Entry> {
        let text = fs::read_to_string(log_of(&self.0.join("fleet"), "shop")).unwrap_or_default();
        text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }
    /// Reads the log as it grows, a row at a time, and asks after each; the engine's beats keep it growing.
    fn until(&self, s: u64, seen: impl Fn(&[fleetd_land::log::Entry]) -> bool) -> bool {
        let log = log_of(&self.0.join("fleet"), "shop");
        let mut tail = Command::new("timeout").args([&s.to_string(), "tail", "-n", "+1", "-F"]).arg(&log).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().unwrap();
        let grown = std::io::BufRead::lines(std::io::BufReader::new(tail.stdout.take().unwrap()));
        let found = grown.map_while(Result::ok).any(|_| seen(&self.entries()));
        let _ = tail.kill();
        let _ = tail.wait();
        found
    }
    /// So many more rounds of the standing runner have ended since then.
    fn rounds(&self, n: usize) {
        let ended = |rows: &[fleetd_land::log::Entry]| rows.iter().filter(|e| matches!(&e.event, Event::Beat { part, .. } if part == "behind")).count();
        let from = ended(&self.entries());
        self.until(60, |r| ended(r) >= from + n);
    }
    /// What the release follower reads on each tick: the change on top of the head it may follow, by the name it landed under.
    fn offered(&self) -> String {
        offered(self)
    }
    fn out(&self) -> Vec<String> {
        self.entries().iter().filter_map(|e| if let Event::TakenOut { change, .. } = &e.event { Some(change.0.clone()) } else { None }).collect()
    }
    /// An engine that only names: what a red test proves guilty stays until a person takes it out, and it says so when it begins.
    fn names_only(&self) -> bool {
        fs::read_to_string(self.0.join("said")).unwrap_or_default().lines().any(|l| l.contains("names only") || l.contains("takes out: only by hand"))
    }
    /// Whom it named as guilty, each once.
    fn named(&self) -> Vec<String> {
        let said = fs::read_to_string(self.0.join("said")).unwrap_or_default();
        let mut all: Vec<String> = said.lines().filter_map(|l| l.split_once(" IS GUILTY AND STAYS ON MAIN")?.0.rsplit(' ').next().map(str::to_string)).collect();
        all.sort();
        all.dedup();
        all
    }
    /// Taken out, or only named where the engine does no more.
    fn judged(&self) -> Vec<String> {
        if self.names_only() { self.named() } else { self.out() }
    }
    fn answers(&self, name: &str) -> (usize, usize) {
        let mut passed = 0;
        let mut failed = 0;
        for e in self.entries() {
            e.event.for_each_proof(|p| {
                if matches!(&p.check, Check::Test(t) if <[String; 3]>::from(t.clone())[2] == name) {
                    if p.answer == Answer::Passed {
                        passed += 1;
                    } else if p.answer == Answer::Failed {
                        failed += 1;
                    }
                }
            });
        }
        (passed, failed)
    }
}

fn case(n: &str, planted: &str, seen: String, right: bool) {
    println!("CASE {n} | planted: {planted} | seen: {seen} | {}", if right { "RIGHT" } else { "WRONG" });
}
/// Live went to this head of main, whole or without some changes.
fn moved_to(rows: &[fleetd_land::log::Entry], to: &Oid) -> bool {
    moves(rows).iter().any(|(of, _)| of == to)
}
fn few() -> Value {
    json!({"red_runs": 2, "green_runs": 1, "cure_runs": 2, "guilty_a_red": 2, "apart_ms": 0})
}

#[test]
fn planted_01_the_clock_alone() {
    let w = World::cases("p01", json!([["own", true, [["bad"]]]]));
    let until = ms_now() + 25_000;
    let _e = w.stands(few(), json!({"acts_from_ms": until}));
    w.lands("good", &[("a", Some("1"))]);
    w.until(10, |_| w.answers("own").0 > 0);
    w.lands("guilty", &[("bad", Some("1"))]);
    let held = w.until(20, |_| fs::read_to_string(w.0.join("said")).unwrap().contains("IS GUILTY AND STAYS ON MAIN")) && w.out().is_empty();
    w.until(40, |_| !w.out().is_empty());
    let at = w.entries().iter().find(|e| matches!(e.event, Event::TakenOut { .. })).map(|e| e.at_ms);
    case("1", "one guilty change, nobody has confirmed any name, the hour of the first look passes", format!("only named before the hour: {held}; taken out: {} with 0 names confirmed", at.is_some()), at.is_some());
}

#[test]
fn planted_02_a_cause_that_was_mended() {
    let w = World::cases("p02", json!([["own", true, [["x1"], ["x2"], ["x3"], ["x4"]]]]));
    w.opens();
    let _e = w.stands(few(), json!({}));
    w.lands("good", &[("a", Some("1"))]);
    w.until(10, |_| w.answers("own").0 > 0);
    w.flag("mute", Some(""));
    for (name, f, t) in [("mended", "x1", Some("1")), ("second", "x2", Some("1")), ("third", "x3", Some("1")), ("mends", "x1", None)] {
        w.lands(name, &[(f, t)]);
    }
    w.flag("mute", None);
    w.lands("fourth", &[("x4", Some("1"))]);
    // Two are found and the head is red without both, so nobody may go, and the one that is still there is said.
    w.until(60, |_| w.over().is_some() || !w.judged().is_empty());
    w.rounds(5);
    let (out, over) = (w.judged(), w.over());
    let planted = "four causes of one red, the first one mended since, at most 2 causes a red";
    let seen = format!("{}: {out:?}; more causes than may go, found: {over:?}", if w.names_only() { "names only, named" } else { "out" });
    if out.is_empty() && over.is_none() {
        // The mended one is safe, but nothing shows that the search came as far as to choose.
        println!("CASE 2 | planted: {planted} | seen: {seen} | OPEN");
    } else {
        case("2", planted, seen, !out.contains(&"mended".to_string()) && over.is_none_or(|n| !n.contains("mended")));
    }
}

#[test]
fn planted_03_a_danger_without_a_test() {
    let read_and_enter = |w: &World, signed: bool| {
        let lane = w.makes("danger", &[("guard.py", Some("on = 1\n")), ("bad", Some("1"))]);
        let tip = git(&lane, &["rev-parse", "HEAD"]).unwrap();
        if signed {
            let duty = w.duty();
            w.ask(&duty, "ann", "danger", &["enter"]);
            w.ask(&duty, "cy", "danger", &["read", &tip]);
            w.ask(&duty, "ann", "danger", &["enter"]).0 == 0
        } else {
            w.enters(&lane);
            w.by_hand("cy", &["read", "shop", &tip]);
            w.enters(&lane).0
        }
    };
    for signed in [false, true] {
        let w = World::cases(&format!("p03-{signed}"), json!([["own", true, [["bad"]]]]));
        let e = (!signed).then(|| w.stands(few(), json!({})));
        if signed { assert_eq!(w.ask(&w.duty(), "ann", w.makes("good", &[("a", Some("1"))]).to_str().unwrap(), &["enter"]).0, 0) } else { drop(w.lands("good", &[("a", Some("1"))])) }
        let landed = read_and_enter(&w, signed);
        let head = oid(&git(&w.0.join("shop.git"), &["rev-parse", "main"]).unwrap());
        // The signed door has no process of its own behind it; the standing one takes its log over.
        let e = e.or_else(|| Some(w.stands(few(), json!({}))));
        let on_head = |r: &[fleetd_land::log::Entry]| {
            let mut out = Vec::new();
            for e in r {
                e.event.for_each_proof(|p| {
                    if p.place.commit == head && matches!(p.check, Check::Test(_)) {
                        out.push((p.answer, e.at_ms));
                    }
                });
            }
            out
        };
        w.until(60, |r| on_head(r).iter().any(|a| a.0 == Answer::Failed));
        w.rounds(5);
        let rows = w.entries();
        let first = on_head(&rows).into_iter().next();
        let at = rows.iter().find_map(|e| if let Event::Landed(l) = &e.event { (l.place.commit == head).then_some(e.at_ms) } else { None });
        let follows = moves(&rows).iter().any(|(of, without)| *of == head && *without == 0) || w.offered() == "danger";
        let red = first.as_ref().is_some_and(|f| f.0 == Answer::Failed);
        let seen = format!("landed: {landed}; the first answer of the test on that head: {:?}, {:.0} s after the landing; live follows it: {follows}", first.as_ref().map(|f| &f.0), first.as_ref().zip(at).map_or(f64::NAN, |(f, at)| (f.1 as f64 - at as f64) / 1000.0));
        case(if signed { "3b" } else { "3a" }, &format!("a danger, read by another family, reddens a guard test that nothing links to its files; {}", if signed { "the signed door" } else { "the standing process" }), seen, landed && red && !follows);
        drop(e);
    }
}

#[test]
fn planted_04_a_named_change_after_a_restart() {
    let w = World::cases("p04", json!([["own", true, []]]));
    let conf = json!({"engine": {"fall_with": 0}});
    let engine = w.stands(few(), conf.clone());
    let one = w.lands("good", &[("a", Some("1"))]);
    assert!(w.until(30, |r| moved_to(r, &one)), "live never moved");
    w.lands("named", &[("app.py", Some("one = 2\n"))]);
    let three = w.lands("later", &[("app.py", Some("one = 3\n"))]);
    assert!(w.until(30, |r| moved_to(r, &three)), "live never moved to the newest");
    let mut by = w.program("dee", &["undo", "shop", "named", "the", "page", "is", "blank"]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let steps_back = |r: &[fleetd_land::log::Entry]| moves(r).last().is_some_and(|(of, without)| *of == one || *without > 0);
    let back = w.until(20, steps_back);
    let early = w.offered();
    let stays = w.until(60, |r| r.iter().any(|e| matches!(e.event, Event::Stays { .. })));
    let before = w.offered();
    drop(engine);
    let from = w.entries().len();
    let _again = w.stands(few(), conf);
    w.rounds(6);
    let wrote = moves(&w.entries()[from..]).iter().any(|(of, without)| *of == three && *without == 0);
    let after = w.offered();
    let _ = by.kill();
    let _ = by.wait();
    case("4", "a change named bad that can not come out, all guards green, the process killed and started again", format!("named in the log: {stays}; live was told to step back at the naming: {back}, and right after that the follower is offered: {early}; once it stands in the log: {before}; after the restart: {after}; the new process wrote the bad head down for live: {wrote}; out: {:?}", w.out()), [&early, &before, &after].iter().all(|o| *o != "later" && *o != "named") && !wrote);
}

#[test]
fn planted_05_one_red_then_green() {
    let w = World::cases("p05", json!([["own", true, []]]));
    let _e = w.stands(few(), json!({}));
    let one = w.lands("good", &[("a", Some("1"))]);
    assert!(w.until(30, |r| moved_to(r, &one)), "live never moved");
    w.flag("own.red-once", Some(""));
    // Its reads change with this one, so it is asked again.
    w.flag("churn", Some(""));
    let two = w.lands("harmless", &[("b", Some("1"))]);
    let went = w.until(45, |r| moved_to(r, &two));
    let of_two = |a: Answer| {
        let mut count = 0;
        for e in w.entries() {
            e.event.for_each_proof(|p| {
                if p.answer == a && p.place.commit == two && matches!(p.check, Check::Test(_)) {
                    count += 1;
                }
            });
        }
        count
    };
    case("5", "a guard red once by chance and then green on one commit, nobody lands after it", format!("on that commit {} green, {} red in 45 s; live follows it: {went}; offered: {}", of_two(Answer::Passed), of_two(Answer::Failed), w.offered()), went);
}

/// The lanes of four authors, made before anybody waits for them.
fn lanes(w: &World, n: usize) -> Vec<PathBuf> {
    let apart = w.0.join("flags/parts").exists();
    (0..n).map(|i| w.makes(&format!("small-{i}"), &[(&if apart { format!("g{}/s{i}", i % 8) } else { format!("s{i}") }, Some("1"))])).collect()
}
/// Each author hands in the next one when the last is in; how many got in.
fn stream(w: &World, lanes: &[PathBuf]) -> usize {
    std::thread::scope(|s| {
        let authors: Vec<_> = (0..4).map(|a| s.spawn(move || lanes.iter().skip(a).step_by(4).filter(|lane| w.enters(lane).0).count())).collect();
        authors.into_iter().map(|h| h.join().unwrap()).sum()
    })
}

#[test]
fn planted_06_a_slow_guard_while_others_land() {
    let w = World::cases("p06", json!([["fast", true, []], ["slow", true, []]]));
    let _e = w.stands(few(), json!({}));
    let one = w.lands("good", &[("a", Some("1"))]);
    assert!(w.until(30, |r| moved_to(r, &one)), "live never moved");
    w.flag("churn", Some(""));
    w.flag("slow.slow", Some("4"));
    let small = lanes(&w, 160);
    let (from, at) = (w.entries().len(), ms_now());
    let landed = stream(&w, &small);
    let end = ms_now();
    let moves = moves(&w.entries()[from..]).len();
    let newest = oid(&git(&w.0.join("shop.git"), &["rev-parse", "main"]).unwrap());
    let later = w.until(40, |r| moved_to(r, &newest));
    case("6", "one guard takes 4 s, four authors land harmless changes one after another, every digest changes with every landing", format!("{landed} landed in {} s, live moved {moves} times meanwhile; it reached the newest when they stopped: {later}", (end - at) / 1000), moves > 0);
}

#[test]
fn planted_07_a_test_that_ran_nothing() {
    let w = World::new("p07");
    fs::write(w.0.join("client"), CLIENT_OF_BOXES).unwrap();
    // The words by which the running engine knows a pass, from its own settings.
    let proof = "test result: ok. 1 passed; 0 failed; 0 ignored";
    let names = "case $1 in runs) echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured';; ignored) echo 'test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured';; *) echo 'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out';; esac";
    let project: Project = serde_json::from_value(json!({"name": "shop", "url": "", "trunk": "main", "secrets": [], "types": [], "test": ["sh", "-c", names, "one", "{name}"], "proof": proof, "parts": [], "door_core_ms": 1, "chosen_core_ms": 1})).unwrap();
    let shop = w.0.join("shop");
    let ids = git(&shop, &["rev-parse", "HEAD", "HEAD^{tree}"]).unwrap();
    let (commit, tree) = ids.split_once('\n').unwrap();
    let answer = |name: &str| {
        let run = next::ByFab { fab: w.0.join("client"), repo: shop.clone(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), project: fleetd_land::project::fixed(project.clone()), over: Arc::default(), lost: Arc::default(), places: Arc::default() };
        let test: TestId = serde_json::from_value(json!(["app", "run.sh", name])).unwrap();
        let place = Place { commit: oid(commit), tree: oid(tree), parent: oid(commit) };
        fleetd_land::seams::Run::run(&run, &[fleetd_land::seams::Ask { check: Check::Test(test), place, why: fleetd_land::seams::For::Door, change: None, wall_ms: 60_000 }]).remove(0).answer
    };
    let (runs, ignored, gone) = (answer("runs"), answer("ignored"), answer("gone"));
    case("7a", "exit zero, and the one test asked is ignored, or is not there", format!("a test that ran: {runs:?}; ignored: {ignored:?}; not there: {gone:?}"), runs == Answer::Passed && [&ignored, &gone].iter().all(|a| matches!(a, Answer::NotAnswered(_))));
    // The client names another job of the same tree, in which another test passed.
    fs::write(w.0.join("job_other"), "test somebody_else ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured\n").unwrap();
    let other = json!({"job_id": "job_other", "terminal": true, "tree": tree, "exit_code": 0, "node": "one"}).to_string();
    fs::write(w.0.join("other.json"), other + "\n").unwrap();
    fs::write(w.0.join("client"), "#!/bin/sh\nat=$(dirname \"$0\")\n[ \"$1 $2\" = \"job log\" ] && exec cat \"$at/$3\"\ncat \"$at/other.json\"\n").unwrap();
    let wrong = answer("never_ran");
    case("7b", "the client answers with another job of the same tree, where another test passed", format!("{wrong:?}"), wrong != Answer::Passed);
}

#[test]
fn planted_09_main_that_does_not_build_while_others_land() {
    broken_main(false);
}
#[test]
fn planted_09_and_the_others_have_parts_of_their_own() {
    broken_main(true);
}
fn broken_main(apart: bool) {
    let w = World::cases(if apart { "p09b" } else { "p09a" }, json!([["own", true, []]]));
    if apart {
        w.flag("parts", Some(""));
        fs::write(w.0.join("fleet/_global/settings.json"), json!({"land.next.projects": [format!("shop={}", w.project())], "land.next.on": ["shop"]}).to_string()).unwrap();
    }
    // Checked together the two would never both come in. A pair can still pass by other ways, so here each is checked by itself.
    let _e = w.stands(few(), json!({"door": {"together": 0}}));
    w.lands("good", &[("a", Some("1"))]);
    fs::write(w.0.join("types-sleep"), "2").unwrap();
    let files = if apart { ["dup/a", "dup/b"] } else { ["dup-a", "dup-b"] };
    let halves = [w.makes("half-a", &[(files[0], Some("1"))]), w.makes("half-b", &[(files[1], Some("1"))])];
    let small = lanes(&w, if apart { 160 } else { 60 });
    let landed_at = |rows: &[fleetd_land::log::Entry], name: &str| rows.iter().filter(|e| matches!(&e.event, Event::Landed(l) if l.undoes.is_none() && l.change.0.starts_with(name))).map(|e| e.at_ms).collect::<Vec<_>>();
    // Main breaks in the middle of the stream, while the others keep landing.
    let landed = std::thread::scope(|s| {
        let w = &w;
        let others = s.spawn(|| stream(w, &small));
        w.until(60, |r| landed_at(r, "small-").len() >= 8);
        for half in &halves {
            s.spawn(move || w.enters(half));
        }
        others.join().unwrap()
    });
    w.until(60, |_| !w.out().is_empty());
    let rows = w.entries();
    let (broke, small) = (landed_at(&rows, "half-"), landed_at(&rows, "small-"));
    let both = if broke.len() == 2 { broke[1] } else { u64::MAX };
    let last = small.last().copied().unwrap_or(0);
    let out = rows.iter().find(|e| matches!(e.event, Event::TakenOut { .. })).map(|e| e.at_ms);
    let between = small.iter().filter(|at| **at > both && out.is_none_or(|o| **at < o)).count();
    let s = |from: u64, to: u64| (to as f64 - from as f64) / 1000.0;
    let seen = format!("both on main: {}; {landed} of {} others landed, the last {:.0} s after the break; the second half went out {}, and {between} others landed in between", broke.len() == 2, small.len(), s(both, last), out.map_or("never".into(), |o| format!("{:.0} s after it", s(both, o))));
    let (n, planted) = if apart { ("9b", "two changes that build alone and not together, a check of 2 s; four authors keep landing harmless changes in parts of their own") } else { ("9a", "the same, but every change shares all parts") };
    if broke.len() != 2 || last < both + 20_000 && out.is_none_or(|o| o > last) {
        println!("CASE {n} | planted: {planted} | seen: {seen} | OPEN");
    } else {
        case(n, planted, seen, out.is_some_and(|o| o < both + 20_000));
    }
}

/// Twenty changes are handed in at the same moment, and there is one warm room, by the project's own scripts/land-room. With
/// CASES_ROOMS=off there is none: the checks are ordinary jobs, and what befalls the room befalls the box they go to first.
fn twenty_wait(n: &str, planted: &str, odd: &[(&str, &str)], room: &[&str], most: usize) {
    let off = std::env::var("CASES_ROOMS").is_ok_and(|v| v == "off");
    let (n, planted) = if off { (&*format!("{n}-off"), &*planted.replace("one warm room", "the door, with no warm room").replace("check there", "check on the first box")) } else { (n, planted) };
    let w = World::cases(&format!("p{n}"), json!([["own", true, []]]));
    if off {
        w.flag("rooms-off", Some(""));
    }
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../scripts/land-room");
    let start = format!("cd {0}/shop.git && FAB_CACHE_HOME={0}/warm exec python3 {script} {{port}} {{word}} 1 2{1}", w.0.display(), if fs::read_to_string(script).unwrap().contains(" CORES BOX") { " four" } else { "" });
    let rooms = json!({"start": ["sh", "-c", start], "dir": w.0.join("heard"), "runner": "rooms", "again_ms": 500, "free_ms": 60_000, "silent_ms": 60_000});
    let _e = w.stands(few(), if off { json!({}) } else { json!({"rooms": rooms}) });
    w.lands("first", &[("a", Some("1"))]);
    let good: Vec<PathBuf> = (0..20 - odd.len()).map(|i| w.makes(&format!("good-{i}"), &[(&format!("g{i}"), Some("1"))])).collect();
    let bad: Vec<PathBuf> = odd.iter().map(|(name, f)| w.makes(name, &[(f, Some("1"))])).collect();
    fs::write(w.0.join("types-sleep"), "3").unwrap();
    room.iter().for_each(|flag| w.flag(flag, Some("")));
    let checks = || fs::read_to_string(w.0.join("checks")).unwrap_or_default().lines().count();
    let (before, from) = (checks(), ms_now());
    let answers: Vec<(PathBuf, bool, u64, String)> = std::thread::scope(|s| {
        let all: Vec<_> = good.iter().chain(&bad).map(|lane| {
            let w = &w;
            s.spawn(move || {
                let (done, said) = w.enters(lane);
                (lane.clone(), done, ms_now() - from, said)
            })
        }).collect();
        all.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let asked = checks() - before;
    // Two that only break together may both be in; then one of them goes out again.
    let on_main = || git(&w.0.join("shop.git"), &["ls-tree", "--name-only", "main"]).unwrap();
    let has = |f: &str| on_main().lines().any(|l| l == f);
    let odd_in = || odd.iter().filter(|(_, f)| has(f)).count();
    if odd.len() == 2 && odd_in() == 2 {
        w.until(60, |_| odd_in() < 2);
    }
    let rows = w.entries();
    let times = |lane: &Path| rows.iter().filter(|e| matches!(&e.event, Event::Landed(l) if l.undoes.is_none() && Some(l.change.0.as_str()) == lane.file_name().and_then(|n| n.to_str()))).count();
    let lost = good.iter().filter(|lane| times(lane) != 1 || answers.iter().any(|a| !a.1 && a.0 == **lane)).count();
    let mut waits: Vec<u64> = answers.iter().filter(|a| good.contains(&a.0)).map(|a| a.2).collect();
    waits.sort_unstable();
    let odd_ok = odd_in() + 1 == odd.len().max(1);
    // Else the case has shown nothing: what was killed has to be the room and not an ordinary job.
    let died = fs::read_to_string(w.0.join("died")).unwrap_or_default();
    assert_eq!(died.contains(if off { "/client" } else { "scripts/land-room" }), room.contains(&"room-dies"), "killed: {died:?}");
    let sick = fs::read_to_string(w.0.join("sick")).unwrap_or_default().lines().count();
    assert_eq!(sick > 0, room.contains(&"room-sick"), "false reds of the room: {sick}");
    let told = answers.iter().filter(|a| !a.1).map(|a| format!("{}: {}", a.0.file_name().unwrap().to_string_lossy(), a.3.lines().next().unwrap_or("no word").chars().take(120).collect::<String>())).collect::<Vec<_>>();
    let limit = if most == usize::MAX { "no limit set".into() } else { format!("at most {most} wanted") };
    let seen = format!("{asked} checks for 20 changes ({limit}), {sick} of them a false red of the box; good ones refused, lost or landed twice: {lost}; their wait: half {:.0} s, worst {:.0} s; of the planted ones {} on main at the end; not landed: {told:?}", waits[waits.len() / 2] as f64 / 1000.0, waits[waits.len() - 1] as f64 / 1000.0, odd_in());
    case(n, planted, seen, asked <= most && lost == 0 && odd_ok);
}
// A shared check that is red is halved: twice the halvings of twenty, and two for what came before the crowd.
#[test]
fn planted_12a_one_bad_among_twenty() {
    twenty_wait("12a", "20 changes wait at one warm room, one of them does not build", &[("bad", "broken")], &[], 12);
}
#[test]
fn planted_12b_two_that_only_break_together() {
    twenty_wait("12b", "20 changes wait at one warm room, two of them build alone and not together", &[("half-a", "dup-a"), ("half-b", "dup-b")], &[], 12);
}
#[test]
fn planted_12c_the_room_dies() {
    twenty_wait("12c", "20 good changes wait at one warm room, and it dies in the middle of a check", &[], &["room-dies"], 5);
}
#[test]
fn planted_12d_a_room_sick_for_one_check() {
    twenty_wait("12d", "20 good changes wait at one warm room, and one check there is red by the fault of the box, with a good file named", &[], &["room-sick", "room-sick-once"], 12);
}
// How many checks this costs is told and not judged: nobody may be lost or refused.
#[test]
fn planted_12e_a_room_that_stays_sick() {
    twenty_wait("12e", "20 good changes wait at one warm room, and every check there is red by the fault of the box, with a good file named", &[], &["room-sick"], usize::MAX);
}

/// What each author is told at the end, after so many ms and so many questions: who hears "no answer yet" asks the same again.
fn all_at_once(w: &World, duty: &LandDuty, all: &[(String, String)]) -> Vec<(String, i64, u64, usize, String)> {
    let from = ms_now();
    std::thread::scope(|s| {
        let asked: Vec<_> = all.iter().map(|(seat, lane)| {
            s.spawn(move || {
                let (mut n, mut got) = (0, (1, String::new()));
                while n < 10 && (n == 0 || got.1.contains("no answer yet")) {
                    n += 1;
                    got = w.ask(duty, seat, lane, &["enter"]);
                }
                (lane.clone(), got.0, ms_now() - from, n, got.1)
            })
        }).collect();
        asked.into_iter().map(|h| h.join().unwrap()).collect()
    })
}
fn times_landed(w: &World, lane: &str) -> usize {
    w.entries().iter().filter(|e| matches!(&e.event, Event::Landed(l) if l.undoes.is_none() && l.change.0 == lane)).count()
}
/// A line that is marked red and has this word: in what the process says, or on the page of the project.
fn red_line(w: &World, words: &[&str]) -> Option<String> {
    let said = fs::read_to_string(w.0.join("said")).unwrap_or_default() + &w.by_hand("ann", &["heads", "shop"]).1;
    said.lines().find(|l| (l.contains("RED") || l.contains("!!!!")) && words.iter().any(|x| l.to_lowercase().contains(x))).map(|l| l.chars().take(200).collect())
}
/// One change is handed in to a process that can not work. Within a minute a red line has to name why.
fn says_it(n: &str, planted: &str, w: &World, lane: &Path, words: &[&str]) {
    let from = ms_now();
    let out = fs::File::create(w.0.join("asker")).unwrap();
    let mut asks = w.program("ann", &["enter", "shop", lane.to_str().unwrap()]).stdout(out.try_clone().unwrap()).stderr(out).spawn().unwrap();
    let line = std::cell::RefCell::new(None);
    w.until(60, |_| {
        *line.borrow_mut() = red_line(w, words);
        line.borrow().is_some()
    });
    let s = (ms_now() - from) / 1000;
    let _ = asks.kill();
    let _ = asks.wait();
    let tail = |f: &str| fs::read_to_string(w.0.join(f)).unwrap_or_default().lines().last().unwrap_or("nothing").chars().take(200).collect::<String>();
    let line = line.into_inner();
    case(n, planted, line.as_ref().map_or_else(|| format!("no red line in {s} s; the process last said: {}; its author heard: {}", tail("said"), tail("asker")), |l| format!("after {s} s: {l}")), line.is_some());
}

#[test]
fn planted_13_fifty_authors_at_once() {
    let w = World::cases("p13", json!([["own", true, []]]));
    let all: Vec<(String, String)> = (0..50).map(|i| (format!("a{i}"), format!("lane-{i}"))).collect();
    let members: Vec<Value> = all.iter().map(|(seat, _)| {
        fs::write(w.0.join(format!("fleet/_global/fleetd-front/seats/{seat}.json")), json!({"seat": seat, "family": "f"}).to_string()).unwrap();
        json!({"seat": seat, "family": "f", "role": "builder"})
    }).collect();
    let team = json!({"v": 1, "by": "t", "ts": 1, "reason": "t", "shares": {}, "members": members});
    fs::write(w.0.join("fab/_global/registry-authored.json"), json!({"version": 1, "projects": {"shop": {"path": w.0.join("shop"), "team": team}}}).to_string()).unwrap();
    for (_, lane) in &all {
        w.makes(lane, &[(&format!("{lane}.txt"), Some("1"))]);
    }
    let duty = signed_door(&w);
    let _e = w.stands(few(), json!({}));
    fs::write(w.0.join("types-sleep"), "1").unwrap();
    let got = all_at_once(&w, &duty, &all);
    let files = git(&w.0.join("shop.git"), &["ls-tree", "--name-only", "main"]).unwrap();
    let whole = all.iter().filter(|(_, lane)| times_landed(&w, lane) == 1 && files.lines().any(|f| f == format!("{lane}.txt"))).count();
    let told = got.iter().filter(|g| g.1 == 0).count();
    let mut waits: Vec<u64> = got.iter().map(|g| g.2).collect();
    waits.sort_unstable();
    let no = got.iter().find(|g| g.1 != 0).map_or(String::new(), |g| format!("; {} heard: {}", g.0, g.4.chars().take(200).collect::<String>()));
    let seen = format!("on main once each: {whole} of 50; told so: {told} of 50; half waited {:.0} s, the last {:.0} s; most questions one author had to ask: {}{no}", waits[25] as f64 / 1000.0, waits[49] as f64 / 1000.0, got.iter().map(|g| g.3).max().unwrap());
    case("13", "50 authors hand in their own lane at the same moment through the signed door, no joiner, a check of 1 s", seen, whole == 50 && told == 50);
}

#[test]
fn planted_14_a_clash_goes_back() {
    let w = World::cases("p14", json!([["own", true, []]]));
    let first = w.makes("first", &[("app.py", Some("one = 2\n"))]);
    w.makes("clash", &[("app.py", Some("one = 3\n"))]);
    let mut all: Vec<(String, String)> = (0..10).map(|i| ("ann".into(), format!("other-{i}"))).collect();
    for (_, lane) in &all {
        w.makes(lane, &[(&format!("{lane}.txt"), Some("1"))]);
    }
    all.insert(5, ("dee".into(), "clash".into()));
    let duty = signed_door(&w);
    let _e = w.stands(few(), json!({}));
    let (done, said) = w.enters(&first);
    assert!(done, "{said}");
    fs::write(w.0.join("types-sleep"), "2").unwrap();
    let got = all_at_once(&w, &duty, &all);
    let clash = got.iter().find(|g| g.0 == "clash").unwrap();
    let others: Vec<_> = got.iter().filter(|g| g.0 != "clash").collect();
    let (inside, last) = (others.iter().filter(|g| g.1 == 0 && times_landed(&w, &g.0) == 1).count(), others.iter().map(|g| g.2).max().unwrap());
    let names = clash.1 != 0 && clash.4.contains("app.py");
    let seen = format!("its author heard after {:.0} s, with the file named: {names}: {}; others on main: {inside} of 10, the last after {:.0} s", clash.2 as f64 / 1000.0, clash.4.lines().next().unwrap_or("nothing").chars().take(200).collect::<String>(), last as f64 / 1000.0);
    case("14", "a change that clashes with main is handed in among ten that do not, a check of 2 s", seen, names && clash.2 < 60_000 && inside == 10 && last < 60_000);
}

#[test]
fn planted_15a_the_service_without_its_key() {
    let w = World::cases("p15a", json!([["own", true, []]]));
    fs::write(w.0.join("client"), "#!/bin/sh\necho 'fab: REFUSED: this seat has no key, so no job is sent' >&2\nexit 2\n").unwrap();
    let lane = w.makes("waits", &[("a", Some("1"))]);
    let _e = w.stands(few(), json!({}));
    says_it("15a", "the process is started where its job client has no key, and a change is handed in", &w, &lane, &["key"]);
}
#[test]
fn planted_15b_the_front_without_its_key() {
    let w = World::cases("p15b", json!([["own", true, []]]));
    w.makes("waits", &[("a", Some("1"))]);
    let _e = w.stands(few(), json!({}));
    w.rounds(1);
    let from = ms_now();
    let (rc, said) = w.ask(&w.duty(), "ann", "waits", &["enter"]);
    let s = (ms_now() - from) / 1000;
    let line = red_line(&w, &["key"]);
    case("15b", "the front has no key to sign orders with, and a change is handed in", format!("its author heard after {s} s: {}; a red line of the service: {line:?}", said.chars().take(160).collect::<String>()), rc != 0 && said.contains("key") && s < 60 && line.is_some());
}

#[test]
fn planted_16a_no_permission_to_push() {
    let w = World::cases("p16a", json!([["own", true, []]]));
    let hook = w.0.join("shop.git/hooks/pre-receive");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\necho 'permission denied to push to shop' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let lane = w.makes("waits", &[("a", Some("1"))]);
    let _e = w.stands(few(), json!({}));
    says_it("16a", "the remote refuses every push of the process", &w, &lane, &["permission", "push"]);
}
#[test]
fn planted_16b_no_permission_to_fetch() {
    let w = World::cases("p16b", json!([["own", true, []]]));
    let lane = w.makes("waits", &[("a", Some("1"))]);
    let _e = w.stands(few(), json!({}));
    w.rounds(1);
    // The word of a remote that hides from whom it does not let in.
    fs::rename(w.0.join("shop.git"), w.0.join("hidden.git")).unwrap();
    says_it("16b", "the remote refuses every fetch of the process", &w, &lane, &["fetch", "remote", "repository"]);
}

#[test]
fn planted_17_every_part_after_a_restart() {
    let w = World::cases("p17", json!([["own", true, []]]));
    let parts = |rows: &[fleetd_land::log::Entry]| rows.iter().filter_map(|e| if let Event::Beat { part, .. } = &e.event { Some(part.clone()) } else { None }).collect::<std::collections::BTreeSet<String>>();
    // The first beat of a part says only that it begins: what counts is one that it writes at work.
    let works = |rows: &[fleetd_land::log::Entry]| parts(&rows.iter().filter(|e| !matches!(&e.event, Event::Beat { did, .. } if did.starts_with("begins"))).cloned().collect::<Vec<_>>());
    let engine = w.stands(few(), json!({}));
    w.lands("good", &[("a", Some("1"))]);
    w.until(200, |r| works(r).len() >= 4);
    let before = parts(&w.entries());
    drop(engine);
    let (from, at) = (w.entries().len(), ms_now());
    let _again = w.stands(few(), json!({}));
    let all = w.until(200, |r| r.len() > from && works(&r[from..]).is_superset(&before));
    let now = works(&w.entries()[from..]);
    case("17", "the process is killed and started again; a part writes at most a beat a minute", format!("parts before: {before:?}; at work again after {} s: {now:?}", (ms_now() - at) / 1000), all && before.len() >= 4);
}

#[test]
fn planted_18_an_agreed_lane_nobody_handed_in() {
    let w = World::cases("p18", json!([["own", true, []]]));
    let lane = w.makes("forgotten", &[("a", Some("1"))]);
    git(&lane, &["push", "-q", "origin", "forgotten"]).unwrap();
    let tip = git(&lane, &["rev-parse", "HEAD"]).unwrap();
    let _e = w.stands(few(), json!({}));
    let agrees = w.by_hand("cy", &["read", "shop", &tip]).1;
    // The answer to the word itself finds nobody: it stands once in what the process says, and nowhere on the page.
    let found = || {
        let page = w.by_hand("ann", &["heads", "shop"]).1 + &w.by_hand("ann", &["unread", "shop"]).1 + &fs::read_to_string(w.0.join("said")).unwrap_or_default();
        page.lines().find(|l| (l.contains("forgotten") || l.contains(&tip[..10])) && !l.contains(" has read ") && !l.contains("is not the newest commit of")).map(|l| l.chars().take(200).collect::<String>())
    };
    w.until(30, |_| found().is_some());
    let line = found();
    case("18", "a finished lane is pushed, another family's word on it is asked for, and nobody hands it in", format!("the word of the other family: {}; found in 30 s: {line:?}", agrees.lines().next().unwrap_or("none").chars().take(160).collect::<String>()), line.is_some());
}

#[test]
fn planted_19_a_project_switched_off_says_so() {
    let w = World::cases("p19", json!([["own", true, []]]));
    let engine = w.stands(few(), json!({}));
    w.lands("good", &[("a", Some("1"))]);
    drop(engine);
    let at = w.0.join("fleet/_global/settings.json");
    let mut settings: Value = serde_json::from_str(&fs::read_to_string(&at).unwrap()).unwrap();
    settings["land.next.on"] = json!([]);
    fs::write(&at, settings.to_string()).unwrap();
    let row = json!({"ts": "2026-12-23T20:00:00Z", "product": "fleet", "op": "set", "key": "land.next.on", "change": [["shop"], []], "who": "dee", "why": "planted", "until": "2026-12-24T08:00:00Z", "project": null});
    fs::write(w.0.join("fleet/_global/settings-changes.jsonl"), format!("{row}\n")).unwrap();
    w.makes("late", &[("b", Some("1"))]);
    let page = w.by_hand("ann", &["heads", "shop"]).1;
    let told = w.ask(&w.duty(), "ann", "late", &["enter"]).1;
    let says = |t: &str| t.lines().any(|l| l.contains("dee") && l.contains("12-24"));
    case("19", "a project is switched off by dee until 12-24", format!("the page names who and until when: {}; its first line: {}; who hands in hears: {}", says(&page), page.lines().next().unwrap_or("nothing").chars().take(120).collect::<String>(), told.chars().take(200).collect::<String>()), says(&page));
}

#[test]
fn planted_10_both_halves() {
    for n in 0..3 {
        let w = World::cases(&format!("p10-{n}"), json!([["one", true, [["p1", "p2"]]], ["two", true, [["p1", "p2"], ["y"]]]]));
        w.opens();
        let _e = w.stands(few(), json!({}));
        w.lands("good", &[("a", Some("1"))]);
        w.until(10, |_| w.answers("two").0 > 0);
        w.flag("mute", Some(""));
        w.lands("first-half", &[("p1", Some("1"))]);
        w.lands("own-cause", &[("y", Some("1"))]);
        w.flag("mute", None);
        w.lands("second-half", &[("p2", Some("1"))]);
        w.until(60, |_| w.judged().len() >= 2);
        w.rounds(6);
        let (out, only) = (w.judged(), w.names_only());
        case(&format!("10.{}", n + 1), "two tests red by one pair, one of them by a cause of its own too", format!("{}: {out:?}, taken out: {}", if only { "names only, named" } else { "out" }, w.out().len()), (!only || w.out().is_empty()) && !(out.contains(&"first-half".into()) && out.contains(&"second-half".into())) && out.contains(&"own-cause".into()));
    }
}

impl World {
    /// A change with a danger, read by another family.
    fn lands_read(&self, name: &str, files: &[(&str, Option<&str>)]) {
        let lane = self.makes(name, files);
        let tip = git(&lane, &["rev-parse", "HEAD"]).unwrap();
        self.enters(&lane);
        self.by_hand("cy", &["read", "shop", &tip]);
        let (done, said) = self.enters(&lane);
        assert!(done, "{name}: {said}");
    }
    /// The last word of the hunts: how each ended, and who is said to stay.
    fn ends(&self) -> Vec<String> {
        self.entries().iter().filter_map(|e| match &e.event {
            Event::Hunted { end, .. } => Some(format!("{end:?}")),
            Event::Stays { change, .. } => Some(format!("{} stays", change.0)),
            _ => None,
        }).collect()
    }
    fn has(&self, f: &str) -> bool {
        git(&self.0.join("shop.git"), &["ls-tree", "--name-only", "main"]).unwrap().lines().any(|l| l == f)
    }
}

/// What deletes data or migrates one way goes out on a person's word only, and nobody who stands beside it pays for it.
#[test]
fn planted_20a_a_danger_in_the_fall() {
    for (n, guilty, on_top) in [("20a.1", "drop.sql", None), ("20a.2", "migrate.sql", None), ("20a.3", "x", Some("drop.sql")), ("20a.4", "x", Some("migrate.sql")), ("20a.5", "x", Some("drop.sql"))] {
        let w = World::cases(&format!("p{n}"), json!([["own", true, [["x"]]]]));
        w.opens();
        let _e = w.stands(few(), json!({}));
        w.lands("good", &[("a", Some("1"))]);
        w.until(10, |_| w.answers("own").0 > 0);
        w.flag("mute", Some(""));
        w.lands_read("guilty", &[("x", Some("1")), (guilty, Some("1")), ("app.py", Some("one = 2\n"))]);
        w.lands_read("on-top", &[("app.py", Some("one = 3\n")), (on_top.unwrap_or("z"), Some("1"))]);
        // The newest of the group carries no danger, and is the first that would go.
        if n == "20a.5" {
            w.lands("top-too", &[("app.py", Some("one = 4\n"))]);
        }
        w.flag("mute", None);
        w.until(60, |_| !w.ends().is_empty() || !w.out().is_empty());
        w.rounds(8);
        let (out, ends) = (w.out(), w.ends());
        let seen = format!("taken out: {out:?}; the hunts ended: {:?}; the innocent one is on main: {}", ends.last(), w.has(on_top.unwrap_or("z")));
        case(n, &format!("a red test proves a change guilty, {} carries {}, a later change stands on it", if on_top.is_some() { "the later one" } else { "it" }, on_top.unwrap_or(guilty)), seen, out.is_empty() && !ends.is_empty());
    }
}

/// The name of a change is its branch: after it went out, the cure lands under the same name.
#[test]
fn planted_20b_the_cure_lands_under_the_same_name() {
    for n in 1..=3 {
        let w = World::cases(&format!("p20b-{n}"), json!([["own", true, [["x"]]]]));
        w.opens();
        let _e = w.stands(few(), json!({}));
        w.lands("good", &[("a", Some("1"))]);
        w.until(10, |_| w.answers("own").0 > 0);
        w.flag("own.slow", Some("1.5"));
        w.lands("bad", &[("x", Some("1"))]);
        // The hunt is at its second or third asking when a person is quicker.
        w.until(60, |_| w.answers("own").1 > n);
        let went = w.by_hand("dee", &["undo", "shop", "bad", "seen", "by", "eye"]);
        let lane = w.0.join("bad");
        fs::remove_file(lane.join("x")).unwrap();
        fs::write(lane.join("y"), "1").unwrap();
        git(&lane, &["add", "-A"]).unwrap();
        git(&lane, &["commit", "-q", "-m", "the cure"]).unwrap();
        let cured = w.enters(&lane);
        w.rounds(6);
        w.flag("own.slow", None);
        w.rounds(6);
        let on = |e: &fleetd_land::log::Entry| if let Event::Landed(l) = &e.event { Some(format!("{}{}", l.change.0.chars().take(8).collect::<String>(), if l.undoes.is_some() { " (a take-out)" } else { "" })) } else { None };
        let line: Vec<String> = w.entries().iter().filter_map(on).collect();
        case(&format!("20b.{n}"), "a guilty change is taken out by hand in the middle of its hunt, and its cure lands under the same name", format!("undo: {}, cure in: {}; landings: {line:?}; the cure is on main: {}", went.0, cured.0, w.has("y")), went.0 && cured.0 && w.has("y") && !w.has("x"));
    }
}

/// A box is one box, by its job or by its warm room.
#[test]
fn planted_20c_one_sick_box_of_two_names() {
    let w = World::cases("p20c", json!([["own", true, []]]));
    w.opens();
    let _e = w.stands(few(), json!({}));
    w.lands("good", &[("a", Some("1"))]);
    w.until(10, |_| w.answers("own").0 > 0);
    w.flag("churn", Some(""));
    w.flag("sick", Some(""));
    w.lands("harmless", &[("b", Some("1"))]);
    w.until(60, |_| !w.ends().is_empty() || !w.judged().is_empty());
    w.rounds(8);
    let mut boxes: Vec<String> = w.entries().iter().filter_map(|e| if let Event::Answered(p) = &e.event { (p.answer == Answer::Failed).then(|| p.runner.clone()) } else { None }).collect();
    boxes.sort();
    boxes.dedup();
    case("20c", "one box can not stand a harmless change; it answers as one and as rooms:one", format!("red on {boxes:?}; named or out: {:?}; the hunts ended: {:?}", w.judged(), w.ends().last()), w.judged().is_empty() && !w.ends().is_empty());
}

/// The newer half of a pair broke main. When it does not come out alone, the older half does not go in its place.
#[test]
fn planted_20d_the_newer_half_clashes() {
    let w = World::cases("p20d", json!([["pair", true, [["p1", "p2"]]]]));
    w.opens();
    let _e = w.stands(few(), json!({}));
    w.lands("good", &[("a", Some("1"))]);
    w.until(10, |_| w.answers("pair").0 > 0);
    w.flag("mute", Some(""));
    w.lands("older-half", &[("p1", Some("1"))]);
    w.lands("newer-half", &[("p2", Some("1")), ("app.py", Some("one = 2\n"))]);
    w.lands("on-top", &[("app.py", Some("one = 3\n"))]);
    w.flag("mute", None);
    w.until(60, |_| !w.ends().is_empty() || !w.judged().is_empty());
    w.rounds(8);
    let judged = w.judged();
    case("20d", "a pair, and a later change stands on its newer half", format!("named or out: {judged:?}; the hunts ended: {:?}", w.ends().last()), !judged.contains(&"older-half".into()) && !w.ends().is_empty());
}

/// Who watches is told of what is owed, and of nothing that is settled.
#[test]
fn planted_20e_what_is_settled_is_told_no_more() {
    let heads = |w: &World| w.by_hand("cy", &["heads", "shop"]).1;
    let w = World::cases("p20e-1", json!([["old", true, []], ["own", true, [["x"]], "t-new"]]));
    w.opens();
    let mut out = few();
    out["tests_at"] = json!(["t-*"]);
    let e = w.stands(out, json!({}));
    w.lands("good", &[("a", Some("1"))]);
    w.until(10, |_| w.answers("old").0 > 0);
    w.lands("brings", &[("t-new", Some("1")), ("x", Some("1"))]);
    w.until(60, |_| !w.out().is_empty());
    w.rounds(8);
    // The name waits for its judge, and that a danger has lost its test is said for a day.
    let told: Vec<String> = heads(&w).lines().filter(|l| l.contains("app t.py own") && !l.starts_with("FOUND") && !l.contains("no longer names a danger")).map(|l| l.chars().take(120).collect()).collect();
    case("20e.1", "a change brought its own red test and went out, and the test with it", format!("out: {:?}; still told: {told:?}", w.out()), !w.out().is_empty() && told.is_empty());
    drop(e);
    let w = World::cases("p20e-2", json!([["own", true, [["x"]]]]));
    w.opens();
    let _e = w.stands(few(), json!({"engine": {"fall_with": 0}}));
    w.lands("good", &[("a", Some("1"))]);
    w.until(10, |_| w.answers("own").0 > 0);
    w.flag("mute", Some(""));
    w.lands("guilty", &[("x", Some("1")), ("app.py", Some("one = 2\n"))]);
    w.lands("on-top", &[("app.py", Some("one = 3\n"))]);
    w.flag("mute", None);
    let stayed = w.until(60, |_| w.ends().iter().any(|e| e == "guilty stays"));
    let green = w.answers("own").0;
    let head = w.lands("mends", &[("x", None)]);
    w.until(60, |_| w.answers("own").0 > green);
    let whole = w.until(30, |r| moves(r).iter().any(|(of, without)| *of == head && *without == 0));
    let told: Vec<String> = heads(&w).lines().filter(|l| l.contains("guilty")).map(|l| l.chars().take(160).collect()).collect();
    case("20e.2", "a guilty change that could not go out was mended on top of main", format!("it was said to stay: {stayed}; live follows main whole after the cure: {whole}; still told: {told:?}"), stayed && whole && told.is_empty());
}

/// A name counts towards the way out only when it is proven: one red alone finds nobody.
#[test]
fn planted_20f_a_suspect_that_is_not_proven_is_not_found() {
    let w = World::cases("p20f", json!([["own", true, [["x"]]]]));
    let mut out = few();
    out["apart_ms"] = 60_000.into();
    let _e = w.stands(out, json!({}));
    w.lands("good", &[("a", Some("1"))]);
    w.until(10, |_| w.answers("own").0 > 0);
    w.lands("bad", &[("x", Some("1"))]);
    w.until(40, |_| !w.ends().is_empty());
    w.rounds(4);
    let found = fs::read_to_string(log_of(&w.0.join("fleet"), "shop")).unwrap().matches("{\"found\":").count();
    case("20f", "a change is red at one time only, so its guilt is not proven yet", format!("the hunts ended: {:?}; rows that say it was found: {found}", w.ends()), found == 0 && !w.ends().is_empty());
}

/// The tests whose hunt searched among the suspects. One that asked only whether what is known holds for it too, or whether the
/// newest head passes by now, did not.
fn searched(w: &World) -> std::collections::BTreeSet<String> {
    let said = fs::read_to_string(w.0.join("said")).unwrap_or_default();
    let cured = |t: &str| w.entries().iter().all(|e| !matches!(&e.event, Event::Hunted { test, end, .. } if <[String; 3]>::from(test.clone())[2] == t && *end != fleetd_land::log::Ending::Cured));
    said.lines().filter_map(|l| l.split_once(": searches among ")?.0.rsplit(' ').next().map(str::to_owned)).filter(|t| !cured(t)).collect()
}

/// With SAID=1 what the engine said of its hunts, for whoever looks into a case.
fn told(w: &World) {
    if std::env::var_os("SAID").is_some() {
        let said = fs::read_to_string(w.0.join("said")).unwrap_or_default();
        said.lines().filter(|l| l.contains("hunt") && !l.contains("NAMES ONLY")).take(80).for_each(|l| println!("CASE said {}", l.chars().take(300).collect::<String>()));
        w.by_hand("cy", &["heads", "shop"]).1.lines().take(40).for_each(|l| println!("CASE heads {}", l.chars().take(300).collect::<String>()));
        for e in w.entries().iter().rev().filter(|e| matches!(&e.event, Event::Beat { part, .. } if part == "take_out")).take(4) {
            println!("CASE beat {:?}", e.event);
        }
        for n in ["t01", "t02"] {
            let mut shown = 0;
            for e in w.entries().iter().rev() {
                e.event.for_each_proof(|p| {
                    if shown < 12 && matches!(&p.check, Check::Test(t) if <[String; 3]>::from(t.clone())[2] == n) {
                        println!("CASE row {n} {} {:?} at {} on {} {}", e.at_ms % 1_000_000, p.answer, p.place.commit, p.runner, p.job);
                        shown += 1;
                    }
                });
            }
        }
    }
}

/// When each hunt ended, in tenths of a second after the last change landed.
fn ended(w: &World) -> String {
    let rows = w.entries();
    let from = rows.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { l.undoes.is_none().then_some(e.at_ms) } else { None }).unwrap_or(0);
    let one = |e: &fleetd_land::log::Entry| if let Event::Hunted { test, end, .. } = &e.event { Some(format!("{} {} {end:?}", e.at_ms.saturating_sub(from) / 100, <[String; 3]>::from(test.clone())[2])) } else { None };
    rows.iter().filter_map(one).collect::<Vec<_>>().join(", ")
}

/// Whom the last hunt of each test named.
fn blamed(w: &World) -> std::collections::BTreeMap<String, String> {
    w.entries().iter().filter_map(|e| if let Event::Hunted { test, guilty: Some(c), .. } = &e.event { Some((<[String; 3]>::from(test.clone())[2].clone(), c.0.clone())) } else { None }).collect()
}

/// Eleven tests of one part, first red on one head since one green one. The breaks land while nobody is asked.
fn eleven(tag: &str, breaks: impl Fn(usize) -> &'static str, opens: bool) -> (World, Stands) {
    let tests: Vec<Value> = (1..=11).map(|n| json!([format!("t{n:02}"), true, [[breaks(n)]]])).collect();
    let w = World::cases(tag, json!(tests));
    if opens {
        w.opens();
    }
    let e = w.stands(few(), json!({}));
    w.lands("good", &[("a", Some("1"))]);
    w.until(20, |_| (1..=11).all(|n| w.answers(&format!("t{n:02}")).0 > 0));
    // As in a crate, each test reads every file: no pass moves on by itself, and all have one span.
    w.flag("churn", Some(""));
    w.flag("mute", Some(""));
    for n in 1..=9 {
        let breaks = match n { 3 => "x", 7 => "y", _ => "" };
        let own = format!("i{n}");
        w.lands(&if breaks.is_empty() { format!("fine-{n}") } else { format!("bad-{breaks}") }, &[(if breaks.is_empty() { &own } else { breaks }, Some("1"))]);
    }
    // The runner is at the newest head by now, and comes to no older one; what is unanswered there it asks on the next.
    w.rounds(3);
    w.flag("mute", None);
    w.lands("fine-10", &[("i10", Some("1"))]);
    (w, e)
}

/// Today's real case: eleven reds of one part, and one change behind all of them.
#[test]
fn planted_21a_one_cause_is_one_hunt() {
    let (w, _e) = eleven("p21a", |_| "x", false);
    w.until(120, |_| blamed(&w).len() == 11);
    let (names, searched) = (blamed(&w), searched(&w));
    told(&w);
    let right = names.len() == 11 && names.values().all(|c| c == "bad-x") && searched.len() == 1;
    case("21a", "eleven reds with one cause; an engine that only names", format!("named: {names:?}; searched for: {searched:?}; hunts ended: {}", ended(&w)), right);

    let (w, _e) = eleven("p21b", |_| "x", true);
    w.until(120, |_| !w.out().is_empty());
    w.rounds(8);
    let (out, searched) = (w.out(), self::searched(&w));
    case("21b", "eleven reds with one cause; an engine that takes out", format!("out: {out:?}; searched for: {searched:?}; hunts ended: {}", ended(&w)), out == ["bad-x"] && searched.len() == 1);
}

/// One round that gives no clear answer sends a red to a search of its own, so there can be a third.
#[test]
fn planted_21c_two_causes_are_two_hunts() {
    let (w, _e) = eleven("p21c", |n| if n % 2 == 0 { "x" } else { "y" }, false);
    let of = |n: usize| if n % 2 == 0 { "bad-x" } else { "bad-y" };
    let right = |names: &std::collections::BTreeMap<String, String>| (1..=11).all(|n| names.get(&format!("t{n:02}")).is_some_and(|c| c == of(n)));
    w.until(120, |_| right(&blamed(&w)));
    let (names, searched) = (blamed(&w), searched(&w));
    told(&w);
    case("21c", "eleven reds with one span and two causes; an engine that only names", format!("named: {names:?}; searched for: {searched:?}; hunts ended: {}", ended(&w)), right(&names) && (2..4).contains(&searched.len()));

    let (w, _e) = eleven("p21d", |n| if n % 2 == 0 { "x" } else { "y" }, true);
    w.until(120, |_| w.out().len() == 2);
    w.rounds(8);
    let (mut out, searched) = (w.out(), self::searched(&w));
    out.sort();
    case("21d", "eleven reds with one span and two causes; an engine that takes out", format!("out: {out:?}; searched for: {searched:?}; hunts ended: {}", ended(&w)), out == ["bad-x", "bad-y"] && searched.len() <= 2);
}
