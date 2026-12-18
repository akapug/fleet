CREATE TABLE authority (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
  domain_id TEXT NOT NULL UNIQUE, writer_epoch INTEGER NOT NULL,
  writer_instance TEXT NOT NULL, release_id TEXT NOT NULL,
  schema_version INTEGER NOT NULL, state_model_floor INTEGER NOT NULL,
  protocol_floor INTEGER NOT NULL
);
CREATE TABLE principals (principal_id TEXT PRIMARY KEY, display_name TEXT NOT NULL);
CREATE TABLE teams (team_id TEXT PRIMARY KEY, display_name TEXT NOT NULL);
CREATE TABLE projects (
  project_id TEXT PRIMARY KEY, team_id TEXT NOT NULL REFERENCES teams,
  display_name TEXT NOT NULL
);
CREATE TABLE repos (
  project_id TEXT NOT NULL REFERENCES projects, repo_id TEXT NOT NULL,
  display_name TEXT NOT NULL, PRIMARY KEY (project_id, repo_id)
);
CREATE TABLE grants (
  grant_id TEXT PRIMARY KEY, principal_id TEXT NOT NULL REFERENCES principals,
  project_id TEXT NOT NULL REFERENCES projects, repo_id TEXT,
  capability TEXT NOT NULL, revision INTEGER NOT NULL, revoked_at INTEGER,
  FOREIGN KEY (project_id, repo_id) REFERENCES repos (project_id, repo_id)
);
CREATE INDEX grants_lookup ON grants (principal_id, project_id, capability, repo_id);
CREATE TABLE operations (
  project_id TEXT NOT NULL REFERENCES projects, op_id TEXT NOT NULL,
  principal_id TEXT NOT NULL REFERENCES principals, repo_id TEXT,
  key_namespace TEXT NOT NULL, idempotency_key TEXT NOT NULL, verb TEXT NOT NULL,
  hash_version TEXT NOT NULL, payload_hash BLOB NOT NULL,
  writer_epoch INTEGER NOT NULL, state TEXT NOT NULL, revision INTEGER NOT NULL,
  result BLOB, created_at INTEGER NOT NULL,
  PRIMARY KEY (project_id, op_id),
  UNIQUE (project_id, principal_id, key_namespace, idempotency_key),
  FOREIGN KEY (project_id, repo_id) REFERENCES repos (project_id, repo_id)
);
CREATE INDEX operations_reconcile ON operations (state, created_at);
CREATE TABLE receipts (
  project_id TEXT NOT NULL, op_id TEXT NOT NULL, receipt_no INTEGER NOT NULL,
  receipt_id TEXT NOT NULL UNIQUE, outcome TEXT NOT NULL, encoded_receipt BLOB NOT NULL,
  PRIMARY KEY (project_id, op_id, receipt_no),
  FOREIGN KEY (project_id, op_id) REFERENCES operations (project_id, op_id)
);
CREATE TABLE audit_outbox (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT NOT NULL UNIQUE,
  project_id TEXT NOT NULL, op_id TEXT NOT NULL, receipt_no INTEGER NOT NULL,
  event_type TEXT NOT NULL, canonical_event BLOB NOT NULL,
  previous_hash BLOB NOT NULL, event_hash BLOB NOT NULL,
  FOREIGN KEY (project_id, op_id, receipt_no)
    REFERENCES receipts (project_id, op_id, receipt_no)
);
CREATE INDEX audit_project_page ON audit_outbox (project_id, seq);
CREATE TABLE audit_exports (
  export_id TEXT PRIMARY KEY, after_seq INTEGER NOT NULL, through_seq INTEGER NOT NULL,
  previous_export_hash BLOB NOT NULL, content_hash BLOB NOT NULL,
  signer_key_id TEXT NOT NULL, signature BLOB NOT NULL, encoded_export BLOB NOT NULL
);
CREATE TABLE export_cursors (
  consumer_id TEXT PRIMARY KEY, last_seq INTEGER NOT NULL,
  export_id TEXT REFERENCES audit_exports
);
CREATE TABLE jobs (
  project_id TEXT NOT NULL, job_id TEXT NOT NULL, op_id TEXT NOT NULL,
  repo_id TEXT NOT NULL, state TEXT NOT NULL CHECK (state IN
    ('ACCEPTED','DISPATCHED','RUNNING','SUCCEEDED','FAILED','UNKNOWN','CANCEL_REQUESTED','CANCELLED')),
  revision INTEGER NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('TEST','BUILD','LAND')),
  cpu_millicores INTEGER NOT NULL CHECK (cpu_millicores > 0),
  memory_bytes INTEGER NOT NULL CHECK (memory_bytes > 0),
  scratch_bytes INTEGER NOT NULL CHECK (scratch_bytes >= 0),
  wall_ms INTEGER NOT NULL CHECK (wall_ms > 0),
  placement_requirement BLOB NOT NULL CHECK (length(placement_requirement) > 0),
  selected_node_id TEXT CHECK (length(selected_node_id) > 0), node_fence INTEGER,
  agreement_ref BLOB, artifact_hash BLOB NOT NULL, land_order INTEGER,
  CHECK (kind != 'LAND' OR (agreement_ref IS NOT NULL AND length(agreement_ref) > 0)),
  CHECK ((selected_node_id IS NULL AND node_fence IS NULL)
      OR (selected_node_id IS NOT NULL AND node_fence IS NOT NULL AND node_fence > 0)),
  CHECK (state IN ('ACCEPTED','CANCEL_REQUESTED','CANCELLED','FAILED') OR selected_node_id IS NOT NULL),
  PRIMARY KEY (project_id, job_id), UNIQUE (project_id, op_id),
  FOREIGN KEY (project_id, op_id) REFERENCES operations (project_id, op_id),
  FOREIGN KEY (project_id, repo_id) REFERENCES repos (project_id, repo_id)
) STRICT;
CREATE INDEX jobs_queue ON jobs (state, project_id, job_id);
CREATE TABLE effects (
  project_id TEXT NOT NULL, job_id TEXT NOT NULL, effect_key TEXT NOT NULL,
  payload_hash BLOB NOT NULL, executor_id TEXT NOT NULL, state TEXT NOT NULL,
  result_ref BLOB, PRIMARY KEY (project_id, job_id, effect_key),
  UNIQUE (project_id, executor_id, effect_key),
  FOREIGN KEY (project_id, job_id) REFERENCES jobs (project_id, job_id)
);
CREATE TABLE attempts (
  project_id TEXT NOT NULL, job_id TEXT NOT NULL, effect_key TEXT NOT NULL,
  attempt_id TEXT NOT NULL, fence INTEGER NOT NULL CHECK (fence > 0),
  node_id TEXT NOT NULL CHECK (length(node_id) > 0),
  node_fence INTEGER NOT NULL CHECK (node_fence > 0), lease_until INTEGER NOT NULL,
  state TEXT NOT NULL, executor_report BLOB,
  PRIMARY KEY (project_id, job_id, effect_key, attempt_id),
  FOREIGN KEY (project_id, job_id, effect_key)
    REFERENCES effects (project_id, job_id, effect_key)
) STRICT;
CREATE INDEX attempts_reconcile ON attempts (state, lease_until);
CREATE TABLE commit_counter (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), seq INTEGER NOT NULL);
CREATE TABLE credentials (
  credential_id TEXT PRIMARY KEY, principal_id TEXT NOT NULL REFERENCES principals,
  token_sha256 TEXT NOT NULL UNIQUE, revoked_at INTEGER
);
CREATE TABLE domain_admins (principal_id TEXT PRIMARY KEY REFERENCES principals);
CREATE TABLE principal_fleets (
  principal_id TEXT PRIMARY KEY REFERENCES principals, fleet TEXT NOT NULL, name TEXT NOT NULL,
  UNIQUE (fleet, name)
);
CREATE TABLE ssh_keys (
  key_id TEXT PRIMARY KEY, principal_id TEXT NOT NULL REFERENCES principals,
  public_key TEXT NOT NULL UNIQUE, added_at INTEGER NOT NULL, revoked_at INTEGER
);
CREATE TABLE node_holds (
  executor_id TEXT NOT NULL, node_id TEXT NOT NULL, until INTEGER NOT NULL, reason TEXT NOT NULL,
  book TEXT,
  PRIMARY KEY (executor_id, node_id)
);
CREATE TABLE node_displaced (
  executor_id TEXT NOT NULL, node_id TEXT NOT NULL, until INTEGER NOT NULL, reason TEXT NOT NULL, book TEXT NOT NULL,
  PRIMARY KEY (executor_id, node_id)
);
CREATE TABLE job_specs (
  project_id TEXT NOT NULL, job_id TEXT NOT NULL, spec BLOB NOT NULL,
  policy_version TEXT NOT NULL, config_revision INTEGER NOT NULL, created_at INTEGER NOT NULL,
  PRIMARY KEY (project_id, job_id),
  FOREIGN KEY (project_id, job_id) REFERENCES jobs (project_id, job_id)
);
CREATE TABLE job_queue (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, project_id TEXT NOT NULL, job_id TEXT NOT NULL,
  not_before INTEGER NOT NULL, tries INTEGER NOT NULL, last_reason TEXT,
  UNIQUE (project_id, job_id),
  FOREIGN KEY (project_id, job_id) REFERENCES jobs (project_id, job_id)
);
CREATE TABLE job_results (
  project_id TEXT NOT NULL, job_id TEXT NOT NULL, exit_code INTEGER, reason TEXT,
  log_ref TEXT, log_bytes INTEGER, finished_at INTEGER NOT NULL,
  PRIMARY KEY (project_id, job_id),
  FOREIGN KEY (project_id, job_id) REFERENCES jobs (project_id, job_id)
);
CREATE TABLE nodes (
  executor_id TEXT NOT NULL, node_id TEXT NOT NULL, boot_id TEXT NOT NULL,
  fence INTEGER NOT NULL CHECK (fence > 0), observed_at INTEGER NOT NULL,
  down_at INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (executor_id, node_id)
);
CREATE TABLE project_configs (
  project_id TEXT NOT NULL REFERENCES projects, revision INTEGER NOT NULL,
  doc BLOB NOT NULL, doc_hash TEXT NOT NULL, created_at INTEGER NOT NULL,
  PRIMARY KEY (project_id, revision)
);
CREATE TABLE source_tips (
  project_id TEXT NOT NULL, repo_id TEXT NOT NULL, tip TEXT NOT NULL, tree TEXT NOT NULL,
  origin TEXT NOT NULL, seen_at INTEGER NOT NULL, PRIMARY KEY (project_id, repo_id, tip),
  FOREIGN KEY (project_id, repo_id) REFERENCES repos (project_id, repo_id)
);
CREATE INDEX source_tips_recent ON source_tips (project_id, repo_id, seen_at);
CREATE INDEX jobs_recent ON jobs (project_id);
CREATE TABLE agreement_signers (
  project_id TEXT NOT NULL REFERENCES projects, name TEXT NOT NULL, public_key TEXT NOT NULL,
  added_at INTEGER NOT NULL, revoked_at INTEGER, PRIMARY KEY (project_id, name)
);
CREATE TABLE agreements (
  project_id TEXT NOT NULL, repo_id TEXT NOT NULL, domain TEXT NOT NULL, agreement_id TEXT NOT NULL,
  version INTEGER NOT NULL, state TEXT NOT NULL CHECK (state IN ('AGREED','RETRACTED')),
  tip TEXT NOT NULL, tree TEXT NOT NULL, seats TEXT NOT NULL, authors TEXT NOT NULL, signer TEXT NOT NULL,
  record_hash TEXT NOT NULL, record BLOB NOT NULL, signature BLOB NOT NULL, published_at INTEGER NOT NULL,
  PRIMARY KEY (project_id, repo_id, domain, agreement_id, version),
  FOREIGN KEY (project_id, repo_id) REFERENCES repos (project_id, repo_id)
);
CREATE INDEX agreements_tip ON agreements (project_id, repo_id, tip);
CREATE TABLE forge_credentials (
  project_id TEXT NOT NULL, repo_id TEXT NOT NULL, remote TEXT NOT NULL, key_path TEXT NOT NULL,
  known_hosts TEXT NOT NULL, added_at INTEGER NOT NULL, revoked_at INTEGER,
  PRIMARY KEY (project_id, repo_id),
  FOREIGN KEY (project_id, repo_id) REFERENCES repos (project_id, repo_id)
);
CREATE TABLE land_ledger (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, project_id TEXT NOT NULL, repo_id TEXT NOT NULL,
  outcome TEXT NOT NULL, job_id TEXT, tip TEXT, target_ref TEXT, old TEXT, new TEXT, by_principal TEXT,
  detail TEXT NOT NULL, body TEXT NOT NULL
);
CREATE UNIQUE INDEX land_ledger_job ON land_ledger (project_id, job_id) WHERE job_id IS NOT NULL;
CREATE INDEX land_ledger_recent ON land_ledger (project_id, at);
CREATE TABLE land_operations (
  project_id TEXT NOT NULL, land_operation TEXT NOT NULL, repo_id TEXT NOT NULL,
  principal_id TEXT NOT NULL, original_request BLOB NOT NULL,
  state TEXT NOT NULL, phase TEXT NOT NULL, current_candidate_job TEXT,
  generation INTEGER NOT NULL, budget_used INTEGER NOT NULL, budget_limit INTEGER NOT NULL,
  not_before INTEGER NOT NULL, reason TEXT, control_revision INTEGER NOT NULL DEFAULT 1,
  cancel_requested INTEGER NOT NULL DEFAULT 0, queue_seq INTEGER,
  PRIMARY KEY (project_id, land_operation),
  FOREIGN KEY (project_id, land_operation) REFERENCES operations(project_id, op_id)
);
CREATE INDEX land_operations_due ON land_operations(state, not_before);
CREATE TABLE land_candidates (
  project_id TEXT NOT NULL, land_operation TEXT NOT NULL, generation INTEGER NOT NULL,
  job_id TEXT NOT NULL, tip TEXT NOT NULL, tree TEXT NOT NULL, upstream TEXT NOT NULL,
  state TEXT NOT NULL, evidence BLOB, push_tries INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (project_id, land_operation, generation), UNIQUE(project_id, job_id),
  FOREIGN KEY (project_id, land_operation) REFERENCES land_operations(project_id, land_operation),
  FOREIGN KEY (project_id, job_id) REFERENCES jobs(project_id, job_id)
);
CREATE TRIGGER land_operation_revision AFTER UPDATE ON land_operations
 WHEN NEW.control_revision = OLD.control_revision
 BEGIN UPDATE land_operations SET control_revision=control_revision+1
 WHERE project_id=NEW.project_id AND land_operation=NEW.land_operation; END;
CREATE TRIGGER land_candidate_revision AFTER UPDATE ON land_candidates
 BEGIN UPDATE land_operations SET control_revision=control_revision+1
 WHERE project_id=NEW.project_id AND land_operation=NEW.land_operation; END;
CREATE TABLE land_results (
  project_id TEXT NOT NULL, repo_id TEXT NOT NULL, sha TEXT NOT NULL, suite_key TEXT NOT NULL, module TEXT NOT NULL,
  reds TEXT NOT NULL, job_id TEXT NOT NULL, at INTEGER NOT NULL,
  PRIMARY KEY (project_id, repo_id, sha, suite_key, module)
);
CREATE INDEX land_results_age ON land_results (at);
CREATE TABLE land_flakes (
  project_id TEXT NOT NULL, repo_id TEXT NOT NULL, test TEXT NOT NULL, first_job TEXT NOT NULL, rerun_job TEXT NOT NULL,
  seen INTEGER NOT NULL, first_at INTEGER NOT NULL, last_at INTEGER NOT NULL,
  PRIMARY KEY (project_id, repo_id, test)
);
CREATE TABLE land_train_members (
  project_id TEXT NOT NULL, job_id TEXT NOT NULL, land_operation TEXT NOT NULL,
  generation INTEGER NOT NULL, ordinal INTEGER NOT NULL,
  PRIMARY KEY(project_id, land_operation, generation),
  UNIQUE(project_id, job_id, land_operation), UNIQUE(project_id, job_id, ordinal),
  FOREIGN KEY(project_id, job_id) REFERENCES land_candidates(project_id, job_id),
  FOREIGN KEY(project_id, land_operation) REFERENCES land_operations(project_id, land_operation)
);
CREATE INDEX land_train_job ON land_train_members(project_id,job_id);
CREATE INDEX land_train_fifo ON land_operations(project_id,repo_id,queue_seq);
CREATE TABLE room_grants (
  grant_id TEXT PRIMARY KEY, dest_fleet TEXT NOT NULL, project_id TEXT NOT NULL REFERENCES projects, room TEXT NOT NULL,
  grantee_id TEXT NOT NULL REFERENCES principals, consumer_id TEXT NOT NULL REFERENCES principals,
  granted_by TEXT NOT NULL REFERENCES principals, op_id TEXT NOT NULL, created_at INTEGER NOT NULL, revoked_at INTEGER,
  FOREIGN KEY (project_id, op_id) REFERENCES operations (project_id, op_id)
);
CREATE UNIQUE INDEX room_grants_live ON room_grants (dest_fleet, project_id, room, grantee_id) WHERE revoked_at IS NULL;
CREATE TABLE room_deliveries (
  project_id TEXT NOT NULL, op_id TEXT NOT NULL, grant_id TEXT NOT NULL REFERENCES room_grants,
  sender_id TEXT NOT NULL REFERENCES principals, consumer_id TEXT NOT NULL REFERENCES principals, room TEXT NOT NULL,
  body TEXT NOT NULL, state TEXT NOT NULL CHECK (state IN ('PENDING','UNKNOWN','DELIVERED','DROPPED')),
  row_id TEXT, reason TEXT, created_at INTEGER NOT NULL, settled_at INTEGER,
  pulled_at INTEGER, final_ack_deadline INTEGER,
  CHECK (state != 'UNKNOWN' OR (pulled_at IS NOT NULL AND final_ack_deadline IS NOT NULL)),
  CHECK (state != 'DELIVERED' OR row_id IS NOT NULL),
  PRIMARY KEY (project_id, op_id),
  FOREIGN KEY (project_id, op_id) REFERENCES operations (project_id, op_id)
);
CREATE INDEX room_deliveries_pending ON room_deliveries (consumer_id, state, created_at);
CREATE INDEX room_deliveries_sender ON room_deliveries (sender_id, created_at);
CREATE INDEX room_deliveries_room ON room_deliveries (project_id, room, created_at);
CREATE TABLE state_leases (
  name TEXT PRIMARY KEY, fence INTEGER NOT NULL CHECK (fence > 0), holder TEXT, project_id TEXT,
  expires_at INTEGER, acquired_at INTEGER NOT NULL,
  CHECK ((holder IS NULL) = (expires_at IS NULL))
);
CREATE INDEX state_leases_holder ON state_leases (holder);
CREATE TABLE finished_jobs (
 project_id TEXT NOT NULL, job_id TEXT NOT NULL, repo_id TEXT NOT NULL,
 state TEXT NOT NULL, executor_id TEXT NOT NULL, node TEXT NOT NULL,
 effect_key TEXT, exit_code INTEGER, reason TEXT, finished_at INTEGER,
 stamp INTEGER NOT NULL, word TEXT NOT NULL,
 PRIMARY KEY(project_id,job_id)
);
CREATE INDEX finished_jobs_recent
 ON finished_jobs(project_id,repo_id,executor_id,node,stamp DESC,job_id ASC);
CREATE TABLE finished_counts (
 project_id TEXT NOT NULL, repo_id TEXT NOT NULL, executor_id TEXT NOT NULL,
 node TEXT NOT NULL, word TEXT NOT NULL, n INTEGER NOT NULL CHECK(n>=0),
 PRIMARY KEY(project_id,repo_id,executor_id,node,word)
) WITHOUT ROWID;
CREATE TRIGGER finished_count_add AFTER INSERT ON finished_jobs BEGIN
 INSERT INTO finished_counts VALUES (NEW.project_id,NEW.repo_id,NEW.executor_id,NEW.node,NEW.word,1) ON CONFLICT(project_id,repo_id,executor_id,node,word) DO UPDATE SET n=n+1;
END;
CREATE TRIGGER finished_count_drop AFTER DELETE ON finished_jobs BEGIN
 UPDATE finished_counts SET n=n-1 WHERE project_id=OLD.project_id AND repo_id=OLD.repo_id AND executor_id=OLD.executor_id AND node=OLD.node AND word=OLD.word;
 DELETE FROM finished_counts WHERE n=0 AND project_id=OLD.project_id AND repo_id=OLD.repo_id AND executor_id=OLD.executor_id AND node=OLD.node AND word=OLD.word;
END;
CREATE TRIGGER finished_jobs_insert AFTER INSERT ON jobs BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((NEW.project_id,NEW.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((NEW.project_id,NEW.job_id));
END;
CREATE TRIGGER finished_jobs_delete AFTER DELETE ON jobs BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((OLD.project_id,OLD.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((OLD.project_id,OLD.job_id));
END;
CREATE TRIGGER finished_jobs_update AFTER UPDATE ON jobs BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((OLD.project_id,OLD.job_id),(NEW.project_id,NEW.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((OLD.project_id,OLD.job_id),(NEW.project_id,NEW.job_id));
END;
CREATE TRIGGER finished_job_specs_insert AFTER INSERT ON job_specs BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((NEW.project_id,NEW.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((NEW.project_id,NEW.job_id));
END;
CREATE TRIGGER finished_job_specs_delete AFTER DELETE ON job_specs BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((OLD.project_id,OLD.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((OLD.project_id,OLD.job_id));
END;
CREATE TRIGGER finished_job_specs_update AFTER UPDATE ON job_specs BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((OLD.project_id,OLD.job_id),(NEW.project_id,NEW.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((OLD.project_id,OLD.job_id),(NEW.project_id,NEW.job_id));
END;
CREATE TRIGGER finished_effects_insert AFTER INSERT ON effects BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((NEW.project_id,NEW.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((NEW.project_id,NEW.job_id));
END;
CREATE TRIGGER finished_effects_delete AFTER DELETE ON effects BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((OLD.project_id,OLD.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((OLD.project_id,OLD.job_id));
END;
CREATE TRIGGER finished_effects_update AFTER UPDATE ON effects BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((OLD.project_id,OLD.job_id),(NEW.project_id,NEW.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((OLD.project_id,OLD.job_id),(NEW.project_id,NEW.job_id));
END;
CREATE TRIGGER finished_job_results_insert AFTER INSERT ON job_results BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((NEW.project_id,NEW.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((NEW.project_id,NEW.job_id));
END;
CREATE TRIGGER finished_job_results_delete AFTER DELETE ON job_results BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((OLD.project_id,OLD.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((OLD.project_id,OLD.job_id));
END;
CREATE TRIGGER finished_job_results_update AFTER UPDATE ON job_results BEGIN
 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ((OLD.project_id,OLD.job_id),(NEW.project_id,NEW.job_id));
 INSERT INTO finished_jobs 
SELECT j.project_id, j.job_id, j.repo_id, j.state,
       COALESCE(e.executor_id,'') AS executor_id,
       COALESCE(j.selected_node_id,'') AS node, e.effect_key,
       r.exit_code, r.reason, r.finished_at,
       COALESCE(r.finished_at,s.created_at) AS stamp,
       COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id
 AND e.effect_key=(SELECT effect_key FROM effects x
                  WHERE x.project_id=j.project_id AND x.job_id=j.job_id
                    AND x.executor_id NOT IN ('forge','forge-land')
                  ORDER BY effect_key LIMIT 1)
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')
 AND (j.project_id,j.job_id) IN ((OLD.project_id,OLD.job_id),(NEW.project_id,NEW.job_id));
END;
CREATE TABLE repo_freshness (
  project_id TEXT PRIMARY KEY REFERENCES projects,
  observed_at INTEGER NOT NULL, last_submit_at INTEGER
) STRICT;
CREATE TRIGGER repo_freshness_project AFTER INSERT ON projects BEGIN
  INSERT INTO repo_freshness(project_id, observed_at) VALUES (NEW.project_id, unixepoch());
END;
CREATE TRIGGER repo_freshness_submit AFTER INSERT ON job_specs BEGIN
  INSERT INTO repo_freshness(project_id, observed_at, last_submit_at)
    VALUES (NEW.project_id, unixepoch(), NEW.created_at)
  ON CONFLICT(project_id) DO UPDATE SET last_submit_at =
    MAX(COALESCE(repo_freshness.last_submit_at, excluded.last_submit_at), excluded.last_submit_at);
END;
CREATE TABLE job_result_steps (
  project_id TEXT NOT NULL, job_id TEXT NOT NULL, name TEXT NOT NULL,
  step_key TEXT NOT NULL, envelope BLOB NOT NULL, log_ref TEXT NOT NULL, output_ref TEXT,
  envelope_sha256 TEXT NOT NULL,
  PRIMARY KEY (project_id, job_id, name),
  FOREIGN KEY (project_id, job_id) REFERENCES job_results (project_id, job_id) ON DELETE CASCADE
);
CREATE INDEX job_result_steps_key ON job_result_steps (project_id, step_key);
CREATE TABLE step_reuse_scopes (
  project_id TEXT NOT NULL, scope TEXT NOT NULL, label TEXT NOT NULL,
  lands INTEGER NOT NULL DEFAULT 0, fused INTEGER NOT NULL DEFAULT 0,
  fused_job TEXT, fused_step TEXT, updated_at INTEGER NOT NULL,
  PRIMARY KEY (project_id, scope)
);
CREATE TABLE step_reuse_trials (
  project_id TEXT NOT NULL, scope TEXT NOT NULL, job_id TEXT NOT NULL, outcome TEXT NOT NULL, at INTEGER NOT NULL,
  PRIMARY KEY (project_id, scope, job_id)
);
CREATE TABLE node_book_ends (
  seq INTEGER PRIMARY KEY,
  executor_id TEXT NOT NULL, node_id TEXT NOT NULL, book_id TEXT NOT NULL, holder TEXT NOT NULL,
  ended_at INTEGER NOT NULL, ended_by TEXT NOT NULL, why TEXT NOT NULL, rule TEXT NOT NULL, book TEXT NOT NULL,
  notice TEXT NOT NULL, notice_at INTEGER, notice_note TEXT
);
CREATE INDEX node_book_ends_at ON node_book_ends (ended_at);
CREATE INDEX node_book_ends_notice ON node_book_ends (notice);
