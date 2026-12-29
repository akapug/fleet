//! What a word that writes its caller's own record needs (`fleet seat best`, `fleet seat settled`): the seat behind a keeper's
//! name and one record edit inside the seat's custody fence.

use super::*;

pub(super) fn seat_of(name: &str) -> &str {
    name.strip_suffix(crate::foldswitch::KEEPER_SUFFIX).unwrap_or(name)
}

pub(super) fn fenced_update(duty: &SeatsDuty, verb: &str, seat: &str, mutate: impl FnOnce(&mut Map<String, Value>)) -> Result<Map<String, Value>, CliAnswer> {
    let _fence = match duty.chat_dir.as_deref().map(|c| record::enter_custody(c, seat)).transpose() {
        Ok(fence) => fence,
        Err(e) => return Err(CliAnswer::refuse(1, format!("fleet seat {verb}: {e}; nothing was written"))),
    };
    let mut after = match duty.register().get_map(seat) {
        Ok(Some(rec)) if rec.get("error").is_none() => rec,
        Ok(Some(rec)) => return Err(CliAnswer::refuse(1, format!("fleet seat {verb}: {seat}'s record does not read ({})", crate::pytext::py_str(rec.get("error"))))),
        Ok(None) => return Err(CliAnswer::refuse(1, format!("fleet seat {verb}: unknown seat {}", crate::pytext::py_repr(seat)))),
        Err(e) => return Err(CliAnswer::refuse(1, format!("fleet seat {verb}: {seat}'s record did not read: {e}"))),
    };
    let before = after.clone();
    mutate(&mut after);
    if after != before {
        record::put_map(&duty.register(), seat, &mut after).map_err(|e| CliAnswer::refuse(1, format!("fleet seat {verb}: {e}; nothing was written")))?;
    }
    Ok(before)
}
