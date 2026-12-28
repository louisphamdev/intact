-- A database that the Go build wrote with its own methods, as sqlite3 dumps it.
BEGIN TRANSACTION;
CREATE TABLE api_keys (
	id         TEXT PRIMARY KEY,
	name       TEXT NOT NULL,
	key        TEXT NOT NULL UNIQUE,
	enabled    INTEGER NOT NULL DEFAULT 1,
	trusted    INTEGER NOT NULL DEFAULT 0,
	models     TEXT NOT NULL DEFAULT '',
	created_at TEXT NOT NULL
, expires_at TEXT NOT NULL DEFAULT '', rpm INTEGER NOT NULL DEFAULT 0, last_used TEXT NOT NULL DEFAULT '');
INSERT INTO "api_keys" VALUES('1bd786cb5ec57fbe76b88e69feb4e452','ci','sk-intact-fixture-not-a-key',1,0,'["openai/gpt\u003c1\u003e"]','2026-12-28T12:57:08Z','',0,'2026-12-28T12:57:08Z');
CREATE TABLE connections (
	id          TEXT PRIMARY KEY,
	provider    TEXT NOT NULL,
	label       TEXT NOT NULL,
	secret      TEXT NOT NULL,
	is_active   INTEGER NOT NULL DEFAULT 1,
	created_at  TEXT NOT NULL,
	updated_at  TEXT NOT NULL
, refresh_token TEXT NOT NULL DEFAULT '', token_url     TEXT NOT NULL DEFAULT '', client_id     TEXT NOT NULL DEFAULT '', client_secret TEXT NOT NULL DEFAULT '', expires_at    TEXT NOT NULL DEFAULT '', base_url      TEXT NOT NULL DEFAULT '', meta          TEXT NOT NULL DEFAULT '{}', standby       INTEGER NOT NULL DEFAULT 0);
INSERT INTO "connections" VALUES('20f406ef5088464db24346b0fcca2623','openai','work é <&>','secret-1',1,'2026-12-28T12:57:08Z','2026-12-28T12:57:08Z','r','https://t','i','cs','2030-01-01T00:00:00Z','','{"project":"p\u003c1\u003e"}',0);
CREATE TABLE contract_counters (
	name       TEXT PRIMARY KEY,
	count      INTEGER NOT NULL DEFAULT 0,
	updated_at INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE contract_finding_history (
	id         INTEGER PRIMARY KEY AUTOINCREMENT,
	finding_id TEXT NOT NULL,
	at         INTEGER NOT NULL,
	who        TEXT NOT NULL,
	old_status TEXT NOT NULL,
	new_status TEXT NOT NULL,
	note       TEXT NOT NULL DEFAULT ''
);
CREATE TABLE contract_findings (
	id                  TEXT PRIMARY KEY,
	model               TEXT NOT NULL,
	client_format       TEXT NOT NULL,
	direction           TEXT NOT NULL,
	path                TEXT NOT NULL,
	reducer_version     INTEGER NOT NULL DEFAULT 1,
	tool                TEXT NOT NULL DEFAULT '',
	class               TEXT NOT NULL,
	mapping             TEXT NOT NULL DEFAULT '',
	confidence          REAL NOT NULL DEFAULT 1.0,
	first_trace         TEXT NOT NULL,
	first_trace_trusted INTEGER NOT NULL DEFAULT 0,
	last_trace          TEXT NOT NULL,
	exempt_trace        TEXT NOT NULL DEFAULT '',
	count               INTEGER NOT NULL DEFAULT 1,
	status              TEXT NOT NULL DEFAULT 'open',
	fixed_in            TEXT NOT NULL DEFAULT '',
	clean_traces        INTEGER NOT NULL DEFAULT 0,
	created_at          INTEGER NOT NULL DEFAULT 0,
	updated_at          INTEGER NOT NULL DEFAULT 0, review_cause TEXT NOT NULL DEFAULT '', review_conf REAL NOT NULL DEFAULT 0, review_by TEXT NOT NULL DEFAULT '', review_note TEXT NOT NULL DEFAULT '', review_resolved INTEGER NOT NULL DEFAULT 0, reviewed_at INTEGER NOT NULL DEFAULT 0,
	UNIQUE (model, client_format, direction, path)
);
INSERT INTO "contract_findings" VALUES('f1','m','openai','request','a',1,'','lost','',1.0,'',0,'','',0,'open','',0,1798462628489,1798462628489,'',0.0,'','',0,0);
CREATE TABLE contract_learned (
	kind            TEXT NOT NULL,
	subject         TEXT NOT NULL,
	direction       TEXT NOT NULL,
	half            TEXT NOT NULL,
	format          TEXT NOT NULL,
	event           TEXT NOT NULL,
	path            TEXT NOT NULL,
	type            TEXT NOT NULL,
	seen            INTEGER NOT NULL DEFAULT 0,
	first_seen      INTEGER NOT NULL DEFAULT 0,
	last_seen       INTEGER NOT NULL DEFAULT 0,
	gone            INTEGER NOT NULL DEFAULT 0,
	reducer_version INTEGER NOT NULL DEFAULT 1,
	key_id          TEXT NOT NULL DEFAULT '',
	first_trace_id  TEXT NOT NULL DEFAULT '',
	PRIMARY KEY (kind, subject, direction, half, format, event, path)
);
CREATE TABLE contract_shapes (
	trace_id   TEXT NOT NULL,
	half       TEXT NOT NULL,
	direction  TEXT NOT NULL,
	record     TEXT NOT NULL,
	created_at INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (trace_id, half, direction)
);
CREATE TABLE contract_signatures (
	model           TEXT NOT NULL,
	client_format   TEXT NOT NULL,
	direction       TEXT NOT NULL,
	path            TEXT NOT NULL,
	type            TEXT NOT NULL,
	verdict         TEXT NOT NULL DEFAULT '',
	verdict_state   TEXT NOT NULL DEFAULT 'pending',
	error_count     INTEGER NOT NULL DEFAULT 0,
	judged_at       INTEGER NOT NULL DEFAULT 0,
	lease_until     INTEGER NOT NULL DEFAULT 0,
	key_id          TEXT NOT NULL DEFAULT '',
	first_trace_id  TEXT NOT NULL DEFAULT '',
	reducer_version INTEGER NOT NULL DEFAULT 1,
	PRIMARY KEY (model, client_format, direction, path, type)
);
CREATE TABLE contract_traces (
	id               TEXT PRIMARY KEY,
	key_id           TEXT NOT NULL DEFAULT '',
	trusted          INTEGER NOT NULL DEFAULT 0,
	created          INTEGER NOT NULL,
	provider         TEXT NOT NULL DEFAULT '',
	model            TEXT NOT NULL DEFAULT '',
	client_format    TEXT NOT NULL DEFAULT '',
	upstream_format  TEXT NOT NULL DEFAULT '',
	tool             TEXT NOT NULL DEFAULT '',
	tool_version     TEXT NOT NULL DEFAULT '',
	switcher_version TEXT NOT NULL DEFAULT '',
	status           TEXT NOT NULL,
	reducer_version  INTEGER NOT NULL DEFAULT 1,
	direction        TEXT NOT NULL DEFAULT ''
);
CREATE TABLE error_verdicts (
	id         INTEGER PRIMARY KEY AUTOINCREMENT,
	at         TEXT NOT NULL,
	provider   TEXT NOT NULL,
	signature  TEXT NOT NULL,
	action     TEXT NOT NULL,
	applied    INTEGER NOT NULL DEFAULT 0,
	verified   INTEGER NOT NULL DEFAULT 0,
	detail     TEXT NOT NULL DEFAULT '',
	cause      TEXT NOT NULL DEFAULT '',
	reason     TEXT NOT NULL DEFAULT '',
	note       TEXT NOT NULL DEFAULT '',
	by_model   TEXT NOT NULL DEFAULT '',
	errors     INTEGER NOT NULL DEFAULT 0,
	last_error TEXT NOT NULL DEFAULT ''
, replayed INTEGER NOT NULL DEFAULT 0);
CREATE TABLE filters (
	id         TEXT PRIMARY KEY,
	provider   TEXT NOT NULL DEFAULT '*',
	kind       TEXT NOT NULL,
	pattern    TEXT NOT NULL,
	note       TEXT NOT NULL DEFAULT '',
	enabled    INTEGER NOT NULL DEFAULT 1,
	created_at TEXT NOT NULL
);
INSERT INTO "filters" VALUES('065d2f53e6e90b2fdbed28b3253751b6','*','schema','encrypted','Cursor/MCP tool schemas; strict providers reject it',1,'2026-12-28T12:57:08.475800518Z');
INSERT INTO "filters" VALUES('146f5dfd2e5e44aa6f861eb2ef08f27a','*','schema','cache_control','not a JSON Schema keyword',1,'2026-12-28T12:57:08.475999089Z');
INSERT INTO "filters" VALUES('9a2ef7cd2bb883196ae24780499a897d','*','schema','$id','JSON Schema meta keyword some providers reject',1,'2026-12-28T12:57:08.476112563Z');
INSERT INTO "filters" VALUES('2d54dc13d24c3bfef16f4c4a2b1dc82f','*','schema','example','non-standard annotation',1,'2026-12-28T12:57:08.476217497Z');
INSERT INTO "filters" VALUES('522cc4cd8df9db18b6fc9e67ea4f6ca4','antigravity','system','^x-anthropic-billing-header:.*$','Claude Code fingerprint; Antigravity answers a false 429 when it sees it',1,'2026-12-28T12:57:08.476322495Z');
CREATE TABLE notify_channels (
	id       TEXT PRIMARY KEY,
	name     TEXT NOT NULL,
	type     TEXT NOT NULL,
	enabled  INTEGER NOT NULL DEFAULT 1,
	events   TEXT NOT NULL DEFAULT '[]',
	config   TEXT NOT NULL DEFAULT '{}',
	created  TEXT NOT NULL,
	last_at  TEXT NOT NULL DEFAULT '',
	last_err TEXT NOT NULL DEFAULT ''
);
INSERT INTO "notify_channels" VALUES('2c93f59bf746','tg','telegram',1,'[]','{"chatId":"1"}','2026-12-28T12:57:08Z','','');
CREATE TABLE oauth_pending (
	state      TEXT PRIMARY KEY,
	provider   TEXT NOT NULL,
	verifier   TEXT NOT NULL,
	label      TEXT NOT NULL DEFAULT '',
	created_at TEXT NOT NULL
);
CREATE TABLE profiles (
	id         TEXT PRIMARY KEY,
	provider   TEXT NOT NULL,
	name       TEXT NOT NULL,
	members    TEXT NOT NULL DEFAULT '[]',
	models     TEXT NOT NULL DEFAULT '',
	created_at TEXT NOT NULL,
	updated_at TEXT NOT NULL,
	UNIQUE (provider, name)
);
INSERT INTO "profiles" VALUES('622a6a8054afe46d4771ca16de3bf0bc','openai','work','["20f406ef5088464db24346b0fcca2623"]','["gpt"]','2026-12-28T12:57:08Z','2026-12-28T12:57:08Z');
CREATE TABLE provider_defs (
	id         TEXT PRIMARY KEY,
	def        TEXT NOT NULL,
	updated_at TEXT NOT NULL
);
INSERT INTO "provider_defs" VALUES('custom','{"id":"custom","kind":"apikey","api":"openai","baseUrl":"https://x/v1","headers":{"a":"b"}}','2026-12-28T12:57:08Z');
CREATE TABLE provider_models (
	provider   TEXT NOT NULL,
	model      TEXT NOT NULL,
	active     INTEGER NOT NULL DEFAULT 1,
	stale      INTEGER NOT NULL DEFAULT 0,
	first_seen TEXT NOT NULL,
	last_seen  TEXT NOT NULL,
	test_at    TEXT NOT NULL DEFAULT '',
	test_ok    INTEGER NOT NULL DEFAULT 0,
	test_ms    INTEGER NOT NULL DEFAULT 0,
	test_msg   TEXT NOT NULL DEFAULT '', test_conn TEXT NOT NULL DEFAULT '',
	PRIMARY KEY (provider, model)
);
INSERT INTO "provider_models" VALUES('openai','gpt',1,0,'2026-12-28T12:57:08Z','2026-12-28T12:57:08Z','',0,0,'','');
INSERT INTO "provider_models" VALUES('openai','mini',1,0,'2026-12-28T12:57:08Z','2026-12-28T12:57:08Z','',0,0,'','');
CREATE TABLE settings (
	key   TEXT PRIMARY KEY,
	value TEXT NOT NULL
);
INSERT INTO "settings" VALUES('filters_seeded','1');
INSERT INTO "settings" VALUES('INTACT_CONTRACT_KEY','0000000000000000000000000000000000000000000000000000000000000000');
CREATE TABLE shape_changes (
	id        INTEGER PRIMARY KEY AUTOINCREMENT,
	at        TEXT NOT NULL,
	direction TEXT NOT NULL,
	provider  TEXT NOT NULL,
	endpoint  TEXT NOT NULL,
	event     TEXT NOT NULL DEFAULT '',
	path      TEXT NOT NULL,
	kind      TEXT NOT NULL,
	old_type  TEXT NOT NULL DEFAULT '',
	new_type  TEXT NOT NULL DEFAULT '',
	sample    TEXT NOT NULL DEFAULT '',
	acked     INTEGER NOT NULL DEFAULT 0,
	client_key_id TEXT NOT NULL DEFAULT ''
, client TEXT NOT NULL DEFAULT '', verdict TEXT NOT NULL DEFAULT '', verdict_conf REAL NOT NULL DEFAULT 0, verdict_at TEXT NOT NULL DEFAULT '', auto_acked INTEGER NOT NULL DEFAULT 0, verdict_by TEXT NOT NULL DEFAULT '', verdict_note TEXT NOT NULL DEFAULT '', resolved INTEGER NOT NULL DEFAULT 0);
CREATE TABLE shape_fields (
	key       TEXT NOT NULL,
	path      TEXT NOT NULL,
	type      TEXT NOT NULL,
	seen      INTEGER NOT NULL DEFAULT 0,
	first_obs INTEGER NOT NULL,
	last_obs  INTEGER NOT NULL,
	gone      INTEGER NOT NULL DEFAULT 0,
	last_at   TEXT NOT NULL DEFAULT '',
	legacy    INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (key, path)
);
CREATE TABLE shape_keys (
	key          TEXT PRIMARY KEY,
	observations INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE upstream_error_bodies (
	provider  TEXT NOT NULL,
	signature TEXT NOT NULL,
	error_id  INTEGER NOT NULL,
	body      TEXT NOT NULL,
	PRIMARY KEY (provider, signature)
);
CREATE TABLE upstream_errors (
	id          INTEGER PRIMARY KEY AUTOINCREMENT,
	at          TEXT NOT NULL,
	provider    TEXT NOT NULL,
	connection  TEXT NOT NULL DEFAULT '',
	model       TEXT NOT NULL DEFAULT '',
	client      TEXT NOT NULL DEFAULT '',
	client_key_id TEXT NOT NULL DEFAULT '',
	endpoint    TEXT NOT NULL DEFAULT '',
	status      INTEGER NOT NULL,
	latency_ms  INTEGER NOT NULL DEFAULT 0,
	class       TEXT NOT NULL DEFAULT '',
	signature   TEXT NOT NULL DEFAULT '',
	message     TEXT NOT NULL DEFAULT '',
	quota_left  REAL NOT NULL DEFAULT -1,
	headers     TEXT NOT NULL DEFAULT '',
	resp_body   TEXT NOT NULL DEFAULT '',
	req_body    TEXT NOT NULL DEFAULT ''
);
INSERT INTO "upstream_errors" VALUES(1,'2026-12-28T12:57:08Z','openai','','','','','',429,0,'','','slow',-1.0,'','','');
CREATE TABLE usage_daily (
	day           TEXT NOT NULL,
	connection_id TEXT NOT NULL,
	model         TEXT NOT NULL,
	input_tokens  INTEGER NOT NULL DEFAULT 0,
	output_tokens INTEGER NOT NULL DEFAULT 0,
	cached_tokens INTEGER NOT NULL DEFAULT 0,
	requests      INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (day, connection_id, model)
);
INSERT INTO "usage_daily" VALUES('2026-01-01','20f406ef5088464db24346b0fcca2623','gpt',3,4,1,1);
CREATE TABLE usage_key_daily (
	day           TEXT NOT NULL,
	key_id        TEXT NOT NULL,
	model         TEXT NOT NULL,
	input_tokens  INTEGER NOT NULL DEFAULT 0,
	output_tokens INTEGER NOT NULL DEFAULT 0,
	cached_tokens INTEGER NOT NULL DEFAULT 0,
	requests      INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (day, key_id, model)
);
INSERT INTO "usage_key_daily" VALUES('2026-01-01','1bd786cb5ec57fbe76b88e69feb4e452','gpt',3,4,1,1);
CREATE INDEX upstream_errors_at ON upstream_errors (at);
CREATE INDEX upstream_errors_prov ON upstream_errors (provider, at);
CREATE INDEX error_verdicts_group ON error_verdicts (provider, signature, id);
CREATE INDEX shape_changes_acked ON shape_changes (acked, id);
DELETE FROM "sqlite_sequence";
INSERT INTO "sqlite_sequence" VALUES('upstream_errors',1);
COMMIT;
