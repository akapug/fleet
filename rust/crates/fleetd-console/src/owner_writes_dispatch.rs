//! The single table of `POST /api/owner/*` Owner Door writes: one handle_post that dispatches to
//! every route, in both batches. This file imports both owner_writes and owner_writes_b2, breaking
//! the circular import between them.

use crate::registry::post;
use crate::decisions::DecisionStore;
use crate::owner_writes::{
    post_accounts, post_actuators, post_burn_declare, post_capacity_set, post_codex_reset,
    post_config, post_config_restore, post_cwd, post_experts, post_force_move,
    post_friction_dial, post_furlough_recall, post_homes, post_kudos, post_launch, post_models,
};
use crate::owner_writes_b2::{
    post_modules_loo, post_modules_preset, post_modules_switch, post_piece,
    post_projects_account, post_projects_add, post_projects_lead, post_projects_state,
    post_projects_team, post_reboot_plan, post_room_move, post_seat, post_seat_rename,
    post_settings, post_ship_mode, post_skill, post_store_review, post_task_comment,
    post_node, post_toggle,
};
use crate::owner_writes_shared::e400;
use serde_json::{Map, Value};

pub(crate) fn handle_post(store: &DecisionStore, path: &str, payload: &Map<String, Value>) -> Option<(u16, Value)> {
    let res = match path {
        // Batch 1 routes
        post::ACCOUNTS => post_accounts(store, payload),
        post::ACTUATORS => post_actuators(store, payload),
        post::BURN_DECLARE => post_burn_declare(store, payload),
        post::CAPACITY_SET => post_capacity_set(store, payload),
        post::CODEX_RESET => post_codex_reset(store, payload),
        post::CONFIG => post_config(store, payload),
        post::CONFIG_RESTORE => post_config_restore(store, payload),
        post::CWD => post_cwd(store, payload),
        post::EXPERTS => post_experts(store, payload),
        post::FORCE_MOVE => post_force_move(store, payload),
        post::FRICTION_DIAL => post_friction_dial(store, payload),
        post::FURLOUGH_RECALL => post_furlough_recall(store, payload),
        post::HOMES => post_homes(store, payload),
        post::KUDOS => post_kudos(store, payload),
        post::LAUNCH => post_launch(store, payload),
        post::MODELS => post_models(store, payload),
        // Batch 2 routes
        post::GUARD => crate::guards_page::post(store, payload),
        post::OUTWARD => crate::outward::post(store, payload),
        post::BREAK_GLASS => store.break_glass("press", payload.clone()).map_err(|why| e400(format!("Not done: {why}."))),
        post::LAND_KEEP => crate::veto::post_keep(store, payload),
        post::LAND_TAKE_OUT => crate::veto::post_take_out(store, payload),
        post::MODULES_LOO => post_modules_loo(store, payload),
        post::MODULES_PRESET => post_modules_preset(store, payload),
        post::MODULES_SWITCH => post_modules_switch(store, payload),
        post::PIECE => post_piece(store, payload),
        post::PROJECTS_STATE => post_projects_state(store, payload),
        post::PROJECTS_TEAM => post_projects_team(store, payload),
        post::PROJECTS_ADD => post_projects_add(store, payload),
        post::PROJECTS_LEAD => post_projects_lead(store, payload),
        post::PROJECTS_ACCOUNT => post_projects_account(store, payload),
        post::ROOM_MOVE => post_room_move(store, payload),
        post::REBOOT_PLAN => post_reboot_plan(store, payload),
        post::SEAT => post_seat(store, payload),
        post::AGENTS => crate::stop_press::post(store, payload),
        post::SEAT_RENAME => post_seat_rename(store, payload),
        post::SETTINGS => post_settings(store, payload),
        post::NODE => post_node(store, payload),
        post::SHIP_MODE => post_ship_mode(store, payload),
        post::SKILL => post_skill(store, payload),
        post::STORE_CONFIRM => post_store_review(store, payload, true),
        post::STORE_REJECT => post_store_review(store, payload, false),
        post::TASK_COMMENT => post_task_comment(store, payload),
        post::TOGGLE => post_toggle(store, payload),
        _ => return None,
    };
    Some(match res { Ok(v) => (200, v), Err(e) => e })
}