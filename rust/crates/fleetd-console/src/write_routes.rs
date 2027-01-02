//! One POST row: handler name, address, required strings (or `special` outside domain validation), and the right it asks for
//! (`Own`: whoever is signed in ends his own session).
//! No visitor writes. The door accepts its bearer or a session; the console requires the owner's page.
//! Only DM and VOICE_* admit a call. Device and window checks stay in http/{device,window}.
use fleetd_room::people::To;

macro_rules! writes {
    (inline { $($family:ident { $($id:ident $path:literal $keys:tt $to:ident)* })* }
     door { $($door:ident $other:literal $fields:tt $asks:ident)* }
     console { $($only:ident $extra:literal $shape:tt $needs:ident)* }) => {
        $($(pub const $id: &str = $path;)* pub const $family: &[&str] = &[$($id),*];)*
        $(pub const $door: &str = $other;)*
        $(pub const $only: &str = $extra;)*
        pub const KNOWN_POST_ENDPOINTS: &[&str] = &[$($($id,)*)* $($door,)*];
        pub const INLINE: &[&[&str]] = &[$($family,)* &[$($only,)*]];
        pub fn required(path: &str) -> Option<&'static [&'static str]> {
            match path {
                $($($id => writes!(@keys $keys),)*)*
                $($door => writes!(@keys $fields),)*
                $($only => writes!(@keys $shape),)*
                _ => None,
            }
        }
        /// What a write here asks of whoever is signed in. An address that is no row asks for the settings.
        pub fn right(path: &str) -> Option<To> {
            match path {
                $($($id => writes!(@right $to),)*)*
                $($door => writes!(@right $asks),)*
                $($only => writes!(@right $needs),)*
                _ => Some(To::SetSetting),
            }
        }
    };
    (@right Own) => { None };
    (@right $to:ident) => { Some(To::$to) };
    (@keys special) => { None };
    (@keys $keys:tt) => { Some(&$keys) };
}

writes! {
    inline { // door + shipped console; grouped for controls and cache invalidation
        DECIDE_ROUTES {
            VERDICT "/api/decisions/verdict" ["id", "choice"] AnswerCard
            COMMENT "/api/decisions/comment" ["id", "text"] AnswerCard
            DELIVER "/api/decisions/deliver" ["id"] AnswerCard
            FILE "/api/decisions/file" ["title"] AnswerCard
            REVISE "/api/decisions/revise" ["id"] AnswerCard
            WITHDRAW "/api/decisions/withdraw" ["id"] AnswerCard
            DISMISS "/api/decisions/dismiss" ["id"] AnswerCard
        }
        MODEL_ROUTES { MODELS "/api/owner/models" ["action"] SetSetting }
        CHAT_ROUTES {
            CHAT "/api/owner/chat" ["room", "text"] Chat
            CHAT_OPEN "/api/owner/chat/open" ["room", "text"] Chat
            CHAT_READ "/api/owner/chat/read" [] Chat
            CHAT_SIGNS "/api/owner/chat/signs" ["room"] Chat
            CHAT_QUIET "/api/owner/chat/quiet" ["room", "agent"] Chat
            CHAT_TAKE_BACK "/api/owner/chat/take-back" ["room", "id"] Chat
            CHAT_VOTE "/api/owner/chat/vote" ["room"] Chat
            DM "/api/owner/dm" ["seat", "text"] Chat
            MELD_OPEN "/api/owner/meld/open" ["topic"] Chat
            REACT "/api/owner/react" ["room", "id", "emoji"] Chat
            REPLY "/api/owner/reply" ["room", "to", "text"] Chat
            PROJECTS_RULE "/api/owner/projects/rule" ["project", "rule"] SetRule
        }
        ACTUATOR_ROUTES {
            TOGGLE "/api/owner/toggle" ["name", "action"] SetSetting
            ACTUATORS "/api/owner/actuators" [] SetSetting
        }
        EXPERT_ROUTES { EXPERTS "/api/owner/experts" ["action"] RunAgent }
        LAND_VETO_ROUTES {
            LAND_KEEP "/api/owner/land/keep" ["project", "commit"] AnswerCard
            LAND_TAKE_OUT "/api/owner/land/take-out" ["project", "commit"] AnswerCard
        }
        PUSH_ROUTES { PUSH "/api/owner/push" special ReadPage }
    }
    door { // not inline; hub and device forms still use their own gates
        ACCOUNTS "/api/owner/accounts" ["action", "id"] SignIn
        AGENTS "/api/owner/agents" ["action"] RunAgent
        AUTH "/api/owner/auth" special SignIn
        BREAK_GLASS "/api/owner/break-glass" ["sha", "reason"] PressGuard
        BURN_DECLARE "/api/owner/burn/declare" ["family", "colour"] SetSetting
        CAPACITY_SET "/api/owner/capacity/set" ["name"] SetSetting
        CODEX_RESET "/api/owner/codex-reset" ["member"] RunAgent
        CONFIG "/api/owner/config" ["path"] SetSetting
        CONFIG_RESTORE "/api/owner/config/restore" ["path", "backup"] SetSetting
        CWD "/api/owner/cwd" ["sid"] SetSetting
        FORCE_MOVE "/api/owner/force-move" ["row", "to", "reason"] RunAgent
        FRICTION_DIAL "/api/owner/friction/dial" [] SetSetting
        FURLOUGH_RECALL "/api/owner/furlough/recall" [] RunAgent
        GUARD "/api/owner/guard" ["id", "mode", "expected"] PressGuard
        OUTWARD "/api/owner/outward" ["project", "mode", "expected"] PressGuard
        HANDOFF "/api/owner/handoff" special SignIn
        HOMES "/api/owner/homes" ["action"] SetSetting
        KUDOS "/api/owner/kudos" ["seat", "sticker"] Chat
        LAUNCH "/api/owner/launch" ["session"] RunAgent
        MODULES_LOO "/api/owner/modules/loo" ["action"] SetSetting
        MODULES_PRESET "/api/owner/modules/preset" ["name"] SetSetting
        MODULES_SWITCH "/api/owner/modules/switch" ["piece", "state", "expected"] SetSetting
        NODE "/api/owner/node" ["node", "action"] RunAgent
        PIECE "/api/owner/piece" ["name", "action"] SetSetting
        POSTURE "/api/owner/posture" ["action"] SetSetting
        PROJECTS_ADD "/api/owner/projects/add" ["folder"] SetSetting
        PROJECTS_LEAD "/api/owner/projects/lead" ["name"] SetSetting
        PROJECTS_ACCOUNT "/api/owner/projects/account" ["name", "ask"] SetSetting
        PROJECTS_STATE "/api/owner/projects/state" ["name", "colour"] SetSetting
        PROJECTS_TEAM "/api/owner/projects/team" ["name"] SetSetting
        REBOOT_PLAN "/api/owner/reboot-plan" ["action"] RunAgent
        REVOKE "/api/owner/revoke" special SignIn
        ROOM_MOVE "/api/owner/room/move" ["action"] SetSetting
        SEAT "/api/owner/seat" ["seat", "action"] RunAgent
        SEAT_RENAME "/api/owner/seat/rename" ["seat", "new"] RunAgent
        SETTINGS "/api/owner/settings" ["key"] SetSetting
        SHIP_MODE "/api/owner/ship/mode" ["project", "mode"] SetSetting
        SIGNOUT "/api/owner/signout" special Own
        SKILL "/api/owner/skill" ["path", "action"] SetSetting
        STORE_CONFIRM "/api/owner/store/confirm" ["id"] AnswerCard
        STORE_REJECT "/api/owner/store/reject" ["id"] AnswerCard
        TASK_COMMENT "/api/owner/task/comment" ["id", "text"] Chat
    }
    console { // shipped console only
        VOICE_STT_PATH "/api/owner/voice/stt" special Chat
        VOICE_EOT_PATH "/api/owner/voice/eot" special Chat
        VOICE_WARM_PATH "/api/owner/voice/warm" special Chat
        VOICE_CALL_PATH "/api/owner/voice/call" special Chat
        VOICE_TTS_PATH "/api/owner/voice/tts" special Chat
        CHAT_IMAGE_PATH "/api/owner/chat/image" special Chat
        CHAT_FIND "/api/owner/chat/find" ["words"] Chat
        PANE_CHOOSE "/api/owner/pane/choose" special RunAgent
        PANE_PRESS "/api/owner/pane/press" special RunAgent
    }
}
