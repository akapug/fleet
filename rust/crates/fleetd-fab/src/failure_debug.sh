# bash -c inside the job's sandbox. Keep the original output streaming to fd 3;
# capture only the first test selector and the test command's status, not its log.
set +e
bin=$1 cap=$2 deadline=$3
# From reds_first.rs, each empty for none: the command of the tests that were red in the lane's last run and that job's id,
# the names of the one cargo test asked for, and whether its log will hold cargo's whole count of them.
reds=$4 from=$5 asked=$6 counted=$7
shift 7
for tool in tee awk timeout head; do type -P "$tool" >/dev/null || exec "$@"; done
# Runs a command and says what its log showed.
watch() {
exec 3>&1
summary=$(
    "$@" 3>&- 2>&1 | tee -p >(LC_ALL=C awk '
        { sub(/\r$/, ""); gsub(/\033\[[0-9;]*m/, "") }
        # The verdict of the runner itself: a pipe or a later command can hide its exit. Read to the end for it.
        /^test result: FAILED|^error: test failed|^FAIL(\t|$)|^FAILED \(|(^|[ =])[1-9][0-9]* failed([ ,]|$)/ { red=1 }
        # Every red target with its red tests: the closing list, else the verdict lines, and only when the runner counts as many.
        /^ *Running .*\([^ ()]+\)$|^ *Doc-tests / { split("", seen); some=0; split("", list); several=0 }
        /^test [^ ]+ (- should panic )?\.\.\. FAILED$/ { if (!($2 in seen)) { seen[$2]; some++ } }
        /^failures:$/ { listing=1; split("", list); several=0 }
        listing && /^    [^ ]+$/ { if (!($1 in list)) { list[$1]; several++ } }
        !/^$|^    [^ ]+$|^failures:$/ { listing=0 }
        /^test result: [a-zA-Z]+\. [0-9]+ passed; [0-9]+ failed/ { passed+=$4; failed=$6; tests="" }
        /^running [0-9]+ tests?$/ { started+=$2; told=1 }
        /^test result: [a-zA-Z]+\. [0-9]+ passed; [0-9]+ failed; [0-9]+ ignored/ { ended+=$4+$6+$8; told=1 }
        /^test result: FAILED/ {
            if (several == failed) for (test in list) tests=tests " " test
            else if (some == failed) for (test in seen) tests=tests " " test
            if (tests ~ /[^A-Za-z0-9_: ]/) tests=""
            split("", seen); some=0; split("", list); several=0
        }
        /^error: test failed, to rerun pass `[^`]+`$/ { split($0, part, "`"); again=again "target:" part[2] "|" tests "\n"; tests="" }
        /^test result: ok|^ok  ?\t|^OK( |$)|(^|=| )[0-9]+ passed([ ,]|$)/ { green=1 }
        done { next }
        # Cargo names each test binary as it starts it; the last before a failure is the one that failed.
        name == "" && /^ *Running .*\([^ ()]+\)$/ { exe=$NF; exe=substr(exe, 2, length(exe)-2) }
        # Cargo refused the command itself: no test of it ran.
        name == "" && refused == "" && /^error: no test target named `[A-Za-z0-9_-]+`( in `[A-Za-z0-9_-]+` package)?/ {
            split($0, part, "`"); refused=part[2] " " part[4]
        }
        /^error: could not compile / { unbuilt=1 }
        name == "" && refused == "" && /^error: could not find `Cargo\.toml` in / { refused="Cargo.toml" }
        # The go tool die() prints one of these two (GOROOT src/cmd/go/internal/modload/init.go:663 and :668); the first
        # only when an alt config (.git, .hg, .svn) sits above, the second when none does. No apostrophe here: the awk
        # program stands in a single quoted shell word.
        name == "" && refused == "" && /^go: (cannot find main module|go\.mod file not found in current directory)/ { refused="go.mod" }
        # A pattern that matched no package: go warns and ends 0 with no test of it (search.go:349 WarnUnmatched).
        name == "" && /^go: warning: .* matched no packages$/ { empty=1 }
        # Go names the package after all its failures. Keep the first test
        # through the standalone FAIL; EOF before the summary leaves it bare.
        name != "" {
            if (!/^FAIL\t[^\t]+\t/) next
            split($0, summary, /\t/)
            name=summary[2] "::" name
            done=1
            next
        }
        # unittest prints module.Class[.method]. Use the method frame for
        # the file (__main__ is not a path); never fall through to a later test.
        /^(FAIL|ERROR): [^ ]+ \([^)]+\)/ {
            if (method != "" || $2 !~ /^[A-Za-z_][A-Za-z0-9_]*$/ || $3 !~ /^\([A-Za-z0-9_.]+\)$/) { done=1; next }
            if ($3 ~ /^\(unittest\.loader\._FailedTest[.)]/) { done=1; next }
            method=$2
            n=split(substr($3, 2, length($3)-2), parts, /\./)
            class=parts[n] == method ? parts[n-1] : parts[n]
            if (class !~ /^[A-Za-z_][A-Za-z0-9_]*$/) { method=""; done=1 }
            next
        }
        method != "" {
            if (/^=+$/) { done=1; next }
            if ($1 != "File" || $2 !~ /^"[^" ]+\.py",$/ || $5 != "in" || $6 != method) next
            file=substr($2, 2, length($2)-3)
            root=ENVIRON["PWD"] "/"
            if (index(file, root) == 1) file=substr(file, length(root)+1)
            else if (file ~ /^\//) sub(/^.*\//, "", file)
            sub(/^\.\//, "", file)
            if (file ~ /^[A-Za-z0-9_][A-Za-z0-9_.\/-]*\.py$/) name=file "::" class "::" method
            done=1
            next
        }
        /^test [^ ]+ \.\.\. FAILED$/ { name=$2 }
        /^[^ ]+ --- FAILED$/ { name=$1 }
        # A filter in the job can keep only the header of a captured panic or the closing list, and --nocapture prints
        # the verdict on a line of its own.
        /^---- [^ ]+ stdout ----$/ { name=$2 }
        /^test [^ ]+ \.\.\. *$/ { pending=$2; next }
        /^ok$/ { pending="" }
        /^FAILED$/ { name=pending }
        /^failures:$/ { listed=1; next }
        listed && /^    [^ ]+$/ { name=$1 }
        !/^$/ { listed=0 }
        /^--- FAIL: Test/ { name=$3; next }
        /^FAILED [^ ]+\.py::/ { name=substr($0, 8); sub(/ - .*/, "", name) }
        # A header alone names the test by its thread; a passing test shows its panics only with --nocapture.
        panicker == "" && /thread \047[^\047 ]+::[^\047 ]+\047 .*panicked at / { panicker=$0; sub(/.*thread \047/, "", panicker); sub(/\047.*/, "", panicker) }
        # vitest: FAIL, its project if it has one, then "file > suite > title"; a file that did not load is named twice.
        /^ *FAIL +([^ ]+ +)?[^ ]+\.(test|spec)\.[a-z]+( |$)/ {
            title=$0
            sub(/^ *FAIL +/, "", title)
            if (title !~ /^[^ ]+\.(test|spec)\./) sub(/^[^ ]+ +/, "", title)
            sub(/ \[ .*/, "", title)
            name=title
        }
        name != "" { done=1 }
        END {
            if (name == "" && red && !method) name=panicker
            if (name == "" && refused != "") print "refused:" refused
            if (green) print "green:1"
            if (unbuilt) print "unbuilt:1"
            if (empty) print "empty:1"
            if (told) print "ran:" (started > ended ? started : ended)
            # danger: a run where NOTHING passed (a planted red, one test, no others) had passed=0, and awk reads 0 as
            # false, so the whole rerun line was dropped. The line is what the next run owes; a red with no green beside
            # it owes it most. Keep it whenever the parser gathered it, and only the size bound stands.
            if (length(again) <= 65536) printf "%s", again
            if (length(name) <= 512 && name !~ /\.\.\// && (name == title && name !~ /[[:cntrl:]]/ && name ~ /^[A-Za-z0-9_]/ || name ~ /^[a-zA-Z0-9_][a-zA-Z0-9_:.\/-]*(\[[a-zA-Z0-9_:. =,\/-]+\])?$/ && name !~ /\.\./)) {
                print "id:" name
                if (red || !green) print "red:1"
                if (length(exe) <= 1024 && exe ~ /^[A-Za-z0-9_.\/][A-Za-z0-9_.\/+-]*$/) print "exe:" exe
            }
        }
    ') >&3
    printf 'rc:%s\n' "${PIPESTATUS[0]}"
)
exec 3>&-
# The parser and the command may finish in either order. Never evaluate log text.
id='' exe='' red='' green='' refused='' ran='' unbuilt='' empty='' targets=()
while IFS= read -r item; do
    case $item in rc:*) rc=${item#rc:};; id:*) id=${item#id:};; exe:*) exe=${item#exe:};; red:*) red=1;; green:*) green=1;; ran:*) ran=${item#ran:};; unbuilt:*) unbuilt=1;; empty:*) empty=1;; refused:*) refused=${item#refused:};; target:*) targets+=("${item#target:}");; esac
done <<< "$summary"
}
# The test names that stand nowhere in this tree's Rust sources, neither in a file's text nor in its path: cargo would build and
# run none. A name can also be put together by a macro; then, and when a look fails, nothing is said.
unknown_names() {
    local name part gone='' look=(--include='*.rs' --exclude-dir=target --exclude-dir=.git)
    for name in $asked; do
        for part in ${name//::/ }; do
            timeout 10 grep -rqF "${look[@]}" -- "$part" . 2>/dev/null
            case $? in 0) continue;; 1) ;; *) return;; esac
            [[ -z $(timeout 10 find . \( -name target -o -name .git \) -prune -o -path "*${part//_/[_-]}*" -print -quit 2>&1) ]] || continue
            gone+=" $name"
            break
        done
    done
    [[ -n $gone ]] || return
    timeout 10 grep -rqE "${look[@]}" --exclude-dir=vendor --include=Cargo.toml -- '\b(paste!|rstest\b|test_case\b|concat_idents!|seq!)' . 2>/dev/null
    [[ $? == 1 ]] && printf '%s' "${gone# }"
}
if [[ -n $asked ]]; then
    gone=$(unknown_names)
    if [[ -n $gone && $gone == "$asked" ]]; then
        printf '[fab.test.command] not built, FAILED: no Rust source here has a test named %s. Look for its name now: git grep "fn "\n' "${gone// /, }"
        exit 101
    elif [[ -n $gone ]]; then
        printf '[fab.test.command] no Rust source here has a test named %s; the other names run\n' "${gone// /, }"
    fi
fi
ended=''
if [[ -n $reds ]]; then
    printf '[fab.test.reds_first] first the tests that were red in this lane before (%s); once they are green, all that was asked\n' "$from"
    watch bash -c "$reds"
    # A command cargo refused (a target renamed since) says nothing of the tests.
    if [[ $rc != 0 && -n $id ]]; then ended='still red'
    elif [[ $rc != 0 && -n $unbuilt ]]; then ended='not built'
    fi
fi
if [[ -n $ended ]]; then set -- bash -c "$reds"; else watch "$@"; fi
# The one command that runs only the red tests again. A command that runs none of them would look green, so every name is
# the runner's own, whole and with --exact, and what decides whether a test exists or is ignored comes along from the job's
# command; where that is not certain there is no line. The line keeps the form of the job itself: a `cd` into a folder that
# holds a manifest comes along, and the manifest then fits that folder.
red_again() {
    local -a words; local word item last='' at=0 sets=0 manifest='' cd='' cargo_seen=0 flags='' ignored='' left='' first='' all='' named=0 packages=() keys=() hint package key tests test run
    local -A in_key=() tests_of=() has=()
    word=" $* " word=${word//[\'\"()\{\}]/ } word=${word//[;&|$'\n']/ ; }
    read -r -d '' -a words <<< "$word"
    # at: 1 among cargo's words, 2 among the test binary's.
    for word in "${words[@]}"; do
        case $last in
            -p|--package) packages+=("$word");;
            --manifest-path) [[ -z $manifest && -f $word ]] && manifest=$word;;
            # A cd before any cargo stands over every run: the line keeps it, and the manifest fits the folder.
            cd) if [[ -f $word/Cargo.toml ]]; then
                    [[ -z $manifest ]] && manifest=${word%/}/Cargo.toml
                    (( !cargo_seen )) && [[ $word =~ ^[A-Za-z0-9_./-]*$ ]] && cd=${word%/}
                fi;;
            --features|--profile|--target) [[ $flags == *" $last $word"* ]] || flags+=" $last $word";;
            -F) (( at == 1 )) && flags+=" -F $word";;
        esac
        case $word in
            ';') at=0 sets=0;;
            test) [[ $last == cargo || $last == +* ]] && at=1;;
            --) (( at )) && at=2;;
            # The tests may need what the command sets for them.
            export) sets=2;;
            CARGO_*) ;;
            [A-Za-z_]*=*) (( sets == 2 )) && return; sets=1;;
            cargo) cargo_seen=1; (( sets == 1 )) && return;;
            --package=*|--manifest-path=*)
                [[ $word == --package=* ]] && packages+=("${word#*=}")
                [[ $word == --manifest-path=* && -z $manifest && -f ${word#*=} ]] && manifest=${word#*=};;
            --features=*|--profile=*|--target=*|--release|--all-features|--no-default-features) [[ "$flags " == *" $word "* ]] || flags+=" $word";;
            --ignored|--include-ignored) (( at == 2 )) && ignored=' --include-ignored';;
        esac
        last=$word
    done
    [[ $flags =~ ^[A-Za-z0-9_\ =,./-]*$ && $manifest =~ ^[A-Za-z0-9_./-]*$ ]] || return
    if [[ -z $manifest && ! -f Cargo.toml ]]; then
        for word in */Cargo.toml; do [[ -f $word ]] && manifest=$word && break; done
    fi
    # The line keeps the job's own cd; the manifest then fits the folder it stands in.
    [[ -n $cd && $manifest == "$cd/"* ]] && manifest=${manifest#"$cd"/}
    [[ $manifest == Cargo.toml ]] && manifest=''
    for item in "${targets[@]}"; do
        hint=${item%%|*} tests=${item#*|} package=''
        [[ $hint =~ ^(-p\ ([A-Za-z0-9_-]+)\ )?(--lib|--(test|bin|bench|example)\ [A-Za-z0-9_-]+)$ ]] || { left+=", $hint"; continue; }
        package=${BASH_REMATCH[2]} key=${BASH_REMATCH[3]}
        [[ -n $tests || "${in_key[$key]-} " != *" ${package:+-p $package }"* ]] || continue
        # A red test can print the red run of a cargo it started itself: a package the command does not name.
        if [[ -n $package && ${#packages[@]} -gt 0 ]]; then
            # shellcheck disable=SC2053 # cargo takes a pattern here
            for word in "${packages[@]}"; do [[ $package == $word ]] && break; done
            # shellcheck disable=SC2053
            [[ $package == $word ]] || continue
        fi
        [[ -n $tests ]] || { left+=", $hint"; continue; }
        [[ -n ${in_key[$key]+x} ]] || { keys+=("$key"); in_key[$key]=''; }
        [[ -z $package || "${in_key[$key]} " == *" -p $package "* ]] || in_key[$key]+=" -p $package"
        for test in $tests; do
            [[ -z ${has[$key $test]+x} ]] || continue
            has[$key $test]=1 tests_of[$key]+=" $test" named=$((named + 1))
            (( named <= 3 )) && first+=", $test"
        done
    done
    (( named )) || return
    if (( named > 12 )); then
        printf '\n[fab.test.command] %s tests are red: %s and %s more\n' "$named" "${first#, }" "$((named - 3))"
        return
    fi
    for key in "${keys[@]}"; do
        run="cargo test${manifest:+ --manifest-path $manifest}$flags${in_key[$key]} $key -- --exact$ignored${tests_of[$key]}"
        all+="${all:+ && }$run"
    done
    (( ${#keys[@]} > 1 )) && all="sh -c '$all'"
    all="${cd:+cd $cd && }$all"
    printf '\n[fab.test.command] only the red again, the landing runs the rest behind main: fab test --repo . -- %s\n' "$all"
    [[ -z $left ]] || printf '[fab.test.command] also red, its tests are not named in this log: %s\n' "${left#, }"
}
# A test named with --exact whose name is gone (a repair renamed it) or not whole runs nothing, and cargo is green
# all the same.
exact_names_ran() {
    local -a words; local word last='' at=0 exact=''; local -A names=()
    word=" $* " word=${word//[\'\"()\{\}]/ } word=${word//[;&|$'\n']/ ; }
    read -r -d '' -a words <<< "$word"
    for word in "${words[@]}"; do
        case $word in
            ';') at=0;;
            test) [[ $last == cargo || $last == +* ]] && at=1;;
            --) (( at )) && at=2;;
            --exact) (( at == 2 )) && exact=1;;
            *) (( at == 2 )) && [[ $word =~ ^[A-Za-z_][A-Za-z0-9_:]*$ && ! $last =~ ^(--skip|--color|--format|--logfile|-Z)$ ]] && names[$word]=1;;
        esac
        last=$word
    done
    [[ -z $exact || -z $ran ]] || (( ran >= ${#names[@]} )) ||
        printf '\n[fab.test.command] green, but %s of the %s tests named with --exact ran: a name that is gone, moved or not whole runs nothing\n' "$ran" "${#names[@]}"
}
# A named failure counts whatever the command's exit, unless the runner's own verdict is green. The exit stays as it was.
if [[ -n $id && ( $rc != 0 || -n $red ) ]]; then
    printf '\n[fab.test.failure_debug] %s\n' "$id"
    # Never extend the attempt. Leave a second for the worker to publish its exit.
    left=$((deadline - ${EPOCHSECONDS:-$deadline} - 1))
    if [[ -z $bin ]]; then
        printf 'pa debug: left out: this job is a program%ss own pass. By hand: pa debug --test %q\n' "'" "$id"
    elif (( left < 1 )); then
        printf 'pa debug: not run: no time left on the job wall\n'
    elif path=$(type -P "$bin"); then
        (( cap <= left )) || cap=$left
        # The tool has a cooperative deadline; enforce it also if the tool hangs. The binary that failed is still there: a
        # debugger that takes it has nothing to build. A tool that answered and was ended late has answered: its last line
        # is not "not stopped".
        code=0 said=$(FAB_FAILED_TEST_EXE=$exe timeout -s KILL "$cap" "$path" --debug-inline --test "$id" --cap-s "$cap" </dev/null 2>/dev/null | head -c 8192; exit "${PIPESTATUS[0]}") || code=$?
        [[ -z $said ]] || printf '%s\n' "$said"
        case $said:$code in *'pa debug: '*) ;; *:124|*:137) printf 'pa debug: not stopped: time limit reached\n';; esac
    else
        printf 'pa debug: not run: %s unavailable on this worker\n' "$bin"
    fi
    [[ -z $bin ]] || red_again "$@"
elif [[ $rc == 0 && $ran == 0 && -n $asked && -n $counted ]]; then
    printf '\n[fab.test.command] green, but NO test ran: none of what was asked has %s in its name\n' "${asked// / or }"
elif [[ $rc == 0 && -n $empty ]]; then
    # Go ended 0 having matched no package: the exit is a verdict on the job, not on any test.
    printf '\n[fab.test.command] go ran no test: the pattern matched no packages, so no test ran and exit 0 proves nothing\n'
elif [[ $rc == 0 && -n $bin ]]; then
    exact_names_ran "$@"
elif [[ ( $rc != 0 || -z $green ) && $refused == Cargo.toml ]]; then
    for at in */Cargo.toml; do
        [[ -f $at ]] || continue
        printf '\n[fab.test.command] cargo ran no test: the manifest here is %s. Add: --manifest-path %s\n' "$at" "$at"
        break
    done
elif [[ ( $rc != 0 || -z $green ) && $refused == go.mod ]]; then
    found=''
    for at in */go.mod; do
        [[ -f $at ]] || continue
        found=$at
        break
    done
    if [[ -n $found ]]; then
        printf '\n[fab.test.command] go ran no test: no go.mod here; run it from the folder that has one: %s\n' "${found%/go.mod}"
    else
        printf '\n[fab.test.command] go ran no test: no go.mod here; run it from the folder that has one\n'
    fi
elif [[ ( $rc != 0 || -z $green ) && -n $refused ]]; then
    # A test file taken into a suite is a module there and no target: say which target holds it now.
    read -r target package <<< "$refused"
    module=${target//-/_} files=$(timeout 10 find . -maxdepth 7 \( -name target -o -name node_modules -o -name .git \) -prune -o -path '*/tests/*.rs' -type f -print 2>/dev/null | sort)
    {
        printf '%s\n' "$files" | timeout 10 xargs -d '\n' -r grep -lE "^[[:space:]]*(pub )?mod $module;" 2>/dev/null
        # A suite whose build script lists its modules (suite_mods.rs) holds every file no other target names.
        while IFS= read -r at; do
            [[ $at == */tests/$module.rs ]] && grep -q suite_mods.rs "${at%/*}/suite.rs" 2>/dev/null && printf '%s\n' "${at%/*}/suite.rs"
        done <<< "$files"
    } | while IFS= read -r at; do
        crate=${at%%/tests/*}
        held=$(sed -n '/^\[package\]/,/^\[[^p]/s/^name *= *"\([A-Za-z0-9_-]*\)".*/\1/p' "$crate/Cargo.toml" 2>/dev/null | head -1)
        # Only a file at the top of tests/ is a target; one further down is a module of some other file.
        [[ -n $held && ( -z $package || $held == "$package" ) && ${at#"$crate/tests/"} != */* ]] || continue
        suite=${at##*/}
        printf '\n[fab.test.command] cargo ran no test: %s is a module of the target %s now. Use: cargo test -p %s --test %s -- %s::\n' \
            "$target" "${suite%.rs}" "$held" "${suite%.rs}" "$module"
        break
    done
fi
[[ -z $ended ]] ||
    printf '\n[fab.test.reds_first] ended here, FAILED: the tests that were red before are %s, so the rest of what was asked did not run. Those run first while red; once they pass, the same ask runs all of it in one job\n' "$ended"
exit "$rc"
