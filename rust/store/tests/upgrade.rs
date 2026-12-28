use intact_store::{Db, args};

/// The tables as the first build that had each of them made it, before any column that `migrate` adds.
const OLDEST: &str = "
CREATE TABLE connections (id TEXT PRIMARY KEY, provider TEXT NOT NULL, label TEXT NOT NULL, secret TEXT NOT NULL,
	is_active INTEGER NOT NULL DEFAULT 1, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE usage_daily (day TEXT NOT NULL, connection_id TEXT NOT NULL, model TEXT NOT NULL, input_tokens INTEGER NOT NULL DEFAULT 0,
	output_tokens INTEGER NOT NULL DEFAULT 0, requests INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (day, connection_id, model));
CREATE TABLE usage_key_daily (day TEXT NOT NULL, key_id TEXT NOT NULL, model TEXT NOT NULL, input_tokens INTEGER NOT NULL DEFAULT 0,
	output_tokens INTEGER NOT NULL DEFAULT 0, requests INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (day, key_id, model));
CREATE TABLE api_keys (id TEXT PRIMARY KEY, name TEXT NOT NULL, key TEXT NOT NULL UNIQUE, enabled INTEGER NOT NULL DEFAULT 1,
	created_at TEXT NOT NULL);
CREATE TABLE profiles (id TEXT PRIMARY KEY, provider TEXT NOT NULL, name TEXT NOT NULL, members TEXT NOT NULL DEFAULT '[]',
	created_at TEXT NOT NULL, updated_at TEXT NOT NULL, UNIQUE (provider, name));
CREATE TABLE provider_models (provider TEXT NOT NULL, model TEXT NOT NULL, active INTEGER NOT NULL DEFAULT 1,
	stale INTEGER NOT NULL DEFAULT 0, first_seen TEXT NOT NULL, last_seen TEXT NOT NULL, test_at TEXT NOT NULL DEFAULT '',
	test_ok INTEGER NOT NULL DEFAULT 0, test_ms INTEGER NOT NULL DEFAULT 0, test_msg TEXT NOT NULL DEFAULT '', PRIMARY KEY (provider, model));
CREATE TABLE upstream_errors (id INTEGER PRIMARY KEY AUTOINCREMENT, at TEXT NOT NULL, provider TEXT NOT NULL,
	connection TEXT NOT NULL DEFAULT '', model TEXT NOT NULL DEFAULT '', client TEXT NOT NULL DEFAULT '', endpoint TEXT NOT NULL DEFAULT '',
	status INTEGER NOT NULL, latency_ms INTEGER NOT NULL DEFAULT 0, class TEXT NOT NULL DEFAULT '', signature TEXT NOT NULL DEFAULT '',
	message TEXT NOT NULL DEFAULT '', quota_left REAL NOT NULL DEFAULT -1, headers TEXT NOT NULL DEFAULT '',
	resp_body TEXT NOT NULL DEFAULT '', req_body TEXT NOT NULL DEFAULT '');
CREATE TABLE error_verdicts (id INTEGER PRIMARY KEY AUTOINCREMENT, at TEXT NOT NULL, provider TEXT NOT NULL, signature TEXT NOT NULL,
	action TEXT NOT NULL, applied INTEGER NOT NULL DEFAULT 0, verified INTEGER NOT NULL DEFAULT 0, detail TEXT NOT NULL DEFAULT '',
	cause TEXT NOT NULL DEFAULT '', reason TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '', by_model TEXT NOT NULL DEFAULT '',
	errors INTEGER NOT NULL DEFAULT 0, last_error TEXT NOT NULL DEFAULT '');
CREATE TABLE shape_fields (key TEXT NOT NULL, path TEXT NOT NULL, type TEXT NOT NULL, seen INTEGER NOT NULL DEFAULT 0,
	first_obs INTEGER NOT NULL, last_obs INTEGER NOT NULL, gone INTEGER NOT NULL DEFAULT 0, last_at TEXT NOT NULL DEFAULT '',
	PRIMARY KEY (key, path));
CREATE TABLE shape_changes (id INTEGER PRIMARY KEY AUTOINCREMENT, at TEXT NOT NULL, direction TEXT NOT NULL, provider TEXT NOT NULL,
	endpoint TEXT NOT NULL, event TEXT NOT NULL DEFAULT '', path TEXT NOT NULL, kind TEXT NOT NULL, old_type TEXT NOT NULL DEFAULT '',
	new_type TEXT NOT NULL DEFAULT '', sample TEXT NOT NULL DEFAULT '', acked INTEGER NOT NULL DEFAULT 0);
CREATE TABLE contract_findings (id TEXT PRIMARY KEY, model TEXT NOT NULL, client_format TEXT NOT NULL, direction TEXT NOT NULL,
	path TEXT NOT NULL, reducer_version INTEGER NOT NULL DEFAULT 1, tool TEXT NOT NULL DEFAULT '', class TEXT NOT NULL,
	mapping TEXT NOT NULL DEFAULT '', confidence REAL NOT NULL DEFAULT 1.0, first_trace TEXT NOT NULL,
	first_trace_trusted INTEGER NOT NULL DEFAULT 0, last_trace TEXT NOT NULL, exempt_trace TEXT NOT NULL DEFAULT '',
	count INTEGER NOT NULL DEFAULT 1, status TEXT NOT NULL DEFAULT 'open', fixed_in TEXT NOT NULL DEFAULT '',
	created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0, UNIQUE (model, client_format, direction, path));
INSERT INTO connections VALUES ('c1', 'openai', 'old', 's', 1, '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z');
INSERT INTO usage_daily VALUES ('2025-01-01', 'c1', 'm', 1, 2, 3);
INSERT INTO api_keys VALUES ('k1', 'ci', 'fixture-token', 1, '2025-01-01T00:00:00Z');
INSERT INTO profiles VALUES ('p1', 'openai', 'work', '[\"c1\"]', '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z');
INSERT INTO shape_fields VALUES ('k', 'a.{*}', 'string', 1, 1, 1, 0, ''), ('k', 'b', 'string', 1, 1, 1, 0, '');
INSERT INTO contract_findings (id, model, client_format, direction, path, class, first_trace, last_trace)
	VALUES ('f1', 'm', 'openai', 'request', 'a', 'lost', 't', 't');
";

fn temp_file(name: &str) -> String {
    let path = std::env::temp_dir().join(format!("intact-store-{name}-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path.to_string_lossy().into_owned()
}

#[test]
fn a_database_of_the_oldest_schema_is_upgraded_once() {
    let path = temp_file("oldest");
    Db::open(&path).unwrap().exec(OLDEST, &[]).unwrap();
    for start in 0..2 {
        let mut db = Db::open_store(&path).unwrap();
        let connection = &db.list_connections().unwrap()[0];
        assert!((connection.is_active, connection.standby) == (true, false) && connection.meta.is_empty(), "start {start}");
        assert_eq!(db.usage().unwrap()[0].cached_tokens, 0);
        let key = db.api_key_by_token("fixture-token").unwrap();
        assert_eq!((key.rpm, key.models, key.expires_at), (0, None, String::new()));
        assert!(db.list_profiles().unwrap()[0].models.is_empty());
        let finding = db.get_contract_finding("f1").unwrap().unwrap();
        assert_eq!((finding.clean_traces, finding.reviewed_at), (0, 0));
        // Only the start that adds the column marks the learned paths: the row written after it stays.
        let (_, fields) = db.load_shapes().unwrap();
        assert_eq!(fields.iter().filter(|f| f.legacy).map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a.{*}"], "start {start}");
        db.exec("INSERT OR IGNORE INTO shape_fields (key, path, type, first_obs, last_obs) VALUES ('k', 'c.{*}', 'x', 1, 1)", &[]).unwrap();
        db.add_shape_change(&Default::default()).unwrap();
        db.exec("INSERT OR IGNORE INTO filters (id, kind, pattern, created_at) VALUES ('x', 'schema', 'p', ?)", args!["2026"]).unwrap();
        assert_eq!(db.list_filters().unwrap().len(), 6, "the default filters are written once");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_database_of_the_go_build_opens() {
    let path = temp_file("go");
    Db::open(&path).unwrap().exec(include_str!("data/go_build.sql"), &[]).unwrap();
    let mut db = Db::open_store(&path).unwrap();
    let connection = db.list_connections().unwrap().remove(0);
    assert_eq!((connection.label.as_str(), connection.meta["project"].as_str()), ("work é <&>", "p<1>"));
    assert_eq!(db.secret(&connection.id).unwrap(), "secret-1");
    assert_eq!(db.oauth(&connection.id).unwrap().client_secret, "cs");
    let key = db.api_key_by_token("sk-intact-fixture-not-a-key").unwrap();
    assert_eq!(key.models, Some(vec!["openai/gpt<1>".to_owned()]));
    assert_eq!(db.key_usage(&key.id, "").unwrap()[0].cached_tokens, 1);
    assert_eq!(db.usage().unwrap()[0].connection_id, connection.id);
    assert_eq!(db.list_models("openai").unwrap().len(), 2);
    assert_eq!(db.list_profiles().unwrap()[0].members, [connection.id]);
    assert!(db.list_upstream_errors(&Default::default()).unwrap()[0].quota_left < 0.0);
    assert_eq!(db.list_notify_channels().unwrap()[0].config.as_ref().unwrap()["chatId"], "1");
    assert_eq!(db.provider_defs().unwrap()[0].headers["a"], "b");
    assert_eq!(db.get_contract_key().unwrap(), [0; 32]);
    assert_eq!(db.get_contract_finding("f1").unwrap().unwrap().status, "open");
    assert_eq!(db.list_filters().unwrap().len(), 5);
    drop(db);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn migrate_db_refuses_anything_but_a_file_to_postgres() {
    for (from, to) in [("", "postgres://x/y"), ("postgres://x/y", "postgres://x/z"), ("a.db", "b.db")] {
        assert!(intact_store::migrate_db(from, to, false).unwrap_err().starts_with("usage: intact migrate-db"), "{from} {to}");
    }
}
