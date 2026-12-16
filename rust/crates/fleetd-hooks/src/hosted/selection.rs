//! Select one hosted batch from server policy, never from the loaded engine.

use std::collections::HashMap;

use crate::{Call, Event};

/// Already resolved server configuration: `order` is the resolved `judge.rungs`
/// (including any override), not the catalog order or the manifest's load order.
/// Descriptors are server policy rows independent of the engine's exports.
/// No configuration read, fallback, or default expansion takes place here.
pub enum ServerSelection<'a> {
    Absent, Unreadable,
    Configured { order: &'a [&'a str], descriptors: &'a [SelectionDescriptor<'a>] },
}

pub struct SelectionDescriptor<'a> { pub id: &'a str, pub on: &'a [On<'a>], pub dispatch: Dispatch }

#[derive(Clone, Copy)]
pub enum On<'a> { Event(Event), Tool(Event, &'a str) }

#[derive(Clone, Copy)]
pub enum Dispatch {
    Hosted { costly: bool },
    /// Known event and cost, but no supported hosted path (for example a native rung).
    Unavailable { costly: bool },
    /// The selector cannot interpret this row's policy filter. Do not guess it.
    UnsupportedFilter,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SelectionMode { Full, Cheap }

/// One call from the trusted ingress. The caller authenticates the request,
/// normalizes the event and tool, and resolves the mode server-side before
/// constructing this value. This wrapper does not authenticate or normalize.
/// Selection does not read the command, argv, or routing fields in the payload.
pub struct AuthenticatedHook<'a> { pub(super) call: &'a Call, pub(super) tool: Option<&'a str>, mode: SelectionMode }

impl<'a> AuthenticatedHook<'a> {
    pub fn new(call: &'a Call, normalized_tool: Option<&'a str>, mode: SelectionMode) -> Self {
        Self { call, tool: normalized_tool, mode }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum SelectionError { Unknown(UnknownSelection), Unsettled(UnsettledSelection) }

#[derive(Debug, Eq, PartialEq)]
pub enum UnknownSelection { ConfigAbsent, DescriptorMissing(String), NoMatchingRules }

#[derive(Debug, Eq, PartialEq)]
pub enum UnsettledSelection {
    ConfigUnreadable, ContextMismatch, DuplicateRule(String), InvalidDescriptor(String),
    DescriptorMismatch(String), DescriptorUnavailable(String), UnsupportedFilter(String),
}

impl<'a> ServerSelection<'a> {
    pub(super) fn resolve(&self, context: &AuthenticatedHook<'_>) -> Result<Vec<&'a str>, SelectionError> {
        use SelectionError::{Unknown, Unsettled};
        use UnknownSelection::*;
        use UnsettledSelection::*;

        let (order, descriptors) = match self {
            Self::Absent => return Err(Unknown(ConfigAbsent)),
            Self::Unreadable => return Err(Unsettled(ConfigUnreadable)),
            Self::Configured { order, descriptors } => (*order, *descriptors),
        };
        let event = context.call.event();
        // Cross-check only: dispatch uses the trusted tool above the payload.
        // The same normalized payload is what the selected rules will receive.
        let mismatch = match (context.tool, context.call.payload().get("tool_name")) {
            (Some(tool), Some(payload_tool)) => tool.is_empty() || payload_tool.as_str() != Some(tool),
            (None, None) => matches!(event, Event::PreToolUse | Event::PostToolUse | Event::PostToolUseFailure),
            _ => true,
        };
        if mismatch { return Err(Unsettled(ContextMismatch)); }

        let mut catalog: HashMap<&'a str, (&'a SelectionDescriptor<'a>, bool)> = HashMap::with_capacity(descriptors.len());
        for d in descriptors {
            if catalog.insert(d.id, (d, false)).is_some() { return Err(Unsettled(DuplicateRule(d.id.into()))); }
        }
        let mut ids = Vec::with_capacity(order.len());
        // Gen3 b0f0e5a84707, rungs/mod.rs: decide_chain -> hosted_ids ->
        // run_hosted. Filter in judge.rungs order; do not phase-sort the batch.
        for &id in order {
            let (descriptor, seen) = catalog.get_mut(id).ok_or_else(|| Unknown(DescriptorMissing(id.into())))?;
            if *seen { return Err(Unsettled(DuplicateRule(id.into()))); }
            *seen = true;
            let descriptor = *descriptor;
            if id.is_empty() || descriptor.on.is_empty() || descriptor.on.iter().any(|on| matches!(on, On::Tool(_, ""))) {
                return Err(Unsettled(InvalidDescriptor(id.into())));
            }
            let (available, costly) = match descriptor.dispatch {
                Dispatch::Hosted { costly } => (true, costly),
                Dispatch::Unavailable { costly } => (false, costly),
                Dispatch::UnsupportedFilter => return Err(Unsettled(UnsupportedFilter(id.into()))),
            };
            let matches_call = descriptor.on.iter().any(|on| match *on {
                On::Event(ev) => ev == event,
                On::Tool(ev, tool) => ev == event && context.tool == Some(tool),
            });
            if (context.mode == SelectionMode::Cheap && costly) || !matches_call { continue; }
            if !available { return Err(Unsettled(DescriptorUnavailable(id.into()))); }
            ids.push(id);
        }
        if ids.is_empty() { return Err(Unknown(NoMatchingRules)); }
        Ok(ids)
    }
}
