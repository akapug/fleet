-- fleetd staging schema v1: no legacy import or delivery policy implementation.
CREATE TABLE authority (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    domain_id TEXT NOT NULL UNIQUE,
    writer_epoch INTEGER NOT NULL CHECK (writer_epoch > 0),
    writer_instance TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    protocol_version INTEGER NOT NULL,
    state_model_floor INTEGER NOT NULL,
    commit_seq INTEGER NOT NULL CHECK (commit_seq >= 0)
) STRICT;
CREATE TABLE principals (principal_id TEXT PRIMARY KEY) STRICT;
CREATE TABLE teams (team_id TEXT PRIMARY KEY) STRICT;
CREATE TABLE projects (
    project_id TEXT PRIMARY KEY, team_id TEXT NOT NULL REFERENCES teams
) STRICT;
CREATE TABLE repos (
    project_id TEXT NOT NULL REFERENCES projects, repo_id TEXT NOT NULL,
    PRIMARY KEY (project_id, repo_id)
) STRICT;
CREATE TABLE seats (
    project_id TEXT NOT NULL REFERENCES projects, seat_id TEXT NOT NULL,
    PRIMARY KEY (project_id, seat_id)
) STRICT;
CREATE TABLE seat_incarnations (
    project_id TEXT NOT NULL, incarnation_id TEXT NOT NULL, seat_id TEXT NOT NULL,
    principal_id TEXT NOT NULL REFERENCES principals,
    state TEXT NOT NULL CHECK (state IN ('ACTIVE', 'REVOKED')),
    PRIMARY KEY (project_id, incarnation_id),
    UNIQUE (project_id, incarnation_id, principal_id),
    FOREIGN KEY (project_id, seat_id) REFERENCES seats (project_id, seat_id)
) STRICT;
CREATE TABLE sessions (
    project_id TEXT NOT NULL REFERENCES projects, session_id TEXT NOT NULL,
    principal_id TEXT NOT NULL REFERENCES principals, incarnation_id TEXT,
    state TEXT NOT NULL CHECK (state IN ('ACTIVE', 'REVOKED')),
    PRIMARY KEY (project_id, session_id),
    UNIQUE (project_id, session_id, principal_id),
    FOREIGN KEY (project_id, incarnation_id, principal_id)
        REFERENCES seat_incarnations (project_id, incarnation_id, principal_id)
) STRICT;
CREATE TABLE grants (
    grant_id TEXT PRIMARY KEY, principal_id TEXT NOT NULL REFERENCES principals,
    project_id TEXT NOT NULL REFERENCES projects, repo_id TEXT,
    capability TEXT NOT NULL, revoked INTEGER NOT NULL CHECK (revoked IN (0, 1)),
    FOREIGN KEY (project_id, repo_id) REFERENCES repos (project_id, repo_id)
) STRICT;
CREATE INDEX grants_lookup ON grants (principal_id, project_id, capability, repo_id, revoked);
-- A seat's or a person's key names one principal, in one project: fleetd/seatauth.py.
-- The label is what a person reads and what a meld record names; the ids are the identity.
CREATE TABLE identity_keys (
    public_key_hex TEXT PRIMARY KEY, label TEXT NOT NULL,
    project_id TEXT NOT NULL, repo_id TEXT, principal_id TEXT NOT NULL REFERENCES principals,
    session_id TEXT NOT NULL, seat_id TEXT, revoked INTEGER NOT NULL CHECK (revoked IN (0, 1)),
    FOREIGN KEY (project_id, session_id, principal_id) REFERENCES sessions (project_id, session_id, principal_id),
    FOREIGN KEY (project_id, seat_id) REFERENCES seats (project_id, seat_id),
    FOREIGN KEY (project_id, repo_id) REFERENCES repos (project_id, repo_id)
) STRICT;
CREATE UNIQUE INDEX identity_labels ON identity_keys (project_id, label) WHERE revoked = 0;
-- Enrollment intent is immutable and scoped to the principal, not a mutable label or today's grants.
CREATE TABLE identity_roles (
    project_id TEXT NOT NULL REFERENCES projects, principal_id TEXT NOT NULL REFERENCES principals,
    role TEXT NOT NULL, PRIMARY KEY (project_id, principal_id)
) STRICT;
CREATE TRIGGER identity_roles_no_update BEFORE UPDATE ON identity_roles BEGIN SELECT RAISE(ABORT, 'immutable role'); END;
CREATE TRIGGER identity_roles_no_delete BEFORE DELETE ON identity_roles BEGIN SELECT RAISE(ABORT, 'immutable role'); END;
CREATE TABLE operations (
    project_id TEXT NOT NULL REFERENCES projects, op_id TEXT NOT NULL,
    principal_id TEXT NOT NULL REFERENCES principals, repo_id TEXT,
    key_namespace TEXT NOT NULL, idempotency_key TEXT NOT NULL, verb TEXT NOT NULL,
    hash_version TEXT NOT NULL, payload_hash TEXT NOT NULL,
    writer_epoch INTEGER NOT NULL, commit_seq INTEGER NOT NULL UNIQUE,
    PRIMARY KEY (project_id, op_id),
    UNIQUE (project_id, principal_id, key_namespace, idempotency_key),
    FOREIGN KEY (project_id, repo_id) REFERENCES repos (project_id, repo_id)
) STRICT;
CREATE TABLE receipts (
    project_id TEXT NOT NULL, op_id TEXT NOT NULL, encoded_receipt BLOB NOT NULL,
    PRIMARY KEY (project_id, op_id),
    FOREIGN KEY (project_id, op_id) REFERENCES operations (project_id, op_id)
) STRICT;
CREATE TABLE audit_outbox (
    seq INTEGER PRIMARY KEY, event_id TEXT NOT NULL UNIQUE,
    project_id TEXT NOT NULL, op_id TEXT NOT NULL, canonical_event BLOB NOT NULL,
    previous_hash TEXT NOT NULL, event_hash TEXT NOT NULL,
    FOREIGN KEY (project_id, op_id) REFERENCES receipts (project_id, op_id)
) STRICT;
CREATE INDEX audit_project_page ON audit_outbox (project_id, seq);
CREATE TABLE rooms (
    project_id TEXT NOT NULL REFERENCES projects, room_id TEXT NOT NULL,
    display_name TEXT NOT NULL, revision INTEGER NOT NULL CHECK (revision > 0),
    PRIMARY KEY (project_id, room_id)
) STRICT;
CREATE TABLE messages (
    project_id TEXT NOT NULL, message_id TEXT NOT NULL, room_id TEXT NOT NULL,
    room_seq INTEGER NOT NULL CHECK (room_seq > 0), author_session_id TEXT NOT NULL,
    op_id TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('ACT','FYI','DEADLINE','FAILURE')),
    deadline_at INTEGER, body BLOB NOT NULL, content_hash TEXT NOT NULL,
    PRIMARY KEY (project_id, message_id), UNIQUE (project_id, room_id, room_seq),
    FOREIGN KEY (project_id, room_id) REFERENCES rooms (project_id, room_id),
    FOREIGN KEY (project_id, author_session_id) REFERENCES sessions (project_id, session_id),
    FOREIGN KEY (project_id, op_id) REFERENCES operations (project_id, op_id)
) STRICT;
CREATE TABLE subscriptions (
    project_id TEXT NOT NULL, subscription_id TEXT NOT NULL, room_id TEXT NOT NULL,
    principal_id TEXT NOT NULL, session_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('ACTIVE','BLOCKED','CLOSED')),
    revision INTEGER NOT NULL CHECK (revision > 0),
    PRIMARY KEY (project_id, subscription_id),
    FOREIGN KEY (project_id, room_id) REFERENCES rooms (project_id, room_id),
    FOREIGN KEY (project_id, session_id, principal_id)
        REFERENCES sessions (project_id, session_id, principal_id)
) STRICT;
CREATE TABLE cursors (
    project_id TEXT NOT NULL, subscription_id TEXT NOT NULL,
    ack_seq INTEGER NOT NULL DEFAULT 0 CHECK (ack_seq >= 0),
    next_seq INTEGER NOT NULL DEFAULT 1 CHECK (next_seq > ack_seq),
    PRIMARY KEY (project_id, subscription_id),
    FOREIGN KEY (project_id, subscription_id)
        REFERENCES subscriptions (project_id, subscription_id)
) STRICT;
CREATE TRIGGER operations_no_update BEFORE UPDATE ON operations
BEGIN SELECT RAISE(ABORT, 'immutable operation'); END;
CREATE TRIGGER operations_no_delete BEFORE DELETE ON operations
BEGIN SELECT RAISE(ABORT, 'immutable operation'); END;
CREATE TRIGGER receipts_no_update BEFORE UPDATE ON receipts
BEGIN SELECT RAISE(ABORT, 'immutable receipt'); END;
CREATE TRIGGER receipts_no_delete BEFORE DELETE ON receipts
BEGIN SELECT RAISE(ABORT, 'immutable receipt'); END;
CREATE TRIGGER audit_no_update BEFORE UPDATE ON audit_outbox
BEGIN SELECT RAISE(ABORT, 'immutable audit'); END;
CREATE TRIGGER audit_no_delete BEFORE DELETE ON audit_outbox
BEGIN SELECT RAISE(ABORT, 'immutable audit'); END;
CREATE TRIGGER messages_no_update BEFORE UPDATE ON messages
BEGIN SELECT RAISE(ABORT, 'immutable message'); END;
CREATE TRIGGER messages_no_delete BEFORE DELETE ON messages
BEGIN SELECT RAISE(ABORT, 'immutable message'); END;
