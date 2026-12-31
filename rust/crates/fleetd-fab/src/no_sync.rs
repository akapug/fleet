//! A job's syncs can cost the drive and save nothing: its room, its tmp and its sandbox go when it ends. A job that
//! asks gets fsync, fdatasync, sync, syncfs and sync_file_range answered with 0 at once: a seccomp filter whose
//! answer is "error 0", which bubblewrap loads by `--seccomp FD`. Never by default: a test that expects a save to
//! fail would pass without testing. `ci.quiet_sync` true asks for a project, `--require probe=quiet-sync` for one
//! job; a job with a writable volume and a land keep real ones. It halved the wall of jobs whose tmp lies on a
//! drive; no fewer bytes were measured. msync stays real: programs call it to learn whether memory is mapped.
//! Nothing is hidden from a tracer (ptrace sees a call before seccomp answers it), and a container a docker job
//! starts is the daemon's, outside the filter.

use crate::FabError;
use serde_json::Value;
use std::collections::BTreeMap;

/// Fab's word to SANDBOX_SH: 1 loads the filter.
pub(crate) const ENV: &str = "FAB_NO_SYNC";
/// The need by which one job asks for it; every node holds it (requirements::evidence).
pub(crate) const QUIET_SYNC_ASK: &str = "probe=quiet-sync";

/// `ci.quiet_sync` of a project's config; none: false.
pub(crate) fn quiet_sync(doc: Option<&Value>) -> Result<bool, FabError> {
    match doc.and_then(|d| d.get("ci")).and_then(|ci| ci.get("quiet_sync")) {
        None | Some(Value::Null) => Ok(false),
        Some(v) => v.as_bool().ok_or_else(|| FabError::bad_request("ci.quiet_sync must be true or false (true: this project's jobs skip their syncs)")),
    }
}

/// Whether a sandboxed job runs with the filter: only where it or its project asked. A config that cannot be read asks nothing.
pub(crate) fn quiet(extra: &BTreeMap<String, Value>, doc: Option<&Value>) -> bool {
    (matches!(quiet_sync(doc), Ok(true)) || crate::requirements::has_raw_requirement(extra, &[QUIET_SYNC_ASK]))
        && extra.get("kind").and_then(Value::as_str) != Some("LAND")
}

/// SANDBOX_SH's part. `_fab_sync_filter` writes the filter's 18 instructions (code u16, jt u8, jf u8, k u32, little-endian:
/// both computers are). `_fab_no_sync` adds it to bwrap's words `A`.
macro_rules! no_sync_sh {
    () => { r#"
_fab_sync_filter() {
  printf '\x20\x00\x00\x00\x04\x00\x00\x00'  #  0 arch
  printf '\x15\x00\x00\x07\x3e\x00\x00\xc0'  #  1 x86_64?
  printf '\x20\x00\x00\x00\x00\x00\x00\x00'  #  2 nr
  printf '\x15\x00\x0d\x00\x4a\x00\x00\x00'  #  3 fsync
  printf '\x15\x00\x0c\x00\x4b\x00\x00\x00'  #  4 fdatasync
  printf '\x15\x00\x0b\x00\xa2\x00\x00\x00'  #  5 sync
  printf '\x15\x00\x0a\x00\x15\x01\x00\x00'  #  6 sync_file_range
  printf '\x15\x00\x09\x00\x32\x01\x00\x00'  #  7 syncfs
  printf '\x06\x00\x00\x00\x00\x00\xff\x7f'  #  8 allow
  printf '\x15\x00\x00\x06\xb7\x00\x00\xc0'  #  9 aarch64?
  printf '\x20\x00\x00\x00\x00\x00\x00\x00'  # 10 nr
  printf '\x15\x00\x05\x00\x52\x00\x00\x00'  # 11 fsync
  printf '\x15\x00\x04\x00\x53\x00\x00\x00'  # 12 fdatasync
  printf '\x15\x00\x03\x00\x51\x00\x00\x00'  # 13 sync
  printf '\x15\x00\x02\x00\x54\x00\x00\x00'  # 14 sync_file_range
  printf '\x15\x00\x01\x00\x0b\x01\x00\x00'  # 15 syncfs
  printf '\x06\x00\x00\x00\x00\x00\xff\x7f'  # 16 allow
  printf '\x06\x00\x00\x00\x00\x00\x05\x00'  # 17 return 0
}
_fab_no_sync() {
  [ "${FAB_NO_SYNC:-}" = 1 ] || return 0
  local f
  f=$(mktemp "${FAB_JOB_SCRATCH:-/tmp}/.fab-seccomp.XXXXXX") && _fab_sync_filter > "$f" && exec {SF}<"$f" && rm -f -- "$f" ||
    { echo "fabd-node: this job's syncs stay real: the filter could not be written"; return 0; }
  A+=(--seccomp "$SF")
  echo "fabd-node: fsync and sync return at once in this job and write nothing, as it or its project asked (ci.quiet_sync, --require probe=quiet-sync)"
}
"# };
}
pub(crate) use no_sync_sh;

/// REMOTE_RUN_SH's part: `_fab_slot_torn HOLDER` is 0 where the warm slot HOLDER last held may hold half-written files. No
/// compiler syncs what it writes, and these jobs' other writers no longer do: after a crash, what the last minutes wrote
/// can be short or empty under a name that reads whole. So a slot whose holder ran in another boot and never ended, or
/// ended within 600 s of the last file that boot wrote in the node's logs, is not trusted. A clean restart syncs and loses
/// at most those slots' warmth.
macro_rules! slot_torn_sh {
    () => { r#"
_fab_slot_torn() {
  local was= now= up e k v
  [ -n "$1" ] || return 1
  if [ -r "$_LOG/$1.boot" ]; then
    read -r was < "$_LOG/$1.boot"
  elif [ -r "$_LOG/$1.meta" ]; then
    while IFS=' ' read -r k v; do [ "$k" = boot ] && { was=$v; break; }; done < "$_LOG/$1.meta" 2>/dev/null
  fi
  [ -n "$was" ] || return 1
  read -r now < /proc/sys/kernel/random/boot_id
  [ -n "$now" ] && [ "$was" != "$now" ] || return 1
  [ -e "$_LOG/$1.exit" ] || return 0
  up=$(sed -n 's/^btime //p' /proc/stat); e=$(stat -c %Y -- "$_LOG/$1.exit" 2>/dev/null)
  [ -n "$up" ] && [ -n "$e" ] || return 0
  [ -z "$(find "$_LOG" -maxdepth 1 -type f -newermt "@$((e + 600))" ! -newermt "@$up" -print -quit 2>/dev/null)" ]
}
"# };
}
pub(crate) use slot_torn_sh;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::process::Command;

    // fsync of a pipe is refused by the kernel, so a 0 from it is the filter's answer and no write is timed or counted.
    const UNDER: &str = r#"import ctypes,os,struct,sys
p=sys.stdin.buffer.read(); b=ctypes.create_string_buffer(p)
class F(ctypes.Structure): _fields_=[('n',ctypes.c_ushort),('p',ctypes.c_void_p)]
f=F(len(p)//8,ctypes.addressof(b)); c=ctypes.CDLL(None,use_errno=True)
def said():
    r,w=os.pipe(); out=[]
    for call in (os.fsync,os.fdatasync):
        try: call(w); out.append('0')
        except OSError as e: out.append(str(e.errno))
    return ' '.join(out)
before=said()
assert len(p)==144 and c.prctl(38,1,0,0,0)==0 and c.prctl(22,2,ctypes.byref(f),0,0)==0
os.sync()
print(before,'/',said())
"#;

    #[test]
    fn the_sandbox_filter_answers_syncs_with_success() {
        let bytes = Command::new("bash").args(["-c", concat!(no_sync_sh!(), "_fab_sync_filter")]).output().unwrap().stdout;
        let mut child = Command::new("python3").args(["-c", UNDER]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), &bytes).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "22 22 / 0 0");
    }

    // danger: lost-data: a job nobody asked for keeps real syncs, or a save's failure is never tested again.
    #[test]
    fn a_job_skips_its_syncs_only_where_asked() {
        let extra = |v: Value| -> BTreeMap<String, Value> { serde_json::from_value(v).unwrap() };
        let on = json!({"ci": {"quiet_sync": true}});
        assert!(!quiet(&extra(json!({"kind": "TEST"})), None));
        assert!(!quiet(&extra(json!({})), Some(&json!({"ci": {"quiet_sync": "yes"}}))));
        assert!(quiet(&extra(json!({})), Some(&on)));
        assert!(quiet(&extra(json!({"requires": [QUIET_SYNC_ASK]})), None));
        assert!(!quiet(&extra(json!({"kind": "LAND"})), Some(&on)));
        let any: crate::store::NodeRecord = serde_json::from_value(json!({"host": "box", "total_cores": 8, "status": "online", "labels": {}, "last_seen_ms": 0, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0})).unwrap();
        assert_eq!(crate::requirements::evidence(&any, QUIET_SYNC_ASK), crate::requirements::Evidence::Supported);
    }

    #[test]
    fn a_warm_slot_written_just_before_a_crash_is_not_trusted() {
        let dir = std::env::temp_dir().join(format!("fab-slot-torn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // holder "torn" ended just before the last thing its boot wrote; "held" ran long on after "old" ended; "cut" never ended.
        let script = concat!(slot_torn_sh!(), r#"cd "$1" && _LOG=$PWD && up=$(sed -n 's/^btime //p' /proc/stat)
for h in old torn cut here; do echo earlier-boot > $h.boot; done; cat /proc/sys/kernel/random/boot_id > here.boot
printf '0\n' > packed_torn.exit; printf 'meta-v1\nboot earlier-boot\n' > packed_torn.meta
printf '0\n' > packed_here.exit; printf 'meta-v1\nboot %s\n' "$(cat /proc/sys/kernel/random/boot_id)" > packed_here.meta
touch -d "@$((up - 5000))" old.exit; touch -d "@$((up - 1000))" torn.exit packed_torn.exit packed_here.exit; touch -d "@$((up - 900))" last
for h in old torn cut here none packed_torn packed_here; do _fab_slot_torn $h; echo -n "$h=$? "; done"#);
        let out = Command::new("bash").args(["-c", script, "sh"]).arg(&dir).output().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "old=1 torn=0 cut=0 here=1 none=1 packed_torn=0 packed_here=1", "{out:?}");
    }
}
