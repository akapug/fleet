
use super::cli::{self, CliWriteOutcome};
use super::hostbinding;
use super::products::{self, Product};
use super::products_write::{RevertOpts, SetOpts, WriteResult};
use super::scoped::Scope;
use super::val::{self, Value};

pub const MAX_KEYS: usize = 4096;
pub const MAX_ARGV: usize = 64;
/// One word of a settings command. A row of `land.next.projects` holds a project's whole commands: 13,200 bytes for the largest.
pub const MAX_ARGV_TOKEN: usize = 32 * 1024;
pub const PRODUCTS: [&str; 2] = ["fleet", "fab"];

pub const ALL_OPS: &[&str] = &[
    "settings.cli_owner",
    "settings.cli_read",
    "settings.cli_write",
    "settings.effective",
    "settings.explain",
    "settings.get",
    "settings.get_many",
    "settings.revert",
    "settings.set",
    "settings.snapshot",
    "settings.stamped",
    "settings.version",
];

/// Caller write gate provided by `SettingsDuty` from the authenticated `Call::caller`.
pub trait WriteGate {
    fn has_cap(&self, cap: &str) -> bool;
    fn scope(&self) -> Option<Scope>;
    fn admit_key(&self, product: &Product, key: &str) -> Result<(), String>;
    fn admit_key_for(&self, product: &Product, key: &str, _project: Option<&str>) -> Result<(), String> {
        self.admit_key(product, key)
    }
    fn admit_value(&self, _product: &Product, _key: &str, _old: &Value, _new: &Value) -> Result<(), String> {
        Ok(())
    }
    fn admit_value_for(
        &self,
        product: &Product,
        key: &str,
        _project: Option<&str>,
        old: &Value,
        new: &Value,
    ) -> Result<(), String> {
        self.admit_value(product, key, old, new)
    }
}

/// Both configured products (`fleet` and `fab`).
#[derive(Clone, Debug)]
pub struct Fold {
    pub fleet: Option<Product>,
    pub fab: Option<Product>,
}

impl Fold {
    pub fn get(&self, name: &str) -> Option<&Product> {
        match name {
            "fleet" => self.fleet.as_ref(),
            "fab" => self.fab.as_ref(),
            _ => None,
        }
    }
}

pub struct Server<'a> {
    pub fold: &'a Fold,
    pub who: &'a str,
    pub gate: Option<&'a dyn WriteGate>,
}

impl<'a> Server<'a> {
    pub fn dispatch(&self, op: &str, request: &Value) -> Value {
        match self.dispatch_inner(op, request) {
            Ok(v) | Err(v) => v,
        }
    }

    fn dispatch_inner(&self, op: &str, request: &Value) -> Result<Value, Value> {
        match op {
            "settings.get" => self.op_get(request),
            "settings.get_many" => self.op_get_many(request),
            "settings.snapshot" | "settings.stamped" => self.op_snapshot(request),
            "settings.effective" => self.op_effective(request),
            "settings.explain" => self.op_explain(request),
            "settings.version" => self.op_version(request),
            "settings.set" => self.op_set(request),
            "settings.revert" => self.op_revert(request),
            "settings.cli_read" | "settings.cli_owner" => self.op_cli_read(op, request),
            "settings.cli_write" => self.op_cli_write(request),
            _ => Err(err_resp("unsupported_operation", Some("unknown settings op"))),
        }
    }

    fn require_gate(&self, op: &str) -> Result<&'a dyn WriteGate, Value> {
        self.gate.ok_or_else(|| {
            err_resp(
                "capability_denied",
                Some(&format!("{op} requires authorization")),
            )
        })
    }

    fn resolve(&self, request: &Value, no_project: Option<&str>) -> Result<(&'a Product, Option<String>), Value> {
        let name = request
            .get("product")
            .and_then(Value::as_str)
            .unwrap_or("fleet");
        if !PRODUCTS.contains(&name) {
            return Err(invalid(format!(
                "product must be one of {}",
                PRODUCTS.join(", ")
            )));
        }
        let Some(product) = self.fold.get(name) else {
            return Err(invalid(format!(
                "product {} is not configured",
                val::repr_py(&Value::Str(name.to_string()))
            )));
        };
        let Some(proj_v) = request.get("project") else {
            return Ok((product, None));
        };
        if matches!(proj_v, Value::Null) {
            return Ok((product, None));
        }
        if let Some(op_name) = no_project {
            return Err(invalid(format!("{op_name} has no --project")));
        }
        if product.name != "fab" {
            return Err(invalid(format!(
                "product {} has no --project",
                val::repr_py(&Value::Str(product.name.to_string()))
            )));
        }
        let Some(proj) = proj_v.as_str().filter(|s| !s.is_empty()) else {
            return Err(invalid("project must be a non-empty string"));
        };
        if let Some(why) = products::check_project_name(proj) {
            return Err(invalid(why));
        }
        Ok((product, Some(proj.to_string())))
    }

    fn op_get(&self, request: &Value) -> Result<Value, Value> {
        let (product, project) = self.resolve(request, None)?;
        let key = req_key(request, "settings.get")?;
        let Some((value, source)) = product.lookup(key, project.as_deref()) else {
            return Err(unknown_key(product, key, project.as_deref()));
        };
        let canon = product.cat.resolve_key(key).unwrap_or(key);
        ok_answer(
            product,
            vec![
                ("key", Value::Str(canon.to_string())),
                ("value", value),
                ("source", Value::Str(source)),
            ],
        )
    }

    fn op_get_many(&self, request: &Value) -> Result<Value, Value> {
        let (product, project) = self.resolve(request, None)?;
        let keys = parse_keys(request, "settings.get_many", true)?;
        let mut entries = Vec::with_capacity(keys.len());
        let mut out = Vec::with_capacity(keys.len());
        for key in &keys {
            let Some((value, source)) = product.lookup(key, project.as_deref()) else {
                return Err(unknown_key(product, key, project.as_deref()));
            };
            entries.push((
                key.clone(),
                val::map(vec![("value", value), ("source", Value::Str(source))]),
            ));
            out.extend(cli::get_lines(product, key, project.as_deref()));
        }
        ok_answer(
            product,
            vec![
                ("entries", Value::Object(entries)),
                ("out", Value::Array(out.into_iter().map(Value::Str).collect())),
            ],
        )
    }

    fn op_snapshot(&self, request: &Value) -> Result<Value, Value> {
        let (product, _) = self.resolve(request, Some("settings.snapshot"))?;
        let entries: Vec<(String, Value)> = product
            .entries(None)
            .into_iter()
            .map(|(k, v, s)| (k, val::map(vec![("value", v), ("source", Value::Str(s))])))
            .collect();
        ok_answer(product, vec![("entries", Value::Object(entries))])
    }

    fn op_effective(&self, request: &Value) -> Result<Value, Value> {
        let (product, _) = self.resolve(request, Some("settings.effective"))?;
        let values: Vec<(String, Value)> = product
            .entries(None)
            .into_iter()
            .map(|(k, v, _)| (k, v))
            .collect();
        ok_answer(product, vec![("values", Value::Object(values))])
    }

    fn op_explain(&self, request: &Value) -> Result<Value, Value> {
        let (product, _) = self.resolve(request, Some("settings.explain"))?;
        let key = req_key(request, "settings.explain")?;
        let host = hostbinding::Host::live();
        let Some(lines) = product.explain_lines(key, &host) else {
            return Err(unknown_key(product, key, None));
        };
        let (value, source) = product.lookup(key, None).unwrap();
        let canon = product.cat.resolve_key(key).unwrap_or(key);
        let entry = product.cat.entry(canon).unwrap();
        ok_answer(
            product,
            vec![
                ("key", Value::Str(canon.to_string())),
                ("value", value),
                ("source", Value::Str(source)),
                ("entry", entry.clone()),
                ("lines", str_array(lines)),
            ],
        )
    }

    fn op_version(&self, request: &Value) -> Result<Value, Value> {
        let (product, _) = self.resolve(request, Some("settings.version"))?;
        ok_answer(product, vec![])
    }

    fn op_set(&self, request: &Value) -> Result<Value, Value> {
        let (product, project) = self.resolve(request, None)?;
        let gate = self.require_gate("settings.set")?;
        let scope = require_set_scope(gate)?;
        let key = req_key(request, "settings.set")?;
        let empty = request.get("empty").and_then(val::as_bool).unwrap_or(false);
        let value = match request.get("value") {
            Some(v) => v.clone(),
            None if empty => Value::Array(vec![]),
            None => return Err(invalid("settings.set needs value")),
        };
        let because = req_because(request, "settings.set")?;
        let pin = request.get("pin").and_then(val::as_bool).unwrap_or(false);
        let until = request.get("until").and_then(Value::as_str);
        let expected_version = request.get("expected_version").and_then(val::as_i64);
        let held_by = request.get("held_by").and_then(Value::as_str);
        let accept_loss = request.get("accept_loss").and_then(Value::as_str);
        if held_by.is_some() && accept_loss.is_some() {
            return Err(invalid("name held_by or accept_loss, not both"));
        }
        let other_side = request.get("other_side").and_then(Value::as_str);
        let watches = request.get("watches").and_then(Value::as_str);
        let opts = SetOpts {
            project: project.as_deref(),
            because,
            until,
            pin,
            follow_default: true,
            refuse_clear: !empty,
            expected_version,
            held_by,
            accept_loss,
            other_side,
            watches,
            scope: scope.as_ref(),
            drop_name: None,
            word_edit: None,
            // A page sends the list it shows, with its version: a write that came between is a conflict there.
            replace: true,
            ends_elsewhere: false,
        };
        let admit = |k: &str| gate.admit_key_for(product, k, project.as_deref());
        let admit_value = |k: &str, old: &Value, new: &Value| {
            gate.admit_value_for(product, k, project.as_deref(), old, new)
        };
        match product.set_key_gated(key, value, self.who, &opts, &admit, &admit_value) {
            WriteResult::Wrote {
                out,
                old_value,
                new_value,
                until,
                ..
            } => {
                let canon = product.cat.resolve_key(key).unwrap_or(key);
                let mut lines = out;
                lines.extend(super::swings::note(product, canon));
                let mut fields = vec![
                    ("key", Value::Str(canon.to_string())),
                    ("old", old_value),
                    ("value", new_value),
                    ("lines", str_array(lines)),
                ];
                if let Some(u) = until {
                    fields.push(("until", Value::Str(u)));
                }
                ok_answer(product, fields)
            }
            WriteResult::Unchanged(line) => {
                let canon = product.cat.resolve_key(key).unwrap_or(key);
                let (cur, _) = product
                    .lookup(canon, project.as_deref())
                    .unwrap_or((Value::Null, "default".to_string()));
                ok_answer(
                    product,
                    vec![
                        ("key", Value::Str(canon.to_string())),
                        ("value", cur),
                        ("unchanged", Value::Bool(true)),
                        ("lines", str_array(vec![line])),
                    ],
                )
            }
            WriteResult::Refused(why) => Err(err_resp("refused", Some(&why))),
            WriteResult::VersionConflict => Err(err_resp("VERSION_CONFLICT", None)),
            WriteResult::AdmitDenied(why) => Err(err_resp("capability_denied", Some(&why))),
            WriteResult::UnknownKey(k) => Err(unknown_key(product, &k, project.as_deref())),
        }
    }

    fn op_revert(&self, request: &Value) -> Result<Value, Value> {
        let (product, project) = self.resolve(request, None)?;
        let gate = self.require_gate("settings.revert")?;
        let scope = require_revert_scope(gate)?;
        let set_as = may_set(gate);
        let because = req_because(request, "settings.revert")?;
        let has_key = request.get("key").is_some();
        let has_keys = request.get("keys").is_some();
        let all = request.get("all").and_then(val::as_bool).unwrap_or(false);
        if usize::from(has_key) + usize::from(has_keys) + usize::from(all) != 1 {
            return Err(invalid("settings.revert needs exactly one of key, keys, or all"));
        }
        let keys_vec: Option<Vec<String>> = if has_key {
            Some(vec![req_key(request, "settings.revert")?.to_string()])
        } else if has_keys {
            Some(parse_keys(request, "settings.revert", false)?)
        } else {
            None
        };
        let opts = RevertOpts {
            project: project.as_deref(),
            because,
            expected_version: request.get("expected_version").and_then(val::as_i64),
            held_by: request.get("held_by").and_then(Value::as_str),
            accept_loss: request.get("accept_loss").and_then(Value::as_str),
            scope: scope.as_ref(),
            to_default: request.get("default").and_then(val::as_bool).unwrap_or(false),
            set_as: Some(set_as.as_ref().map(Option::as_ref).map_err(|&why| why)),
            ..RevertOpts::default()
        };
        let admit = |k: &str| gate.admit_key_for(product, k, project.as_deref());
        let admit_value = |k: &str, old: &Value, new: &Value| {
            gate.admit_value_for(product, k, project.as_deref(), old, new)
        };
        match product.revert_keys_gated(keys_vec.as_deref(), all, self.who, &opts, &admit, &admit_value) {
            WriteResult::Wrote { out, .. } => ok_answer(product, vec![("lines", str_array(out))]),
            WriteResult::Unchanged(line) => ok_answer(
                product,
                vec![
                    ("unchanged", Value::Bool(true)),
                    ("lines", str_array(vec![line])),
                ],
            ),
            WriteResult::Refused(why) => Err(err_resp("refused", Some(&why))),
            WriteResult::VersionConflict => Err(err_resp("VERSION_CONFLICT", None)),
            WriteResult::AdmitDenied(why) => Err(err_resp("capability_denied", Some(&why))),
            WriteResult::UnknownKey(k) => Err(unknown_key(product, &k, project.as_deref())),
        }
    }

    fn op_cli_read(&self, op: &str, request: &Value) -> Result<Value, Value> {
        let (product, _) = self.resolve(request, Some(op))?;
        let argv = parse_argv(request)?;
        if let Some(answer) = fabd_answer(product, &argv, |_| Ok(())) {
            return answer;
        }
        let project = cli::project_flag(&argv);
        let may = |key: &str, old: &Value, new: &Value| self.may_change(product, project.as_deref(), key, old, new);
        let (rc, out, err) = cli::cli_choices(product, &argv, &may).unwrap_or_else(|| cli::cli_read(product, &argv, self.who));
        cli_answer(product, rc, out, err)
    }

    /// Whether a `set` of this caller would be admitted, asked of the judges the write asks, in its order.
    fn may_change(&self, product: &Product, project: Option<&str>, key: &str, old: &Value, new: &Value) -> Result<(), String> {
        let gate = self.gate.ok_or("no caller")?;
        if let (Some(scope), Some(entry)) = (may_set(gate)?, product.cat.entry(key)) {
            scope.preflight_entry((product.name, project, key, entry, product.cat.is_project_scoped(key)), new, None)?;
        }
        gate.admit_key_for(product, key, project)?;
        gate.admit_value_for(product, key, project, old, new)
    }

    fn op_cli_write(&self, request: &Value) -> Result<Value, Value> {
        let (product, _) = self.resolve(request, Some("settings.cli_write"))?;
        let argv = parse_argv(request)?;
        if cli::asks_help(&argv) {
            return cli_answer(product, 0, vec![product.usage.to_string()], vec![]);
        }
        let sub = argv.first().map_or("", String::as_str);
        let gate = self.require_gate("settings.cli_write")?;
        let scope = match sub {
            "set" => require_set_scope(gate)?,
            "revert" => require_revert_scope(gate)?,
            _ => {
                return cli_answer(
                    product,
                    2,
                    vec![],
                    vec![format!(
                        "{} settings: unknown write subverb '{sub}' ({})",
                        product.name, product.usage
                    )],
                );
            }
        };
        let cli_project = (product.name == "fab").then(|| cli::project_flag(&argv)).flatten();
        let admit = |k: &str| gate.admit_key_for(product, k, cli_project.as_deref());
        let admit_value = |k: &str, old: &Value, new: &Value| {
            gate.admit_value_for(product, k, cli_project.as_deref(), old, new)
        };
        // A scoped caller too: fabd judges its caller by its own rights and names the one that is missing.
        if let Some(answer) = fabd_answer(product, &argv, admit) {
            return answer;
        }
        let set_as = may_set(gate);
        let set_as = (sub == "revert").then(|| set_as.as_ref().map(Option::as_ref).map_err(|&why| why));
        match cli::cli_write_gated(product, &argv, self.who, &admit, &admit_value, scope.as_ref(), set_as) {
            CliWriteOutcome::Wrote { rc, out, err } => cli_answer(product, rc, out, err),
            CliWriteOutcome::Unchanged(line) => cli_answer(product, 0, vec![line], vec![]),
            CliWriteOutcome::AdmitDenied(why) => Err(err_resp("capability_denied", Some(&why))),
        }
    }
}

/// What the caller of a revert may `set` with: putting an earlier value back is a set of it.
fn may_set(gate: &dyn WriteGate) -> Result<Option<Scope>, &'static str> {
    require_set_scope(gate).map_err(|_| "caller lacks settings.set")
}

fn require_set_scope(gate: &dyn WriteGate) -> Result<Option<Scope>, Value> {
    if gate.has_cap("settings.set") {
        Ok(None)
    } else if let Some(s) = gate.scope() {
        Ok(Some(s))
    } else {
        Err(err_resp("capability_denied", Some("caller lacks settings.set")))
    }
}

fn require_revert_scope(gate: &dyn WriteGate) -> Result<Option<Scope>, Value> {
    if gate.has_cap("settings.revert") {
        Ok(None)
    } else if let Some(s) = gate.scope() {
        Ok(Some(s))
    } else {
        Err(err_resp("capability_denied", Some("caller lacks settings.revert")))
    }
}

fn req_key<'r>(request: &'r Value, op: &str) -> Result<&'r str, Value> {
    request
        .get("key")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid(format!("{op} needs a string key")))
}

fn req_because<'r>(request: &'r Value, op: &str) -> Result<&'r str, Value> {
    request
        .get("because")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid(format!("{op} needs non-empty because")))
}

fn str_array(items: Vec<String>) -> Value {
    Value::Array(items.into_iter().map(Value::Str).collect())
}

fn cli_answer(product: &Product, rc: i64, out: Vec<String>, err: Vec<String>) -> Result<Value, Value> {
    ok_answer(
        product,
        vec![
            ("rc", Value::Int(rc.to_string())),
            ("out", str_array(out)),
            ("err", str_array(err)),
        ],
    )
}

/// The answer to a verb on a key only fabd reads: `fabd` is the call the caller's client makes there. rc and err are for a
/// client that does not know the field: it says that nothing was written, or read, here.
fn fabd_answer(product: &Product, argv: &[String], admit: impl Fn(&str) -> Result<(), String>) -> Option<Result<Value, Value>> {
    let sub = argv.first().map_or("", String::as_str);
    let refused = |why: &str| vec![format!("{} settings {sub}: REFUSED; nothing written: {why}", product.name)];
    let (out, ask) = match cli::fabd_ask(product, argv)? {
        Ok(asked) => asked,
        Err(why) => return Some(cli_answer(product, 1, refused(&why), vec![])),
    };
    let key = ask.get("key").and_then(Value::as_str).unwrap_or_default();
    if let Err(why) = admit(key) {
        return Some(Err(err_resp("capability_denied", Some(&why))));
    }
    let why = cli::fabd_only(product.name, key);
    let err = if matches!(sub, "set" | "revert") { refused(&why) } else { vec![format!("{} settings {sub}: {why}", product.name)] };
    Some(ok_answer(product, vec![("rc", Value::Int("1".to_string())), ("out", str_array(out)), ("err", str_array(err)), ("fabd", ask)]))
}

fn parse_argv(request: &Value) -> Result<Vec<String>, Value> {
    let Some(items) = request.get("argv").and_then(val::as_list) else {
        return Err(invalid("argv must be a list of strings"));
    };
    if items.len() > MAX_ARGV {
        return Err(invalid(format!("argv may have at most {MAX_ARGV} tokens")));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(s) = item.as_str() else {
            return Err(invalid("argv tokens must be strings"));
        };
        if s.len() > MAX_ARGV_TOKEN {
            return Err(invalid(format!(
                "argv token exceeds {MAX_ARGV_TOKEN} bytes"
            )));
        }
        out.push(s.to_string());
    }
    Ok(out)
}

fn parse_keys(request: &Value, op: &str, empty_ok: bool) -> Result<Vec<String>, Value> {
    let bad = || {
        invalid(format!(
            "{op} needs a {}list of at most {MAX_KEYS} string keys",
            if empty_ok { "" } else { "non-empty " }
        ))
    };
    let Some(items) = request.get("keys").and_then(val::as_list) else {
        return Err(bad());
    };
    if (items.is_empty() && !empty_ok) || items.len() > MAX_KEYS {
        return Err(bad());
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str() {
            Some(s) if !s.is_empty() => out.push(s.to_string()),
            _ => return Err(bad()),
        }
    }
    Ok(out)
}

fn ok_answer(product: &Product, mut data: Vec<(&str, Value)>) -> Result<Value, Value> {
    let ver = product
        .version()
        .map_err(|e| err_resp("version_unreadable", Some(&e)))?;
    data.push(("version", Value::Int(ver.to_string())));
    data.push(("product", Value::Str(product.name.to_string())));
    Ok(val::map(vec![("ok", Value::Bool(true)), ("data", val::map(data))]))
}

fn invalid(detail: impl Into<String>) -> Value {
    err_resp("invalid_request", Some(&detail.into()))
}

fn unknown_key(product: &Product, key: &str, project: Option<&str>) -> Value {
    let detail = if let Some(place) = product.cat.read_elsewhere.get(key) {
        format!(
            "{key} is still live, read elsewhere (not managed by `{} settings`): {place}",
            product.name
        )
    } else {
        let mut detail = match product.cat.absent_why(key) {
            Some(why) => format!(
                "{key} is not a {} settings key ({} settings explain lists them; {why})",
                product.name, product.name
            ),
            None => format!("{key} is not a {} settings key ({})", product.name, product.not_a_key(key, "set")),
        };
        if let Some(note) = product.dead_key_note(key, project) {
            detail.push_str(&note);
        }
        detail
    };
    err_resp("unknown_key", Some(&detail))
}

fn err_resp(code: &str, detail: Option<&str>) -> Value {
    let mut pairs = vec![
        ("ok", Value::Bool(false)),
        ("error", Value::Str(code.to_string())),
    ];
    if let Some(d) = detail {
        pairs.push(("detail", Value::Str(d.to_string())));
    }
    val::map(pairs)
}
