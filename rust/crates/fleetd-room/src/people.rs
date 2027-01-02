//! One current, authenticated grant per person and scope. Channel rules still belong to [`crate::CallContext::decide`].

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    pub id: String,
    /// For display only.
    pub name: String,
    pub role: Role,
    pub by: By,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Owner,
    Admin,
    Member,
    Viewer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum By {
    Local,
    /// A local project grant confers no rights on the computer itself.
    LocalProject {
        project: String,
        may_ask: Option<MayAsk>,
    },
    Linked {
        project: String,
        may_ask: Option<MayAsk>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MayAsk {
    Talk,
    Work,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Right<'a> {
    pub to: To,
    pub of: Of<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Of<'a> {
    Computer,
    Project(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum To {
    ReadPage,
    Chat,
    AskAgent,
    AnswerCard,
    /// A house rule of the project ([`crate::Op::SetRule`]).
    SetRule,
    SetSetting,
    PressGuard,
    SignIn,
    RunAgent,
    SeeMoney,
}

fn writes(role: Role) -> bool {
    matches!(role, Role::Owner | Role::Admin | Role::Member)
}

/// A question of a project is answered by whoever writes there: a card in its room, and one that an agent files for the
/// project ([`To::AnswerCard`] of it). The owner's own decisions are [`Of::Computer`]'s, and no project's role reaches them.
pub(crate) fn may_answer(role: crate::Role) -> bool {
    match role {
        crate::Role::Owner => writes(Role::Owner),
        crate::Role::Member => writes(Role::Member),
        crate::Role::Viewer => writes(Role::Viewer),
        _ => false,
    }
}

/// Never combine a role from one grant with evidence from another, even for the same id.
pub fn may(person: &Person, right: Right<'_>) -> bool {
    if person.id.trim().is_empty() {
        return false;
    }
    match (&person.by, right.of) {
        (By::Local, Of::Computer) => person.role == Role::Owner,
        (By::Local, Of::Project(_))
        | (By::LocalProject { .. } | By::Linked { .. }, Of::Computer) => false,
        (
            By::LocalProject { project, may_ask } | By::Linked { project, may_ask },
            Of::Project(target),
        ) => {
            if project != target || target.trim().is_empty() {
                return false;
            }
            let writes = writes(person.role);
            match right.to {
                To::ReadPage => true,
                To::Chat | To::AnswerCard => writes,
                // As the home of its rooms has it, here and on the site: an owner of the project alone.
                To::SetRule => person.role == Role::Owner,
                To::AskAgent => writes && *may_ask == Some(MayAsk::Work),
                To::SetSetting
                | To::PressGuard
                | To::SignIn
                | To::RunAgent
                | To::SeeMoney => false,
            }
        }
    }
}

/// Additional plan restriction on an otherwise authorized ask or run, never a grant in itself.
/// Project ownership (including a linked owner) is not evidence of owning this computer.
pub fn plan_allows(person: &Person, serves_others: bool) -> bool {
    serves_others || may(person, Right { to: To::RunAgent, of: Of::Computer })
}

/// May this caller call an agent, by the value of [`crate::WHO_MAY_CALL`]? The one answer: [`crate::CallContext::decide`] lets a call
/// through by it, and whoever says beforehand who may (a page, a sign-in) asks the same. `admin`: by the home's own books.
pub fn may_call(rule: &str, role: crate::Role, admin: bool, id: &str) -> bool {
    use crate::Role as R;
    match rule {
        _ if matches!(role, R::Service | R::Viewer) => false,
        "everyone" => true,
        "owner" => role == R::Owner,
        "members" => matches!(role, R::Owner | R::Member | R::Fleet),
        "admins" => role == R::Owner || (role == R::Member && admin),
        named => matches!(role, R::Owner | R::Member)
            && crate::types::named_people(named).is_some_and(|ids| ids.iter().any(|named| named == id)),
    }
}

/// What a person's words may ask of an agent: in a new call, and on work already open. `members_work`: the project lets a
/// plain member ask for work. `nobody` stops new calls, not the owner's instructions on work that goes on.
pub fn may_ask(rule: &str, role: crate::Role, admin: bool, id: &str, members_work: bool) -> (MayAsk, MayAsk) {
    let owner = role == crate::Role::Owner;
    let works = owner || (role == crate::Role::Member && (admin || members_work));
    let said = |may| if may { MayAsk::Work } else { MayAsk::Talk };
    let new = works && may_call(rule, role, admin, id);
    (said(new), said(new || (owner && rule == "nobody")))
}
