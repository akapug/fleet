# bash -c inside the job's sandbox. Keep the original output streaming to fd 3;
# capture only the first test selector and the test command's status, not its log.
set +e
bin=$1 cap=$2 deadline=$3
# From reds_first.rs, each empty for none: the script that runs a part of what was asked, what the end of the log says of it,
# the names of the one cargo test asked for, and whether its log will hold cargo's whole count of them.
again=$4 say=$5 asked=$6 counted=$7
# The name of the job's cgroup (fab-ATTEMPT.scope); the seconds what the command left behind gets to end by
# itself, and the seconds between its TERM and its KILL.
scope=$8 left_s=$9 kill_s=${10}
shift 10
# Capture the original job command before $again replaces $@ (line 327). The alone run needs the original script to
# scan for VAR=NAME that the job set before its test commands.
job_words=("$@")
for tool in tee awk timeout head; do type -P "$tool" >/dev/null || exec "$@"; done
# A command that ended can leave processes running that hold its output, so no reader of it ever reaches its end.
# Left behind is a process of the job's own cgroup that is neither this shell, above it, nor below it: its parent
# ended. No process outside that cgroup is ever looked at.
_fab_above() {  # REPLY: the parent of $1; fails for a process that is gone or a zombie
    local stat
    { read -r -d '' stat </proc/$1/stat; } 2>/dev/null
    [[ $stat == *') '* ]] || return 1
    stat=${stat##*) }
    [[ $stat != Z* ]] || return 1
    stat=${stat#* }; REPLY=${stat%% *}
}
_fab_look() {  # left: the pids of $1/cgroup.procs that are left behind
    local -A up=()
    local pid p=$$
    while ((p > 0)); do up[$p]=1; _fab_above "$p" || break; p=$REPLY; done
    left=()
    while read -r pid; do
        ((pid > 1)) && [[ -z ${up[$pid]:-} ]] && _fab_above "$pid" || continue
        while ((REPLY > 1 && REPLY != $$)); do _fab_above "$REPLY" || break; done
        ((REPLY == $$)) || left+=("$pid")
    done 2>/dev/null <"$1/cgroup.procs"
}
_fab_scope_dir() {  # REPLY: the folder of the cgroup $2 (/proc/self/cgroup) says this shell is in, if it is the one named $1
    local line
    while read -r line; do
        [[ $line == 0::* && ${line##*/} == "$1" ]] && { REPLY=/sys/fs/cgroup${line#0::}; return 0; }
    done 2>/dev/null <"$2"
    return 1
}
# Where a build's time went, in one line: libraries from the node's cache and compiled, and the three programs that took longest,
# each from its rustc's start (own-builds, the cache wrapper's) to its file's last write, its link from link-waits (fab's cc).
_fab_build_said() {  # $1 what sccache says as it stops; nothing where no compile went to it, as when only a test changed
    local line hits=0 misses=0 avg=0 said='' _
    while read -r line; do
        case $line in
            'Cache hits  '*) hits=${line##* };;
            'Cache misses  '*) misses=${line##* };;
            'Average compiler  '*) line=${line% s}; avg=${line##* };;
        esac
    done <<<"$1"
    [[ $hits$misses =~ ^[0-9]+$ && $avg =~ ^[0-9.]+$ ]] || return 0
    said=$(
        cd -- "${FAB_JOB_SCRATCH:-/nonexistent}" 2>/dev/null && [[ -f own-builds && ! -L own-builds && -f link-waits && ! -L link-waits ]] || exit 0
        outs=()
        while read -r _ _ _ line; do [[ $line != /* ]] || outs+=("$line"); done < <(tail -n 200 link-waits)
        ((${#outs[@]})) || exit 0
        timeout 5 stat -c '%.6Y %n' -- "${outs[@]}" 2>/dev/null | LC_ALL=C awk '
            FILENAME == "own-builds" { from[$2]=$1; pkg[$2]=$3; next }
            FILENAME == "link-waits" { p=$0; sub(/^[^ ]+ [^ ]+ [^ ]+ /, "", p); link[p]=$3; next }
            { p=$0; sub(/^[^ ]+ /, "", p); b=p; sub(/.*\//, "", b); if (p in done || !(b in from) || $1 < link[p]) next
              done[p]=1; t=$1 - from[b]; name=pkg[b]; sub(/-[0-9a-f]+$/, "", b); if (name == "") name=b; if (t >= 2) print t, $1 - link[p], name }' own-builds link-waits - |
            sort -rn | head -n 3 | LC_ALL=C awk '{ printf "; %s took %.0f s, %.0f s of it the link", $3, $1, $2 }'
    )
    ((hits + misses)) || { [[ -z $said ]] || printf '[fab] building: %s\n' "${said#; }"; return 0; }
    printf '[fab] building: %s of %s libraries came from the node'"'"'s cache' "$hits" "$((hits + misses))"
    ((misses == 0)) || LC_ALL=C awk -v n="$misses" -v a="$avg" 'BEGIN { printf ", %d compiled (%.0f s one after another)", n, n * a }'
    printf '%s\n' "$said"
}
_fab_end_left() {
    local dir line pid name i j
    local -a left
    local -A seen=() many=()
    [[ -n $scope ]] && _fab_scope_dir "$scope" /proc/self/cgroup || return 0
    dir=$REPLY
    # The compile cache's server is one fab's own wrapper started, not the command's: it is asked to stop.
    # What it says as it stops is its count of the job's compiles.
    line=
    [[ ! -S ${SCCACHE_SERVER_UDS:-} ]] || line=$(timeout 5 sccache --stop-server 2>/dev/null)
    _fab_build_said "$line"
    for ((i = 0; i < left_s * 5; i++)); do _fab_look "$dir"; ((${#left[@]})) || return 0; sleep 0.2; done
    for sig in TERM KILL; do
        # Again after the KILL: what was forked since the last look ends too.
        for ((i = 0; i < 10; i++)); do
            _fab_look "$dir"; ((${#left[@]})) || break 2
            for pid in "${left[@]}"; do
                [[ -z ${seen[$pid]:-} ]] || continue
                name=; { read -r name </proc/$pid/comm; } 2>/dev/null
                seen[$pid]=1; name=${name:-unnamed}; many[$name]=$((${many[$name]:-0} + 1))
            done
            kill -$sig "${left[@]}" 2>/dev/null
            if [[ $sig == TERM ]]; then
                for ((j = 0; j < kill_s * 5; j++)); do _fab_look "$dir"; ((${#left[@]})) || break; sleep 0.2; done
                break
            fi
            sleep 0.1
        done
    done
    ((${#seen[@]})) || return 0
    line=
    for name in "${!many[@]}"; do line+=", $name x${many[$name]}"; done
    printf '[fab] %s processes the command left behind were ended: %s\n' "${#seen[@]}" "${line#, }"
}
# Runs a command and says what its log showed.
watch() {
exec 3>&1
summary=$(
    { "$@" 3>&-; r=$?; _fab_end_left 3>&-; exit "$r"; } 2>&1 | tee -p >(LC_ALL=C awk '
        { sub(/\r$/, ""); gsub(/\033\[[0-9;]*m/, "") }
        # The verdict of the runner itself: a pipe or a later command can hide its exit. Read to the end for it.
        /^test result: FAILED|^error: test failed|^error: [0-9]+ targets? failed:$|^FAIL(\t|$)|^FAILED \(|(^|[ =])[1-9][0-9]* failed([ ,]|$)/ { red=1 }
        /^running [0-9]+ tests?$/ { started+=$2; told=1 }
        /^test result: [a-zA-Z]+\. [0-9]+ passed; [0-9]+ failed; [0-9]+ ignored/ { ended+=$4+$6+$8; told=1 }
        /^test result: ok|^ok  ?\t|^OK( |$)|(^|=| )[0-9]+ passed([ ,]|$)/ { green=1 }
        # Where each thread of the failing program panicked, the last time: libtest names a test\047s thread for the test,
        # and the debugger that is told the line stops there without running the test first to find it (an older one does
        # not read it). Above the next rule: a captured panic is printed after the line that names the test.
        /^ *Running .*\([^ ()]+\)$|^ *Doc-tests / { if (done) closed=1; else split("", panic) }
        /^test result: / && done { closed=1 }
        # pytest, go test and vitest: the failing test\047s own lines as printed, under the same 1024 bytes, blank ones out as
        # the debugger drops them from its own run. Kept by test, as the name is often known only after them.
        function keep(k, most) { if (k in full) return; if (length(own[k]) + length($0) < most) own[k]=own[k] "\036" $0; else full[k]=1 }
        function place(k) { if (length(own[k]) + length($0) < 1024) own[k]=own[k] "\036" $0 }
        function title(t) { sub(/^ *FAIL +/, "", t); if (t !~ /^[^ ]+\.(test|spec)\./) sub(/^[^ ]+ +/, "", t); sub(/ \[ .*/, "", t); return t }
        function test_of(t) { sub(/\/.*/, "", t); return "go " t }
        function has_py_file(text, want,    n, i, lines, p, base, suf) {
            sub(/^\.\//, "", want); base=want; sub(/^.*\//, "", base); suf="/" want
            n=split(text, lines, "\036")
            for (i=1; i<=n; i++) {
                if (lines[i] !~ /^[^ :]+\.py:[0-9]+:( |$)/) continue
                p=substr(lines[i], 1, index(lines[i], ":") - 1); sub(/^\.\//, "", p)
                if (p == want) return 1
                if (substr(p, 1, 1) == "/" && length(p) >= length(suf) && substr(p, length(p) - length(suf) + 1) == suf) return 1
                if (want ~ /\// && p == base) return 1
            }
            return 0
        }
        # vitest prints each failure after its FAIL line, down to the frames it threw from. Two blocks of one title are two tests.
        (!done || vitest != "") && /^ *FAIL +([^ ]+ +)?[^ ]+\.(test|spec)\.[a-z]+( |$)/ {
            t=title($0)
            if (!done || t == vitest) { blocks[t]++; vi=blocks[t] == 1 ? t : ""; at_frame=0 }
            else { vi=""; at_frame=0 }
            next_is_vi=1
        }
        vi != "" && !next_is_vi && !/^$/ {
            if (/^ *❯ .*:[0-9]+:[0-9]+$/) { place(vi); at_frame=1; said_of[vi]=1 }
            else if (at_frame || /⎯/) { vi=""; at_frame=0 }
            else keep(vi, 768)
        }
        { next_is_vi=0 }
        # With its message, the lines up to the next that is not of it, 1024 bytes in all: a header alone says where, not what.
        at != "" { if (!/^$|^note: |^stack backtrace|^test |^failures:$|^---- |^thread \047|^ *Running / && length(panic[at]) + length($0) < 1024) panic[at]=panic[at] "\036" $0; else at="" }
        !closed && /^thread \047[^\047]+\047 (\([0-9]+\) )?panicked at [^ ]/ { split($0, part, "\047"); if (length($0) <= 1024) panic[at=part[2]]=$0 }
        done { next }
        # pytest: a failure has its block under the test\047s name, its E lines and the file:line lines; captured output ends it.
        /^_+ [^_].* _+$/ && !/^_ _/ { py=$0; sub(/^_+ /, "", py); sub(/ _+$/, "", py); py="py " py; blocks[py]++; next }
        py != "" && /^(=+ .* =+|-+ (Captured|live log) .*)$/ { py="" }
        py != "" && /^E( |$)/ { keep(py, 768) }
        py != "" && /^[^ :]+\.py:[0-9]+:( |$)/ { place(py); said_of[py]=1 }
        # go test: without -v the indented lines below --- FAIL, with -v those below the === line that names the test, and a
        # panic with the test files of its stack. Tests run at once print into one another under -v: nothing then.
        /^=== (PAUSE|CONT) / { mixed=1 }
        /^=== (RUN|NAME|CONT) +Test/ {
            if (failed) said_of[go]=1
            verbose=1; t=test_of($3); go=(t in said_of) ? "" : t; failed=0; next
        }
        /^--- (FAIL|PASS|SKIP): / {
            if (failed) said_of[go]=1
            t=test_of($3); failed=$2 == "FAIL:"; go=failed ? t : ""; boom=0
            if (failed) { blocks[go]++; keep(go, 1024) }
            else if (!(t in blocks)) { delete own[t]; delete full[t] }
        }
        go != "" && /^    / { keep(go, 1024) }
        failed && !/^ / && !/^--- / {
            if (/^panic: /) { boom=1; keep(go, 768) }
            else if (boom && /^\t.*_test\.go:[0-9]+/) place(go)
            else if (/^(FAIL|exit status|ok )/ || !boom) { said_of[go]=1; go=""; failed=0 }
        }
        # A package of the same test names follows: what passed in this one says nothing of that one.
        /^(ok  ?|FAIL)\t/ && name == "" { for (k in own) if (k ~ /^go /) { delete own[k]; delete full[k]; delete said_of[k]; delete blocks[k] }; mixed=0; verbose=0; go="" }
        # Cargo names each test binary as it starts it; the last before a failure is the one that failed.
        name == "" && /^ *Running .*\([^ ()]+\)$/ { exe=$NF; exe=substr(exe, 2, length(exe)-2) }
        name == "" && /^running [0-9]+ tests?$/ { held=$2; split("", over) }
        name == "" && /^test [^ ]+ has been running for over 60 seconds$/ { over[$2]=1 }
        # Cargo refused the command itself: no test of it ran.
        name == "" && refused == "" && /^error: no test target named `[A-Za-z0-9_-]+`( in `[A-Za-z0-9_-]+` package)?/ {
            split($0, part, "`"); refused=part[2] " " part[4]
        }
        name == "" && refused == "" && /^error: could not find `Cargo\.toml` in / { refused="Cargo.toml" }
        name == "" && libtest == "" && /^error: unexpected argument \047--[A-Za-z0-9_-]+\047 found$/ {
            libtest=$0; sub(/^.*argument \047\055\055/, "", libtest); sub(/\047 found$/, "", libtest)
        }
        # The go tool die() prints one of these two (GOROOT src/cmd/go/internal/modload/init.go:663 and :668); the first
        # only when an alt config (.git, .hg, .svn) sits above, the second when none does. No apostrophe here: the awk
        # program stands in a single quoted shell word.
        name == "" && refused == "" && /^go: (cannot find main module|go\.mod file not found in current directory)/ { refused="go.mod" }
        # A pattern that matched no package: go warns and ends 0 with no test of it (search.go:349 WarnUnmatched).
        name == "" && /^go: warning: .* matched no packages$/ { empty=1 }
        /^fatal: ambiguous argument \047/ {
            arg = substr($0, index($0, "\047") + 1); sub(/\047.*$/, "", arg)
            if (arg == "HEAD" || arg ~ /[~^]/ || (arg ~ /\.\./ && arg !~ /(^|\/)\.\.(\/|$)/) || arg ~ /^[0-9a-fA-F]{7,40}$/) rev=1
        }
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
        /^--- FAIL: Test/ { name=$3; gotest=$3; next }
        /^FAILED [^ ]+\.py::/ { name=substr($0, 8); sub(/ - .*/, "", name) }
        # A header alone names the test by its thread; a passing test shows its panics only with --nocapture.
        panicker == "" && /thread \047[^\047 ]+::[^\047 ]+\047 .*panicked at / { panicker=$0; sub(/.*thread \047/, "", panicker); sub(/\047.*/, "", panicker) }
        # vitest: FAIL, its project if it has one, then "file > suite > title"; a file that did not load is named twice.
        /^ *FAIL +([^ ]+ +)?[^ ]+\.(test|spec)\.[a-z]+( |$)/ {
            name=vitest=title($0)
        }
        name != "" { done=1 }
        END {
            if (name == "" && red && !method) name=panicker
            if (name == "" && refused != "") print "refused:" refused
            if (libtest != "") print "libtest:" libtest
            if (green) print "green:1"
            if (empty) print "empty:1"
            if (rev) print "rev:1"
            if (held == 1 && name in over) print "long:1"
            if (told) print "ran:" (started > ended ? started : ended)
            if (length(name) <= 512 && name !~ /\.\.\// && (name == vitest && name !~ /[[:cntrl:]]/ && name ~ /^[A-Za-z0-9_]/ || name ~ /^[a-zA-Z0-9_][a-zA-Z0-9_:.\/-]*(\[[a-zA-Z0-9_:. =,\/-]+\])?$/ && name !~ /\.\./)) {
                print "id:" name
                if (red || !green) print "red:1"
                if (length(exe) <= 1024 && exe ~ /^[A-Za-z0-9_.\/][A-Za-z0-9_.\/+-]*$/) print "exe:" exe
                key=""
                if (name == vitest) key=name
                else if (name ~ /\.py::/) {
                    key=name; sub(/^.*\.py::/, "", key)
                    # The id is Class::test[param], the head of its block Class.test[param].
                    param=""; if (match(key, /\[.*/)) { param=substr(key, RSTART); key=substr(key, 1, RSTART-1) }
                    gsub(/::/, ".", key); key="py " key param
                    file=name; sub(/::.*/, "", file)
                    if (!has_py_file(own[key], file)) key=""
                } else if (gotest != "" && !(verbose && mixed)) key="go " gotest
                if (name in panic) print "said:" panic[name]
                else if (key != "" && said_of[key] && blocks[key] == 1) print "said:" substr(own[key], 2)
            }
        }
    ') >&3
    printf 'rc:%s\n' "${PIPESTATUS[0]}"
)
exec 3>&-
# The parser and the command may finish in either order. Never evaluate log text.
id='' exe='' said='' red='' green='' refused='' ran='' empty='' rev='' libtest='' long=''
while IFS= read -r item; do
    case $item in rc:*) rc=${item#rc:};; id:*) id=${item#id:};; exe:*) exe=${item#exe:};; said:*) said=${item#said:};; red:*) red=1;; green:*) green=1;; ran:*) ran=${item#ran:};; empty:*) empty=1;; rev:*) rev=1;; long:*) long=1;; refused:*) refused=${item#refused:};; libtest:*) libtest=${item#libtest:};; esac
done <<< "$summary"
said=${said//$'\036'/$'\n'}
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
[[ -z $again ]] || set -- bash -c "$again"
watch "$@"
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
_fab_pkg_dir() {  # REPLY: the folder of the package the program $1 was built from; fails where that cannot be told
    local target src root dir
    # rustc writes "target: crate-root ..." first, then more targets and empty rules for the sources.
    # A bare source path also works. Never walk up from the target, even when it exists.
    [[ -f $1.d ]] || return 1
    { read -r target src _ < "$1.d"; } 2>/dev/null || [[ -n $target ]] || return 1
    if [[ $target != *: ]]; then
        [[ -z $src ]] || return 1
        src=$target
    fi
    [[ $src == *.rs ]] || return 1
    src=${src#"$PWD"/}
    for root in '' rust/; do
        [[ -f $root$src ]] || continue
        dir=$root$src
        while [[ $dir == */* ]]; do
            dir=${dir%/*}
            [[ -f ${dir:-/}/Cargo.toml ]] && { REPLY=${dir:-/}; return 0; }
        done
    done
    return 1
}
# A named failure counts whatever the command's exit, unless the runner's own verdict is green. The exit stays as it was.
if [[ -n $id && ( $rc != 0 || -n $red ) ]]; then
    printf '\n[fab.test.failure_debug] %s\n' "$id"
    # Never extend the attempt. Leave a second for the worker to publish its exit.
    left=$((deadline - ${EPOCHSECONDS:-$deadline} - 1))
    alone=''
    # A rerun gets the job's environment, not what the command set itself in front of its test.
    own_tmp=''
    [[ ! $* =~ (^|[[:space:];&|\(])TMPDIR= ]] || own_tmp=1
    # Nor a rerun without the variables of its own command: the job ran a shell's -c SCRIPT that set a variable before
    # its test, and the rerun never had it. Only the names are said, never the values. A script the shell reads itself
    # ($ () ` quotes < >) is not scanned: its words before the red command cannot be told for certain, so none are
    # said.
    own_vars=''
    own_var_names=()
    if ((${#job_words[@]} >= 3)) && [[ ${job_words[0]} =~ (^|/)(ba|da)?sh$ ]] && [[ ${job_words[1]} == -*c* ]]; then
        script=${job_words[2]}
        # Only where the script has no command substitution or backticks can the words before the red command be
        # told for certain. Quotes, redirects, parens in [[ ]], and $? are fine: they do not hide VAR=NAME.
        if [[ $script != *'$('* ]] && [[ $script != *'`'* ]]; then
            # Scan the script for VAR= at a command boundary (^, space, ;, &, |); collect the names, never the values.
            # Skip $?= assignments (rc1=$? etc.) — they are not environment variables set before a test command.
            rest=$script
            declare -A own_seen=()
            while [[ $rest =~ (^|[[:space:];&|])([A-Za-z_][A-Za-z0-9_]*)= ]]; do
                name=${BASH_REMATCH[2]}
                after=${rest#*"${BASH_REMATCH[0]}"}
                [[ ${after:0:2} == '$?' ]] || [[ -n ${own_seen[$name]:-} ]] || { own_seen[$name]=1; own_var_names+=("$name"); }
                rest=$after
            done
        fi
    fi
    ((${#own_var_names[@]})) && own_vars=" ${own_var_names[*]}"
    # Nor a test that was its program's only one and ran over 60 s: it was alone already, and 45 of 46 such reruns of
    # one day ended at their 60 s without an answer.
    if [[ -n $long ]]; then
        printf '[fab.test.alone] %s: not run again: it was the only test of its program and ran over 60 s\n' "$id"
    elif [[ -z $own_tmp && -n $exe && -f $exe ]] && (( left >= 5 )); then
        secs=$(( left - 1 ))
        (( secs <= 60 )) || secs=60
        prog=$exe
        [[ $prog == /* ]] || prog=$PWD/$prog
        pkg='' _fab_pkg_dir "$prog" && pkg=$REPLY
        # --include-ignored: `cargo test -- --ignored` ran what the alone run would leave out and call green.
        # The program's own verdict is read, not its exit: a program that holds no such test ran none, and says nothing.
        code=0
        block=$( cd -- "${pkg:-.}" && timeout -s KILL "$secs" "$prog" --exact "$id" --include-ignored </dev/null 2>&1 | tail -c 8192; exit "${PIPESTATUS[0]}") || code=$?
        case $code in
            # 126 and 127 are timeout's own: the program could not be run, so nothing is known and nothing is said.
            126|127) ;;
            124|137) alone=ended; printf '[fab.test.alone] %s: not known, it did not end in %s s\n' "$id" "$secs" ;;
            *)
                if grep -q '^test result: ok\. 1 passed' <<<"$block"; then
                    if [[ -z $own_vars ]]; then
                        alone=green
                        printf '[fab.test.alone] %s: green alone, red in the whole run: look at load, order or a neighbour; pa debug left out: nothing would stop there\n' "$id"
                    else
                        alone=varied
                        printf '[fab.test.alone] %s: green alone, but without the variables of its own command %s: that says nothing\n' "$id" "${own_vars# }"
                    fi
                # Red is claimed only where cargo's folder is known: the run then stands where the job's own did.
                elif [[ -n $pkg ]] && grep -q '^test result: FAILED\.' <<<"$block"; then
                    alone=red
                    printf '[fab.test.alone] %s: red alone too: look at the test and your change\n' "$id"
                fi
                ;;
        esac
    fi
    # The alone run took seconds of the wall: the debugger is given what is left now, never what was left before it.
    left=$((deadline - ${EPOCHSECONDS:-$deadline} - 1))
    # The program is green by itself, so nothing would stop there: the alone line above says pa debug is left out.
    if [[ $alone == green ]]; then :
    elif [[ $alone == varied ]]; then :
    elif [[ -n $own_tmp ]]; then
        printf 'pa debug: left out: the command set a TMPDIR of its own, which a rerun would not have\n'
    elif [[ -z $bin ]]; then
        printf 'pa debug: left out: this job is a program%ss own pass. By hand: pa debug --test %q\n' "'" "$id"
    elif (( left < 1 )); then
        printf 'pa debug: not run: no time left on the job wall\n'
    elif path=$(type -P "$bin"); then
        # A panic with words of its own holds the values, and in 10 s the tool adds where they came from. For the locals
        # too it builds the crate again with debug info: 144 core-s after a job of 48.
        [[ $said != "thread '"*$'\n'* || $said == *$'\nassertion failed: '* || $said == *' on a `None` value'* ]] || (( cap <= 10 )) || cap=10
        (( cap <= left )) || cap=$left
        # Its copy of main's tree is read once and goes: 356 MB of a drive for each red Go test, about 34 an hour. It lies
        # in the job's memory tmp where that keeps 2 GB beside what the job left there.
        room=${FAB_JOB_SCRATCH:-} mb=${FAB_JOB_TMPFS_MB:-0}
        if [[ $mb =~ ^[0-9]+$ && -d ${TMPDIR:-} ]] && (( mb >= 2048 )); then
            used=$(timeout 5 du -sm -- "$TMPDIR" 2>/dev/null) && used=${used%%[!0-9]*} && (( mb - ${used:-$mb} >= 2048 )) && room=$TMPDIR
        fi
        # The tool has a cooperative deadline; enforce it also if the tool hangs. A tool that answered and was ended late
        # has answered: its last line is not "not stopped".
        code=0 block=$(FAB_JOB_SCRATCH=$room FAB_FAILED_TEST_EXE=$exe FAB_FAILED_TEST_SAID=$said timeout -s KILL "$cap" "$path" --debug-inline --test "$id" --cap-s "$cap" </dev/null 2>/dev/null | head -c 8192; exit "${PIPESTATUS[0]}") || code=$?
        [[ -z $block ]] || printf '%s\n' "$block"
        case $block:$code in *'pa debug: '*) ;; *:124|*:137) printf 'pa debug: not stopped: time limit reached\n';; esac
    else
        printf 'pa debug: not run: %s unavailable on this worker\n' "$bin"
    fi
elif [[ $rc == 0 && $ran == 0 && -n $asked && -n $counted ]]; then
    # With --exact libtest wants the name whole, so a part of one runs nothing: saying the name is not there misleads (job_cca22fe767c724e83c722669).
    if [[ " $* " == *' --exact '* ]]; then
        printf '\n[fab.test.command] green, but NO test ran: with --exact a name must be whole; without --exact a part is enough\n'
    else
        printf '\n[fab.test.command] green, but NO test ran: none of what was asked has %s in its name\n' "${asked// / or }"
    fi
elif [[ $rc == 0 && -n $empty ]]; then
    # Go ended 0 having matched no package: the exit is a verdict on the job, not on any test.
    printf '\n[fab.test.command] go ran no test: the pattern matched no packages, so no test ran and exit 0 proves nothing\n'
elif [[ $rc == 0 && -n $bin && -z $again ]]; then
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
elif [[ $rc == 127 && $* =~ ([^ ]*target/[a-z]+/[A-Za-z0-9_./-]+) ]]; then
    # A job runs a binary a build made in `target/` and ends 127 (item 221, job_58dfde540376479e7838f9db): a node builds
    # into CARGO_TARGET_DIR, so the folder in the command is not there.
    printf '\n[fab.test.command] exit 127: the build folder on a node is $CARGO_TARGET_DIR, so %s is not there; use "$CARGO_TARGET_DIR/%s"\n' \
        "${BASH_REMATCH[1]}" "${BASH_REMATCH[1]##*target/}"
elif [[ ( $rc != 0 || -z $green ) && -n $libtest ]]; then
    printf '\n[fab.test.command] cargo refused --%s: it is libtest'"'"'s, not cargo'"'"'s. Put it after `--`:\ncargo test -p CRATE --test SUITE -- TESTNAME --%s\n' "$libtest" "$libtest"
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
elif [[ ( $rc != 0 || -z $green ) && -n $rev ]]; then
    printf '\n[fab.test.command] git ends: that revision is not in this checkout. A job holds the one commit it was given%s; the history beside it stays on the hub, where a job runs by hand\n' "${FAB_SHA:+ ($FAB_SHA)}"
fi
if [[ -n $again && $ran == 0 && $say == \[fab.test.again\]* ]]; then
    who=${say#*\[fab.test.again\] }
    who=${who#*part of what was asked: }
    who=${who#*NO TEST RAN: }
    who=${who%%. This ran nothing*}
    who=${who%%. This ran*}
    if [[ $rc == 0 ]]; then
        printf '\n[fab.test.again] NO TEST RAN: %s. This ran no test, so its exit is no verdict on any of them. All of it: FAB_WHOLE=1 before cargo\n' "$who"
    else
        printf '\n[fab.test.again] NO TEST RAN: %s. This ran no test, so its exit is its own red, not a verdict on any test. All of it: FAB_WHOLE=1 before cargo\n' "$who"
    fi
else
    [[ -z $say || ( -z $again && $rc == 0 && -z $red ) ]] || printf '\n%s\n' "$say"
fi
exit "$rc"
