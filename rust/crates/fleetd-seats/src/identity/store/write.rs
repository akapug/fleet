//! The identity writer: one operation, one transaction (`_apply_operation`, `storage.py:913-1040`), and
//! the enrolment write gen5's first slice ships (`seatauth._enrol`, `seatauth.py:620-640`).
//!
//! ## One transaction, and what "one" means here
//!
//! `apply_operation` runs inside `Driver::execute_in_tx`, which is `BEGIN IMMEDIATE` … `COMMIT` and
//! rolls the whole body back on any `Err`. A body that writes a principal and then fails on the key's
//! uniqueness leaves NO row: that is the tooth `write.rs`'s round-trip and fail-closed tests hold.
//! The steps, in gen3's order:
//!
//! 1. authorize the verb against the caller's context (`storage._authorize`, `:722-760`), inside the
//!    same transaction as the write;
//! 2. greet a replayed identity key: same payload hash returns the stored receipt, a different one is
//!    `PAYLOAD_CONFLICT` (never a second write);
//! 3. take the next `commit_seq`, insert the `operations` row, run the caller's mutate;
//! 4. encode the result canonically (a non-canonical or oversized result rolls everything back);
//! 5. write the receipt and append the audit event, whose hash chains the previous event's.
//!
//! ## What is not reproduced, and why it fails closed
//!
//! gen3 installs a SQLite authorizer so a mutate body can only write the tables its verb owns
//! (`_callback_authorizer`). This port reproduces that narrowing through [`Tx::narrow_writes`]: the
//! vendored rusqlite driver turns it into a real authorizer, so a body that writes outside its verb's
//! tables is refused by the engine with `MUTATION_DENIED`; a scripted fake ignores it. The
//! payload/result/receipt byte bounds, the item and depth bounds, and the family/project scope check
//! on a payload are reproduced too, in [`super::model`] and below.

use fleetd_infra::crypto;
use serde_json::{Map, Value};

use super::code;
use super::driver::{Driver, Sql, Tx, WriteScope};
use super::model::{self, Limits, HASH_VERSION, PROTOCOL_VERSION, SCHEMA_VERSION};
use super::open::{space_left, Opened};
use super::StoreError;

/// The verb's own tables, as gen3's authorizer narrows them (`_IDENTITY_VERBS`, `storage.py:77-81`).
/// A verb outside this set may write only the writer's own log.
fn write_scope(verb: &str) -> WriteScope {
    if matches!(
        verb,
        "identity.add" | "identity.revoke" | "identity.bind" | "identity.rename" | "session.open"
    ) {
        WriteScope::Identity
    } else {
        WriteScope::None
    }
}

/// Who is writing, as the store read it from a proved key (`Store._context`, `storage.py:691-720`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    /// `principal_id`.
    pub principal_id: String,
    /// `project_id`.
    pub project_id: String,
    /// `repo_id`, or `None` for a project-wide identity.
    pub repo_id: Option<String>,
    /// `session_id`.
    pub session_id: String,
    /// The capabilities the proof earned (before any deny policy).
    pub capabilities: Vec<String>,
    /// `seat_id`, when the key is a seat.
    pub seat_id: Option<String>,
    /// `incarnation_id`, when the session has one.
    pub incarnation_id: Option<String>,
    /// `team_id`, when the proof named one: [`authorize`] refuses a caller whose project has since moved team.
    pub team_id: Option<String>,
    /// `name` (the label).
    pub name: Option<String>,
    /// `public_key_hex` of the proved key.
    pub public_key_hex: Option<String>,
}

impl Context {
    /// The store's context for a proved caller: the identity row the front attested (`Store._context`,
    /// `storage.py:700-719`). A row missing its principal, project or session is no context: `AUTH_DENIED`, as gen3
    /// refuses it. The row is only who the caller claims to be; [`authorize`] decides what it still holds.
    pub fn from_caller(caller: &Value) -> Result<Context, StoreError> {
        let text = |key: &str| caller.get(key).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_owned);
        let denied = || StoreError::new(code::AUTH_DENIED, "the proved caller carries no principal, project and session");
        Ok(Context {
            principal_id: text("principal_id").ok_or_else(denied)?,
            project_id: text("project_id").ok_or_else(denied)?,
            repo_id: text("repo_id"),
            session_id: text("session_id").ok_or_else(denied)?,
            capabilities: caller
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|caps| caps.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default(),
            seat_id: text("seat_id"),
            incarnation_id: text("incarnation_id"),
            team_id: text("team_id"),
            name: text("name"),
            public_key_hex: text("public_key_hex"),
        })
    }

    /// The payload's own scope keys must match the caller's (`storage.py:1024-1027`): a payload naming a
    /// project, repo, principal, session, team or incarnation that is not the caller's is `AUTH_DENIED`.
    fn check_payload_scope(&self, payload: &Map<String, Value>) -> Result<(), StoreError> {
        let pairs = [
            ("project_id", Some(self.project_id.as_str())),
            ("repo_id", self.repo_id.as_deref()),
            ("principal_id", Some(self.principal_id.as_str())),
            ("session_id", Some(self.session_id.as_str())),
            ("team_id", None),
            ("incarnation_id", self.incarnation_id.as_deref()),
        ];
        for (key, mine) in pairs {
            if let Some(theirs) = payload.get(key) {
                let same = match (theirs.as_str(), mine) {
                    (Some(a), Some(b)) => a == b,
                    (None, None) => theirs.is_null(),
                    _ => false,
                };
                if !same {
                    return Err(StoreError::bare(code::AUTH_DENIED));
                }
            }
        }
        Ok(())
    }
}

/// One committed operation's receipt (`_apply_operation`'s receipt object, `storage.py:1030-1035`).
#[derive(Debug, Clone, PartialEq)]
pub struct Receipt {
    /// The store's domain id.
    pub domain_id: String,
    /// The operation id.
    pub op_id: String,
    /// The project.
    pub project_id: String,
    /// The writing principal.
    pub principal_id: String,
    /// The repo, or `None`.
    pub repo_id: Option<String>,
    /// The operation namespace.
    pub namespace: String,
    /// The idempotency key.
    pub key: String,
    /// The verb.
    pub verb: String,
    /// The hash version.
    pub hash_version: String,
    /// The payload hash.
    pub payload_hash: String,
    /// The writer epoch that accepted it.
    pub writer_epoch: i64,
    /// The commit sequence.
    pub commit_seq: i64,
    /// The result the mutate body returned.
    pub result: Value,
}

/// A verb's result, as the receipt carries it.
pub type Mutation<'a> = &'a mut dyn FnMut(&mut dyn Tx) -> Result<Value, StoreError>;

/// The read-only check an operation runs inside its transaction before a replay is answered.
pub type Validation<'a> = &'a mut dyn FnMut(&mut dyn Tx) -> Result<(), StoreError>;

/// Authorize `capability` for `context` inside `tx` (`Store._authorize`, `storage.py:722-760`).
///
/// The capability must be held; the session and (for a seat) its incarnation must be ACTIVE; a proved
/// key must still be bound to this principal/project/session and unrevoked; and a grant must exist for
/// the caller's `(principal, project, repo, capability)` unrevoked. Every failure is `AUTH_DENIED`
/// with a sentence that says which of those it was and never echoes a key or a grant's id.
pub fn authorize(
    tx: &mut dyn Tx,
    context: &Context,
    capability: &str,
) -> Result<(), StoreError> {
    if !context.capabilities.iter().any(|c| c == capability) {
        return Err(StoreError::new(
            code::AUTH_DENIED,
            format!("{capability} is not held by this key"),
        ));
    }
    let session = tx.query_one(
        "SELECT s.incarnation_id,p.team_id FROM sessions s JOIN projects p USING(project_id) \
         WHERE s.project_id=? AND s.session_id=? AND s.principal_id=? AND s.state='ACTIVE' \
         AND (s.incarnation_id IS NULL OR EXISTS (SELECT 1 FROM seat_incarnations i \
         WHERE i.project_id=s.project_id AND i.incarnation_id=s.incarnation_id \
         AND i.principal_id=s.principal_id AND i.state='ACTIVE'))",
        &[
            Sql::Text(context.project_id.clone()),
            Sql::Text(context.session_id.clone()),
            Sql::Text(context.principal_id.clone()),
        ],
    )?;
    let Some(session) = session else {
        return Err(StoreError::new(
            code::AUTH_DENIED,
            format!("{capability}: the session or actor binding is not active"),
        ));
    };
    let incarnation = session.first().and_then(Sql::as_text);
    if let Some(want) = context.incarnation_id.as_deref() {
        if incarnation != Some(want) {
            return Err(StoreError::new(
                code::AUTH_DENIED,
                format!("{capability}: the session's incarnation is not the caller's"),
            ));
        }
    }
    // gen3 `storage.py:734`: a context naming a team is bound to it; a project since moved to another team admits nothing.
    if let Some(want) = context.team_id.as_deref() {
        if session.get(1).and_then(Sql::as_text) != Some(want) {
            return Err(StoreError::new(
                code::AUTH_DENIED,
                format!("{capability}: the project's team is not the caller's"),
            ));
        }
    }
    if let Some(key) = context.public_key_hex.as_deref() {
        let bound = tx.query_one(
            "SELECT 1 FROM identity_keys WHERE public_key_hex=? AND principal_id=? AND project_id=? \
             AND session_id=? AND revoked=0",
            &[
                Sql::Text(key.to_owned()),
                Sql::Text(context.principal_id.clone()),
                Sql::Text(context.project_id.clone()),
                Sql::Text(context.session_id.clone()),
            ],
        )?;
        if bound.is_none() {
            return Err(StoreError::new(
                code::AUTH_DENIED,
                format!("{capability}: the proved key is revoked or no longer bound to this session"),
            ));
        }
    }
    let grant = tx.query_one(
        "SELECT 1 FROM grants WHERE principal_id=? AND project_id=? AND repo_id IS ? \
         AND capability=? AND revoked=0 LIMIT 1",
        &[
            Sql::Text(context.principal_id.clone()),
            Sql::Text(context.project_id.clone()),
            context.repo_id.clone().map(Sql::Text).unwrap_or(Sql::Null),
            Sql::Text(capability.to_owned()),
        ],
    )?;
    if grant.is_none() {
        return Err(StoreError::new(
            code::AUTH_DENIED,
            format!("{capability}: no active grant for this project/repository"),
        ));
    }
    Ok(())
}

/// Recheck a proved caller against the store now: [`authorize`] alone, in its own transaction, writing nothing. A read
/// that answers from a caller row the front attested earlier runs this first (gen3 `projectmap.read` calls
/// `_authorize` inside its read). Its cost is the three primary-key or indexed point reads [`authorize`] makes.
pub fn recheck<D: Driver>(store: &mut Opened<D>, context: &Context, capability: &str) -> Result<(), StoreError> {
    store.driver.execute_in_tx(&mut |tx| authorize(tx, context, capability))
}

/// Apply one operation, or return the receipt a prior identical one committed.
///
/// `validate` runs read-only inside the transaction BEFORE a replay is answered, so a delegated grant
/// that has since been withdrawn still refuses even though the mutation need not run again
/// (`storage.py:115-129`). `mutate` runs only when the operation is new.
#[allow(clippy::too_many_arguments)]
pub fn apply_operation<D: Driver>(
    store: &mut Opened<D>,
    context: &Context,
    namespace: &str,
    key: &str,
    verb: &str,
    payload: &Map<String, Value>,
    limits: &Limits,
    validate: Option<Validation<'_>>,
    mutate: Mutation<'_>,
) -> Result<Receipt, StoreError> {
    apply_with_policy(store, context, namespace, key, verb, verb, write_scope(verb), payload, limits, validate, mutate)
}

/// The scoped issuer has its own durable verb; authorization uses an existing grant on the actor.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_scope_issue<D: Driver>(
    store: &mut Opened<D>,
    context: &Context,
    namespace: &str,
    key: &str,
    payload: &Map<String, Value>,
    limits: &Limits,
    validate: Validation<'_>,
    mutate: Mutation<'_>,
) -> Result<Receipt, StoreError> {
    apply_with_policy(
        store, context, namespace, key, super::scope::ISSUE, "identity.add", WriteScope::ScopeIssue,
        payload, limits, Some(validate), mutate,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_scope_retire<D: Driver>(
    store: &mut Opened<D>,
    context: &Context,
    namespace: &str,
    key: &str,
    payload: &Map<String, Value>,
    limits: &Limits,
    validate: Validation<'_>,
    mutate: Mutation<'_>,
) -> Result<Receipt, StoreError> {
    apply_with_policy(
        store, context, namespace, key, super::scope::RETIRE, "identity.revoke", WriteScope::ScopeRetire,
        payload, limits, Some(validate), mutate,
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_with_policy<D: Driver>(
    store: &mut Opened<D>,
    context: &Context,
    namespace: &str,
    key: &str,
    verb: &str,
    capability: &str,
    scope: WriteScope,
    payload: &Map<String, Value>,
    limits: &Limits,
    mut validate: Option<Validation<'_>>,
    mutate: Mutation<'_>,
) -> Result<Receipt, StoreError> {
    for word in [namespace, key, verb] {
        model::check_id(word, limits)?;
    }
    if payload.len() > limits.max_json_items {
        return Err(StoreError::bare(code::INPUT_LIMIT));
    }
    let payload_value = Value::Object(payload.clone());
    let payload_bytes = model::canonical(&payload_value, limits.max_payload_bytes, limits)?;
    let semantic: Value = serde_json::from_slice(&payload_bytes)
        .map_err(|_| StoreError::bare(code::INVALID_INPUT))?;
    let Some(semantic) = semantic.as_object() else {
        return Err(StoreError::bare(code::INVALID_INPUT));
    };
    context.check_payload_scope(semantic)?;
    let namespace = namespace.to_owned();
    let key = key.to_owned();
    let verb = verb.to_owned();
    let domain_id = store.opening.domain_id.clone();
    let epoch = store.opening.writer_epoch;
    let root = store.root.clone();
    let limits = *limits;
    let mut outcome: Option<Receipt> = None;

    space_left(&root, &limits)?;
    store.driver.execute_in_tx(&mut |tx| {
        authorize(tx, context, capability)?;
        if let Some(validate) = validate.as_deref_mut() {
            // gen3 runs `validate` with an EMPTY writable set (`_writable = frozenset()`,
            // `storage.py:969`), so a validation body that writes anything is refused; the scope
            // starts at `None` for exactly that reason.
            tx.narrow_writes(WriteScope::None);
            validate(tx)?;
        }
        let semantic = semantic.clone();
        let digest = {
            let mut hashed = Map::new();
            hashed.insert("hash_version".to_owned(), Value::String(HASH_VERSION.to_owned()));
            hashed.insert("verb".to_owned(), Value::String(verb.clone()));
            hashed.insert(
                "team_id".to_owned(),
                Value::String(team_of(tx, context)?),
            );
            hashed.insert("project_id".to_owned(), Value::String(context.project_id.clone()));
            hashed.insert(
                "repo_id".to_owned(),
                context.repo_id.clone().map(Value::String).unwrap_or(Value::Null),
            );
            hashed.insert("payload".to_owned(), Value::Object(semantic));
            let bytes = model::canonical(&Value::Object(hashed), limits.max_receipt_bytes, &limits)?;
            crypto::sha256_hex(&bytes)
        };
        let existing = lookup(tx, context, &namespace, &key)?;
        if let Some(found) = existing {
            if found.verb != verb || found.repo_id != context.repo_id || found.payload_hash != digest {
                return Err(StoreError::new(
                    code::PAYLOAD_CONFLICT,
                    "this idempotency key already names a different payload",
                ));
            }
            outcome = Some(decode_receipt(
                tx,
                &domain_id,
                context,
                &namespace,
                &key,
                &verb,
                &digest,
                &found,
                &limits,
            )?);
            return Ok(());
        }
        tx.execute("UPDATE authority SET commit_seq=commit_seq+1 WHERE singleton=1", &[])?;
        let seq = tx
            .query_one("SELECT commit_seq FROM authority WHERE singleton=1", &[])?
            .and_then(|row| row.first().and_then(Sql::as_int))
            .ok_or_else(|| StoreError::bare(code::SCHEMA_UNSAFE))?;
        let op_id = model::fresh_id()?;
        tx.execute(
            "INSERT INTO operations VALUES (?,?,?,?,?,?,?,?,?,?,?)",
            &[
                Sql::Text(context.project_id.clone()),
                Sql::Text(op_id.clone()),
                Sql::Text(context.principal_id.clone()),
                context.repo_id.clone().map(Sql::Text).unwrap_or(Sql::Null),
                Sql::Text(namespace.clone()),
                Sql::Text(key.clone()),
                Sql::Text(verb.clone()),
                Sql::Text(HASH_VERSION.to_owned()),
                Sql::Text(digest.clone()),
                Sql::Int(epoch),
                Sql::Int(seq),
            ],
        )?;
        // The verb's own tables open here, exactly as gen3 sets `_writable` before `mutate`.
        tx.narrow_writes(scope);
        let result = mutate(tx)?;
        let result_bytes = model::canonical(&result, limits.max_result_bytes, &limits)?;
        let result_value: Value = serde_json::from_slice(&result_bytes)
            .map_err(|_| StoreError::bare(code::INVALID_INPUT))?;
        let receipt = Receipt {
            domain_id: domain_id.clone(),
            op_id: op_id.clone(),
            project_id: context.project_id.clone(),
            principal_id: context.principal_id.clone(),
            repo_id: context.repo_id.clone(),
            namespace: namespace.clone(),
            key: key.clone(),
            verb: verb.clone(),
            hash_version: HASH_VERSION.to_owned(),
            payload_hash: digest.clone(),
            writer_epoch: epoch,
            commit_seq: seq,
            result: result_value,
        };
        let encoded = encode_receipt(&receipt, &limits)?;
        tx.execute(
            "INSERT INTO receipts VALUES (?,?,?)",
            &[
                Sql::Text(context.project_id.clone()),
                Sql::Text(op_id.clone()),
                Sql::Blob(encoded.clone()),
            ],
        )?;
        let previous = tx
            .query_one("SELECT event_hash FROM audit_outbox ORDER BY seq DESC LIMIT 1", &[])?
            .and_then(|row| row.first().and_then(Sql::as_text).map(str::to_owned))
            .unwrap_or_else(|| "0".repeat(64));
        let mut event = Map::new();
        event.insert("event_id".to_owned(), Value::String(model::fresh_id()?));
        event.insert("op_id".to_owned(), Value::String(op_id.clone()));
        event.insert("project_id".to_owned(), Value::String(context.project_id.clone()));
        event.insert("commit_seq".to_owned(), Value::Number(seq.into()));
        event.insert("writer_epoch".to_owned(), Value::Number(epoch.into()));
        event.insert("verb".to_owned(), Value::String(verb.clone()));
        event.insert("payload_hash".to_owned(), Value::String(digest.clone()));
        event.insert(
            "receipt_hash".to_owned(),
            Value::String(crypto::sha256_hex(&encoded)),
        );
        event.insert("hash_version".to_owned(), Value::String(HASH_VERSION.to_owned()));
        let event_bytes =
            model::canonical(&Value::Object(event), limits.max_receipt_bytes, &limits)?;
        let previous_raw = crypto::hex_decode_lower(&previous)
            .ok_or_else(|| StoreError::bare(code::SCHEMA_UNSAFE))?;
        let event_hash = crypto::sha256_hex(&[previous_raw.as_slice(), event_bytes.as_slice()].concat());
        let event_value: Value = serde_json::from_slice(&event_bytes)
            .map_err(|_| StoreError::bare(code::INVALID_INPUT))?;
        let event_id = event_value
            .get("event_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        tx.execute(
            "INSERT INTO audit_outbox VALUES (?,?,?,?,?,?,?)",
            &[
                Sql::Int(seq),
                Sql::Text(event_id),
                Sql::Text(context.project_id.clone()),
                Sql::Text(op_id),
                Sql::Blob(event_bytes),
                Sql::Text(previous),
                Sql::Text(event_hash),
            ],
        )?;
        outcome = Some(receipt);
        Ok(())
    })?;
    outcome.ok_or_else(|| StoreError::bare(code::STORAGE_IO))
}

struct Found {
    verb: String,
    repo_id: Option<String>,
    payload_hash: String,
    encoded: Vec<u8>,
    op_id: String,
    commit_seq: i64,
    writer_epoch: i64,
}

fn lookup(
    tx: &mut dyn Tx,
    context: &Context,
    namespace: &str,
    key: &str,
) -> Result<Option<Found>, StoreError> {
    let row = tx.query_one(
        "SELECT o.verb,o.repo_id,o.hash_version,o.payload_hash,r.encoded_receipt,o.op_id,o.commit_seq,o.writer_epoch \
         FROM operations o JOIN receipts r USING(project_id,op_id) \
         WHERE o.project_id=? AND o.principal_id=? AND o.key_namespace=? AND o.idempotency_key=?",
        &[
            Sql::Text(context.project_id.clone()),
            Sql::Text(context.principal_id.clone()),
            Sql::Text(namespace.to_owned()),
            Sql::Text(key.to_owned()),
        ],
    )?;
    let Some(row) = row else { return Ok(None) };
    let verb = row.first().and_then(Sql::as_text).unwrap_or_default().to_owned();
    let repo_id = row.get(1).and_then(Sql::as_text).map(str::to_owned);
    let hash_version = row.get(2).and_then(Sql::as_text).unwrap_or_default();
    if hash_version != HASH_VERSION {
        return Err(StoreError::bare(code::SCHEMA_UNSAFE));
    }
    Ok(Some(Found {
        verb,
        repo_id,
        payload_hash: row.get(3).and_then(Sql::as_text).unwrap_or_default().to_owned(),
        encoded: row.get(4).and_then(Sql::as_blob).unwrap_or_default().to_vec(),
        op_id: row.get(5).and_then(Sql::as_text).unwrap_or_default().to_owned(),
        commit_seq: row.get(6).and_then(Sql::as_int).unwrap_or(0),
        writer_epoch: row.get(7).and_then(Sql::as_int).unwrap_or(0),
    }))
}

pub(super) fn team_of(tx: &mut dyn Tx, context: &Context) -> Result<String, StoreError> {
    let row = tx.query_one(
        "SELECT team_id FROM projects WHERE project_id=?",
        &[Sql::Text(context.project_id.clone())],
    )?;
    Ok(row
        .and_then(|r| r.first().and_then(Sql::as_text).map(str::to_owned))
        .unwrap_or_default())
}

fn receipt_value(receipt: &Receipt) -> Value {
    let mut map = Map::new();
    map.insert("domain_id".to_owned(), Value::String(receipt.domain_id.clone()));
    map.insert("op_id".to_owned(), Value::String(receipt.op_id.clone()));
    map.insert("project_id".to_owned(), Value::String(receipt.project_id.clone()));
    map.insert("principal_id".to_owned(), Value::String(receipt.principal_id.clone()));
    map.insert(
        "repo_id".to_owned(),
        receipt.repo_id.clone().map(Value::String).unwrap_or(Value::Null),
    );
    map.insert("namespace".to_owned(), Value::String(receipt.namespace.clone()));
    map.insert("key".to_owned(), Value::String(receipt.key.clone()));
    map.insert("verb".to_owned(), Value::String(receipt.verb.clone()));
    map.insert("hash_version".to_owned(), Value::String(receipt.hash_version.clone()));
    map.insert("payload_hash".to_owned(), Value::String(receipt.payload_hash.clone()));
    map.insert("writer_epoch".to_owned(), Value::Number(receipt.writer_epoch.into()));
    map.insert("commit_seq".to_owned(), Value::Number(receipt.commit_seq.into()));
    map.insert("schema_version".to_owned(), Value::Number(SCHEMA_VERSION.into()));
    map.insert("protocol_version".to_owned(), Value::Number(PROTOCOL_VERSION.into()));
    map.insert("outcome".to_owned(), Value::String("ACCEPTED".to_owned()));
    map.insert("result".to_owned(), receipt.result.clone());
    Value::Object(map)
}

fn encode_receipt(receipt: &Receipt, limits: &Limits) -> Result<Vec<u8>, StoreError> {
    model::canonical(&receipt_value(receipt), limits.max_receipt_bytes, limits)
}

#[allow(clippy::too_many_arguments)]
fn decode_receipt(
    tx: &mut dyn Tx,
    domain_id: &str,
    context: &Context,
    namespace: &str,
    key: &str,
    verb: &str,
    digest: &str,
    found: &Found,
    limits: &Limits,
) -> Result<Receipt, StoreError> {
    let _ = tx;
    if found.encoded.len() > limits.max_receipt_bytes {
        return Err(StoreError::bare(code::SCHEMA_UNSAFE));
    }
    let value: Value = serde_json::from_slice(&found.encoded)
        .map_err(|_| StoreError::bare(code::SCHEMA_UNSAFE))?;
    let Some(object) = value.as_object() else {
        return Err(StoreError::bare(code::SCHEMA_UNSAFE));
    };
    let schema_ok = matches!(
        object.get("schema_version").and_then(Value::as_i64),
        Some(2) | Some(SCHEMA_VERSION)
    );
    let fixed: [(&str, Value); 12] = [
        ("domain_id", Value::String(domain_id.to_owned())),
        ("op_id", Value::String(found.op_id.clone())),
        ("project_id", Value::String(context.project_id.clone())),
        ("principal_id", Value::String(context.principal_id.clone())),
        (
            "repo_id",
            context.repo_id.clone().map(Value::String).unwrap_or(Value::Null),
        ),
        ("namespace", Value::String(namespace.to_owned())),
        ("key", Value::String(key.to_owned())),
        ("verb", Value::String(verb.to_owned())),
        ("hash_version", Value::String(HASH_VERSION.to_owned())),
        ("payload_hash", Value::String(digest.to_owned())),
        ("writer_epoch", Value::Number(found.writer_epoch.into())),
        ("commit_seq", Value::Number(found.commit_seq.into())),
    ];
    let mut expected: Map<String, Value> = fixed.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    expected.insert(
        "schema_version".to_owned(),
        object.get("schema_version").cloned().unwrap_or(Value::Null),
    );
    expected.insert("protocol_version".to_owned(), Value::Number(PROTOCOL_VERSION.into()));
    expected.insert("outcome".to_owned(), Value::String("ACCEPTED".to_owned()));
    let shape_ok = schema_ok
        && object.len() == expected.len() + 1
        && expected.iter().all(|(k, v)| object.get(k) == Some(v));
    let canonical_ok = model::canonical(&value, limits.max_receipt_bytes, limits)
        .map(|bytes| bytes == found.encoded)
        .unwrap_or(false);
    if !shape_ok || !canonical_ok {
        return Err(StoreError::bare(code::SCHEMA_UNSAFE));
    }
    Ok(Receipt {
        domain_id: domain_id.to_owned(),
        op_id: found.op_id.clone(),
        project_id: context.project_id.clone(),
        principal_id: context.principal_id.clone(),
        repo_id: context.repo_id.clone(),
        namespace: namespace.to_owned(),
        key: key.to_owned(),
        verb: verb.to_owned(),
        hash_version: HASH_VERSION.to_owned(),
        payload_hash: digest.to_owned(),
        writer_epoch: found.writer_epoch,
        commit_seq: found.commit_seq,
        result: object.get("result").cloned().unwrap_or(Value::Null),
    })
}

/// Enrol one identity in the caller's transaction (`seatauth._enrol`, `seatauth.py:620-640`).
///
/// This is the write `identity.add` and the owner's key both use: a principal, a seat when `kind` is
/// `seat`, a session, `wanted`'s grants, the key under `name`, and the declared role. The public key
/// names one identity for the store's whole life: a revoked key is `KEY_TAKEN`, never restored. A
/// live label in the project is `NAME_TAKEN`, compared case-insensitively (`str.casefold`).
pub struct Enrolment<'a> {
    /// `seat` or `human`.
    pub kind: &'a str,
    /// The label.
    pub name: &'a str,
    /// The 64-lowercase-hex public key.
    pub public_key: &'a str,
    /// The grants to write, each a catalogue word.
    pub wanted: &'a [String],
    /// The declared role, when one was asked for.
    pub role: Option<&'a str>,
}

/// The row ids one enrolment committed, as `identity.add` answers with them.
pub fn enrol(tx: &mut dyn Tx, context: &Context, enrolment: &Enrolment<'_>) -> Result<Value, StoreError> {
    if tx
        .query_one(
            "SELECT 1 FROM identity_keys WHERE public_key_hex=?",
            &[Sql::Text(enrolment.public_key.to_owned())],
        )?
        .is_some()
    {
        // One key names one identity, and a revoked key never comes back.
        return Err(StoreError::new(
            code::KEY_TAKEN,
            "this public key already names an identity, revoked or not",
        ));
    }
    let labels = tx.query_all(
        "SELECT label FROM identity_keys WHERE project_id=? AND revoked=0",
        &[Sql::Text(context.project_id.clone())],
    )?;
    let want = enrolment.name.to_lowercase();
    if labels.iter().any(|row| {
        row.first()
            .and_then(Sql::as_text)
            .map(|label| label.to_lowercase() == want)
            .unwrap_or(false)
    }) {
        return Err(StoreError::new(
            code::NAME_TAKEN,
            "a live identity in this project already reads that name",
        ));
    }
    let principal = model::fresh_id()?;
    tx.execute("INSERT INTO principals VALUES (?)", &[Sql::Text(principal.clone())])?;
    let mut seat: Option<String> = None;
    let mut incarnation: Option<String> = None;
    if enrolment.kind == "seat" {
        let seat_id = model::fresh_id()?;
        let inc_id = model::fresh_id()?;
        tx.execute(
            "INSERT INTO seats VALUES (?,?)",
            &[Sql::Text(context.project_id.clone()), Sql::Text(seat_id.clone())],
        )?;
        tx.execute(
            "INSERT INTO seat_incarnations VALUES (?,?,?,?,'ACTIVE')",
            &[
                Sql::Text(context.project_id.clone()),
                Sql::Text(inc_id.clone()),
                Sql::Text(seat_id.clone()),
                Sql::Text(principal.clone()),
            ],
        )?;
        seat = Some(seat_id);
        incarnation = Some(inc_id);
    }
    let session = model::fresh_id()?;
    tx.execute(
        "INSERT INTO sessions VALUES (?,?,?,?,'ACTIVE')",
        &[
            Sql::Text(context.project_id.clone()),
            Sql::Text(session.clone()),
            Sql::Text(principal.clone()),
            incarnation.clone().map(Sql::Text).unwrap_or(Sql::Null),
        ],
    )?;
    let mut unique: Vec<&String> = enrolment.wanted.iter().collect();
    unique.sort();
    unique.dedup();
    for capability in unique {
        tx.execute(
            "INSERT INTO grants VALUES (?,?,?,?,?,0)",
            &[
                Sql::Text(model::fresh_id()?),
                Sql::Text(principal.clone()),
                Sql::Text(context.project_id.clone()),
                context.repo_id.clone().map(Sql::Text).unwrap_or(Sql::Null),
                Sql::Text(capability.clone()),
            ],
        )?;
    }
    tx.execute(
        "INSERT INTO identity_keys VALUES (?,?,?,?,?,?,?,0)",
        &[
            Sql::Text(enrolment.public_key.to_owned()),
            Sql::Text(enrolment.name.to_owned()),
            Sql::Text(context.project_id.clone()),
            context.repo_id.clone().map(Sql::Text).unwrap_or(Sql::Null),
            Sql::Text(principal.clone()),
            Sql::Text(session.clone()),
            seat.clone().map(Sql::Text).unwrap_or(Sql::Null),
        ],
    )?;
    if let Some(role) = enrolment.role {
        tx.execute(
            "INSERT INTO identity_roles VALUES (?,?,?)",
            &[
                Sql::Text(context.project_id.clone()),
                Sql::Text(principal.clone()),
                Sql::Text(role.to_owned()),
            ],
        )?;
    }
    let mut result = Map::new();
    result.insert("principal_id".to_owned(), Value::String(principal));
    result.insert("name".to_owned(), Value::String(enrolment.name.to_owned()));
    result.insert(
        "seat_id".to_owned(),
        seat.map(Value::String).unwrap_or(Value::Null),
    );
    result.insert(
        "incarnation_id".to_owned(),
        incarnation.map(Value::String).unwrap_or(Value::Null),
    );
    result.insert("session_id".to_owned(), Value::String(session));
    Ok(Value::Object(result))
}
