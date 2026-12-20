# bash -c inside the job's sandbox. Keep the original output streaming to fd 3;
# capture only the first test selector and the test command's status, not its log.
set +e
bin=$1 cap=$2 deadline=$3
shift 3
for tool in tee awk timeout head; do type -P "$tool" >/dev/null || exec "$@"; done
exec 3>&1
summary=$(
    "$@" 3>&- 2>&1 | tee -p >(LC_ALL=C awk '
        { sub(/\r$/, ""); gsub(/\033\[[0-9;]*m/, "") }
        # unittest prints module.Class[.method]. Use the method frame for
        # the file (__main__ is not a path); never fall through to a later test.
        /^(FAIL|ERROR): [^ ]+ \([^)]+\)/ {
            if (method != "" || $2 !~ /^[A-Za-z_][A-Za-z0-9_]*$/ || $3 !~ /^\([A-Za-z0-9_.]+\)$/) exit
            if ($3 ~ /^\(unittest\.loader\._FailedTest[.)]/) exit
            method=$2
            n=split(substr($3, 2, length($3)-2), parts, /\./)
            class=parts[n] == method ? parts[n-1] : parts[n]
            if (class !~ /^[A-Za-z_][A-Za-z0-9_]*$/) exit
            next
        }
        method != "" {
            if (/^=+$/) exit
            if ($1 != "File" || $2 !~ /^"[^" ]+\.py",$/ || $5 != "in" || $6 != method) next
            file=substr($2, 2, length($2)-3)
            root=ENVIRON["PWD"] "/"
            if (index(file, root) == 1) file=substr(file, length(root)+1)
            else if (file ~ /^\//) sub(/^.*\//, "", file)
            sub(/^\.\//, "", file)
            if (file !~ /^[A-Za-z0-9_][A-Za-z0-9_.\/-]*\.py$/) exit
            name=file "::" class "::" method
        }
        /^test [^ ]+ \.\.\. FAILED$/ { name=$2 }
        /^--- FAIL: Test/ { name=$3 }
        /^FAILED [^ ]+\.py::/ { name=substr($0, 8); sub(/ - .*/, "", name) }
        name != "" {
            if (length(name) <= 512 && name ~ /^[a-zA-Z0-9_][a-zA-Z0-9_:.\/-]*(\[[a-zA-Z0-9_:. =,\/-]+\])?$/ && name !~ /\.\./) print "id:" name
            exit
        }
    ') >&3
    printf 'rc:%s\n' "${PIPESTATUS[0]}"
)
exec 3>&-
# The parser and the command may finish in either order. Never evaluate log text.
id=
while IFS= read -r item; do
    case $item in rc:*) rc=${item#rc:};; id:*) id=${item#id:};; esac
done <<< "$summary"
if [[ $rc != 0 && -n $id ]]; then
    printf '\n[fab.test.failure_debug] %s\n' "$id"
    # Never extend the attempt. Leave a second for the worker to publish its exit.
    left=$((deadline - ${EPOCHSECONDS:-$deadline} - 1))
    if (( left < 1 )); then
        printf 'pa debug: not run: no time left on the job wall\n'
    elif path=$(type -P "$bin"); then
        (( cap <= left )) || cap=$left
        # The tool has a cooperative deadline; enforce it also if the tool hangs.
        timeout -s KILL "$cap" "$path" --debug-inline --test "$id" --cap-s "$cap" </dev/null 2>/dev/null | head -c 8192
        case ${PIPESTATUS[0]} in 124|137) printf 'pa debug: not stopped: time limit reached\n';; esac
    else
        printf 'pa debug: not run: %s unavailable on this worker\n' "$bin"
    fi
fi
exit "$rc"
