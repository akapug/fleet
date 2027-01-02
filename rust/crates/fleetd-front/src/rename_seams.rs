//! The one `seat rename` seam that crosses a crate boundary: duty 9's chat rename (`fleetd_chat::rename_seam`).
//!
//! `fleetd-chat` depends on `fleetd-seats` (`Cargo.toml`), so seats cannot name chat's store, and chat must not own
//! the composing verb's record half. The front depends on both, so the binding lives here: `duties_at` hands it to
//! `SeatsDuty::with_rename_seams` after both duties exist, which is what that docstring asks for. Duty 2's own two
//! seams (the pane retitle and the naming canon) are `fleetd_seats::record::seams`, bound by the front too but
//! defined by the duty that owns the host and the record.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fleetd_seats::record::seams::ChatIdentityRename;
use fleetd_seats::rename::RenameSeams;

use crate::listen::DEFAULT_ROOT_DIR;

/// Where the identity store a front's `seat rename` must relabel in lives, from the two roots the front has. `None`
/// when neither candidate already holds a store — never a path that would be created by opening it.
pub fn identity_store_root(global: &Path, state_root: &Path) -> Option<PathBuf> {
    if state_root.join("state.sqlite3").is_file() {
        return Some(state_root.to_path_buf());
    }
    let engine = global.join(DEFAULT_ROOT_DIR);
    if engine.join("state.sqlite3").is_file() && engine.join("seats").is_dir() {
        return Some(engine);
    }
    None
}

pub fn chat(global: &Path, state_root: &Path, chat_dir: &Path) -> Option<Arc<dyn ChatIdentityRename + Send + Sync>> {
    let store_root = identity_store_root(global, state_root)?;
    Some(fleetd_chat::rename_seam::seam(
        fleetd_chat::ChatStore::new(chat_dir, state_root).with_settings_root(global),
        Some(store_root),
    ))
}

/// Share duty 8's resident fold and duty 11's two products. The task duty already owns a
/// reference to seats for its liveness checks, so only a plan holds a strong reference back.
pub(crate) fn moves(
    tasks: Arc<std::sync::OnceLock<std::sync::Weak<fleetd_tasks::Tasks>>>,
    settings: Arc<fleetd_store::SettingsDuty>,
) -> Arc<fleetd_seats::rename::PlanMoves> {
    use fleetd_seats::{rename::{Authority, Held, Move}, Error};
    use fleetd_store::settings::products_write::{GrantAnswer, RenamePlan};
    Arc::new(move |old, new, caller| {
        let RenamePlan { changes: settings_plan, retired } = settings.plan_seat_rename(old, new, caller)?;
        // The settings writer's own caller name (`CallerGate::from_caller`): the name, else the principal.
        let holder = caller.get("name").or_else(|| caller.get("principal_id")).and_then(serde_json::Value::as_str).unwrap_or_default();
        let tasks = tasks.get().and_then(std::sync::Weak::upgrade).ok_or("task custody is unavailable")?;
        let custody = fleetd_tasks::handoff::plan_seat_rename(&tasks, old, new)?;
        let mut counts = vec![format!("open tasks: {}", custody.ids().len())];
        for product in ["fleet", "fab"] {
            if !settings_plan.iter().any(|change| change.product_name() == product) && !retired.iter().any(|line| line.starts_with(&format!("{product} settings "))) {
                counts.push(format!("{product} settings: 0"));
            }
        }
        let mut steps = vec![Move {
            place: "open tasks",
            counts,
            authority: Vec::new(),
            apply: Box::new(move || {
                let undo = custody.apply(&tasks)?;
                Ok(Box::new(move || undo.rollback(&tasks).map_err(Error::refused)))
            }),
        }];
        for change in settings_plan {
            let duty = Arc::clone(&settings);
            steps.push(Move {
                place: "settings",
                counts: vec![change.count_line()],
                authority: change.grants().iter().map(|grant| Authority {
                    capability: grant.capability.clone(),
                    what: grant.what.clone(),
                    holder: holder.to_owned(),
                    held: match &grant.answer {
                        GrantAnswer::Held => Held::Yes,
                        GrantAnswer::Relabel => Held::NotAsked("this write only relabels the renamed seat".to_owned()),
                        GrantAnswer::OwnerPress => Held::NotAsked("the owner pressed it on his own page".to_owned()),
                        GrantAnswer::Missing(_) => Held::No(String::new()),
                    },
                }).collect(),
                apply: Box::new(move || {
                    let undo = change.apply(&duty)?;
                    Ok(Box::new(move || undo.apply(&duty).map(|_| ()).map_err(Error::refused)))
                }),
            });
        }
        if !retired.is_empty() {
            steps.push(Move {
                place: "settings",
                counts: retired,
                authority: Vec::new(),
                apply: Box::new(move || Ok(Box::new(move || Ok(())))),
            });
        }
        Ok(steps)
    })
}

/// Every seam `seat rename` composes across duties, for `SeatsDuty::with_rename_seams`.
pub fn production(global: &Path, state_root: &Path, chat_dir: &Path) -> RenameSeams {
    RenameSeams {
        chat: chat(global, state_root, chat_dir),
        pane: Some(Arc::new(fleetd_seats::record::seams::HostRetitle {
            global_dir: global.to_path_buf(),
            state_root: state_root.to_path_buf(),
        })),
        canon: None,
        moves: None,
        tell: Some(crate::landtell::bones(chat_dir, state_root)),
        note: Some(std::sync::Arc::new({
            let (global, state_root, chat_dir) =
                (global.to_path_buf(), state_root.to_path_buf(), chat_dir.to_path_buf());
            move |seat: &str, text: &str| {
                let duty = crate::seats_duty(&global, &state_root, &chat_dir);
                match fleetd_seats::duty::seat_type_as(&duty, seat, "seat-rename", text) {
                    fleetd_seats::duty::TypeAs::Sent(_) => Ok(()),
                    fleetd_seats::duty::TypeAs::Held(why) | fleetd_seats::duty::TypeAs::Refused(why) => Err(why),
                    fleetd_seats::duty::TypeAs::Usage => Err("the rename notice was empty".to_owned()),
                }
            }
        })),
    }
}
