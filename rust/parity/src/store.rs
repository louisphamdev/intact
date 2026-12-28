//! The functions of the crate `store` that cmd/parity/store.go calls too. A call is a script of operations that
//! run in turn on a fresh database in memory; the result is one text for each operation.

use std::collections::{BTreeMap, HashMap};

use intact_core::{gojson, util};
use intact_parts::provider::Def;
use intact_store::*;
use serde::Serialize;
use serde_json::{Value, json};

use super::Function;

pub const FUNCTIONS: &[Function] = &[("store.script", script)];

/// The random values that have a name, as "@c0", in the order they appeared.
#[derive(Default)]
struct Names {
    values: HashMap<String, String>,
    order: Vec<String>,
    count: HashMap<&'static str, usize>,
}

impl Names {
    fn learn(&mut self, kind: &'static str, value: &str) {
        if self.order.iter().any(|name| self.values[name] == value) {
            return;
        }
        let count = self.count.entry(kind).or_default();
        let name = format!("@{kind}{count}");
        *count += 1;
        self.values.insert(name.clone(), value.to_owned());
        self.order.push(name);
    }

    fn resolve(&self, v: &mut Value) {
        match v {
            Value::String(text) => {
                if let Some(real) = self.values.get(text) {
                    text.clone_from(real);
                }
            }
            Value::Array(all) => all.iter_mut().for_each(|v| self.resolve(v)),
            Value::Object(all) => all.values_mut().for_each(|v| self.resolve(v)),
            _ => {}
        }
    }
}

/// The clock of this run: the days around today and the milliseconds.
struct Clock {
    days: Vec<String>,
    ms: i64,
}

impl Clock {
    fn read(db: &mut Db) -> Self {
        let sql = "SELECT strftime('%Y-%m-%d', 'now'), strftime('%Y-%m-%d', 'now', '-1 day'), strftime('%Y-%m-%d', 'now', '+1 day'), \
                   CAST(strftime('%s', 'now') AS INTEGER)";
        let row = db.query_row(sql, &[]).unwrap().unwrap();
        Self { days: (0..3).map(|i| row.str(i)).collect(), ms: row.int(3) * 1000 }
    }

    /// Replaces the times of today by NOW and 0.
    fn clean(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for day in &self.days {
            let mut from = 0;
            while let Some(at) = out[from..].find(&format!("{day}T")).map(|i| from + i) {
                let end = out[at..].find('Z').map(|i| at + i + 1);
                match end.filter(|end| end - at <= 30 && parse_rfc3339(&out[at..*end]).is_some()) {
                    Some(end) => out.replace_range(at..end, "NOW"),
                    None => from = at + day.len(),
                }
            }
        }
        let bytes = out.as_bytes();
        let (mut result, mut kept, mut i) = (String::new(), 0, 0);
        while i < bytes.len() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i - start >= 13 && out[start..i].parse::<i64>().is_ok_and(|n| (n - self.ms).abs() < 86_400_000) {
                result.push_str(&out[kept..start]);
                result.push('0');
                kept = i;
            }
            i += usize::from(i == start);
        }
        result.push_str(&out[kept..]);
        result
    }
}

/// Gives the times that the last operation wrote a value that does not depend on the clock.
fn settle(db: &mut Db, clock: &Clock, seq: usize) {
    let (low, high) = (format!("{}T00:00:00Z", clock.days[1]), format!("{}T23:59:59Z", clock.days[2]));
    let text = format!("2001-01-01T00:{:02}:{:02}Z", seq / 60, seq % 60);
    for c in [
        "connections.created_at",
        "connections.updated_at",
        "api_keys.created_at",
        "api_keys.last_used",
        "profiles.created_at",
        "profiles.updated_at",
        "filters.created_at",
        "notify_channels.created",
        "notify_channels.last_at",
        "provider_models.first_seen",
        "provider_models.last_seen",
        "provider_models.test_at",
        "shape_changes.at",
        "shape_changes.verdict_at",
    ] {
        let (table, column) = c.split_once('.').unwrap();
        db.exec(&format!("UPDATE {table} SET {column} = ? WHERE {column} BETWEEN ? AND ?"), args![&text, &low, &high]).unwrap();
    }
    let ms = 1_600_000_000_000 + seq as i64 * 1000;
    for c in [
        "contract_findings.created_at",
        "contract_findings.updated_at",
        "contract_findings.reviewed_at",
        "contract_finding_history.at",
        "contract_shapes.created_at",
        "contract_learned.first_seen",
        "contract_learned.last_seen",
        "contract_signatures.judged_at",
    ] {
        let (table, column) = c.split_once('.').unwrap();
        let sql = format!("UPDATE {table} SET {column} = ? WHERE {column} BETWEEN ? AND ?");
        db.exec(&sql, args![ms, clock.ms - 86_400_000, clock.ms + 86_400_000]).unwrap();
    }
}

/// The arguments of one operation.
struct Op<'a>(&'a Value);

impl Op<'_> {
    fn s(&self, key: &str) -> &str {
        gojson::text(&self.0[key])
    }

    fn i(&self, key: &str) -> i64 {
        self.0[key].as_i64().unwrap_or(0)
    }

    fn f(&self, key: &str) -> f64 {
        gojson::num(&self.0[key])
    }

    fn b(&self, key: &str) -> bool {
        self.0[key].as_bool().unwrap_or(false)
    }

    fn list(&self, key: &str) -> Vec<String> {
        self.0[key].as_array().map(|all| all.iter().map(|v| gojson::text(v).to_owned()).collect()).unwrap_or_default()
    }

    fn map(&self, key: &str) -> BTreeMap<String, String> {
        self.0[key].as_object().map(|all| all.iter().map(|(k, v)| (k.clone(), gojson::text(v).to_owned())).collect()).unwrap_or_default()
    }

    fn typed<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_value(self.0.clone()).unwrap()
    }

    fn trace(&self) -> ContractTrace {
        ContractTrace {
            id: self.s("id").into(),
            key_id: self.s("keyId").into(),
            trusted: self.b("trusted"),
            created: self.i("created"),
            provider: self.s("provider").into(),
            model: self.s("model").into(),
            client_format: self.s("clientFormat").into(),
            upstream_format: self.s("upstreamFormat").into(),
            tool: self.s("tool").into(),
            tool_version: self.s("toolVersion").into(),
            switcher_version: self.s("switcherVersion").into(),
            status: self.s("status").into(),
            reducer_version: self.i("reducerVersion"),
            direction: self.s("direction").into(),
        }
    }

    fn finding(&self) -> ContractFinding {
        ContractFinding {
            id: self.s("id").into(),
            model: self.s("model").into(),
            client_format: self.s("clientFormat").into(),
            direction: self.s("direction").into(),
            path: self.s("path").into(),
            reducer_version: self.i("reducerVersion"),
            tool: self.s("tool").into(),
            class: self.s("class").into(),
            mapping: self.s("mapping").into(),
            confidence: self.f("confidence"),
            first_trace: self.s("firstTrace").into(),
            first_trace_trusted: self.b("first_trace_trusted"),
            last_trace: self.s("lastTrace").into(),
            exempt_trace: self.s("exemptTrace").into(),
            count: self.i("count"),
            status: self.s("status").into(),
            fixed_in: self.s("fixedIn").into(),
            clean_traces: self.i("cleanTraces"),
            created_at: self.i("createdAt"),
            updated_at: self.i("updatedAt"),
            ..ContractFinding::default()
        }
    }

    fn verdict(&self) -> Verdict {
        Verdict {
            cause: self.s("cause").into(),
            conf: self.f("conf"),
            by: self.s("by").into(),
            note: self.s("note").into(),
            ack: self.b("ack"),
            resolved: self.b("resolved"),
        }
    }
}

type Outcome = Result<String>;

fn value<T: Serialize>(result: Result<T>) -> Outcome {
    result.map(|v| gojson::marshal_string(&v))
}

fn done(result: Result<()>) -> Outcome {
    value(result.map(|()| "ok"))
}

fn run(db: &mut Db, names: &mut Names, name: &str, a: &Op) -> Outcome {
    let id = a.s("id");
    // The key of a signature.
    let (model, format, direction, path, kind) = (a.s("model"), a.s("format"), a.s("direction"), a.s("path"), a.s("type"));
    match name {
        "CreateConnection" => {
            let c = db.create_connection(a.s("provider"), a.s("label"), a.s("secret"))?;
            names.learn("c", &c.id);
            value(Ok(c))
        }
        "ListConnections" => value(db.list_connections()),
        "Secret" => value(db.secret(id)),
        "DeleteConnection" => done(db.delete_connection(id)),
        "SetLabel" => done(db.set_label(id, a.s("label"))),
        "SetProvider" => done(db.set_provider(id, a.s("provider"))),
        "SetMeta" => done(db.set_meta(id, &a.map("kv"))),
        "SetBaseURL" => done(db.set_base_url(id, a.s("baseUrl"))),
        "SetActive" => done(db.set_active(id, a.b("on"))),
        "SetStandby" => done(db.set_standby(id, a.b("on"))),
        "OAuth" => value(db.oauth(id).map(|c| [c.refresh_token, c.token_url, c.client_id, c.client_secret, c.expires_at])),
        "SetOAuth" => done(db.set_oauth(
            id,
            &OAuthCreds {
                refresh_token: a.s("refreshToken").into(),
                token_url: a.s("baseUrl").into(),
                client_id: a.s("name").into(),
                client_secret: a.s("secret").into(),
                expires_at: a.s("expiresAt").into(),
            },
        )),
        "UpdateAccessToken" => done(db.update_access_token(id, a.s("token"), a.s("expiresAt"))),
        "UpdateAfterRefresh" => done(db.update_after_refresh(id, a.s("token"), a.s("refreshToken"), a.s("expiresAt"))),
        "CreateAPIKey" => {
            let k = db.create_api_key(a.s("name"), &a.list("models"))?;
            names.learn("k", &k.id);
            names.learn("t", &k.key);
            names.learn("tail", &format!("••••••••{}", &k.key[k.key.len() - 4..]));
            value(Ok(k))
        }
        "ListAPIKeys" => value(db.list_api_keys()),
        "RevealAPIKey" => value(db.reveal_api_key(id)),
        "SetAPIKeyEnabled" => done(db.set_api_key_enabled(id, a.b("on"))),
        "SetAPIKeyModels" => done(db.set_api_key_models(id, &a.list("models"))),
        "DeleteAPIKey" => done(db.delete_api_key(id)),
        "ValidAPIKey" => value(Ok(db.valid_api_key(a.s("token")))),
        "SetAPIKeyTrusted" => done(db.set_api_key_trusted(id, a.b("on"))),
        "IsKeyTrusted" => value(Ok(db.is_key_trusted(id))),
        "APIKeyInfoByToken" => value(Ok(db.api_key_info_by_token(a.s("token")))),
        "APIKeyByToken" => value(Ok(db.api_key_by_token(a.s("token")))),
        "SetAPIKeyLimits" => done(db.set_api_key_limits(id, a.s("expiresAt"), a.i("rpm"))),
        "Expired" => {
            let key = APIKey { expires_at: a.s("expiresAt").into(), ..APIKey::default() };
            value(Ok(key.expired(parse_rfc3339(a.s("now")).unwrap())))
        }
        "AddKeyUsage" => done(db.add_key_usage(a.s("day"), id, model, a.i("input"), a.i("output"), a.i("cached"))),
        "KeyUsage" => value(db.key_usage(id, a.s("since"))),
        "AddUsage" => done(db.add_usage(a.s("day"), id, model, a.i("input"), a.i("output"), a.i("cached"))),
        // The rows are ordered by the connection id, which is random: order them by its name.
        "Usage" => value(db.usage().map(|mut rows| {
            let named = |id: &str| names.order.iter().find(|n| names.values[*n] == id).map_or(id, String::as_str).to_owned();
            rows.sort_by(|a, b| {
                b.day.cmp(&a.day).then_with(|| named(&a.connection_id).cmp(&named(&b.connection_id))).then_with(|| a.model.cmp(&b.model))
            });
            rows
        })),
        "SyncModels" => {
            let off = a.0["off"].as_array().map(|_| a.list("off"));
            let start = off.map(|off| move |m: &str| !off.iter().any(|o| o == m));
            let added = db.sync_models(a.s("provider"), &a.list("ids"), a.b("live"), start.as_ref().map(|f| f as &dyn Fn(&str) -> bool));
            value(added.map(NilVec))
        }
        "ListModels" => value(db.list_models(a.s("provider"))),
        "InactiveModels" => {
            let off: BTreeMap<String, bool> = db.inactive_models(a.s("provider")).into_iter().map(|m| (m, true)).collect();
            value(Ok(off))
        }
        "CopyModels" => done(db.copy_models(a.s("from"), a.s("to"))),
        "SetModelsActive" => value(db.set_models_active(a.s("provider"), &a.list("models"), a.b("on"))),
        "DeleteModels" => value(db.delete_models(a.s("provider"), &a.list("models"))),
        "RecordModelTest" => done(db.record_model_test(a.s("provider"), model, a.b("ok"), a.i("ms"), a.s("msg"), a.s("conn"))),
        "AddUpstreamError" => value(db.add_upstream_error(&UpstreamError {
            at: a.s("at").into(),
            provider: a.s("provider").into(),
            connection: a.s("connectionId").into(),
            model: model.into(),
            client: a.s("client").into(),
            client_key_id: a.s("clientKeyId").into(),
            endpoint: a.s("endpoint").into(),
            status: a.i("status"),
            latency_ms: a.i("latencyMs"),
            class: a.s("class").into(),
            signature: a.s("signature").into(),
            message: a.s("message").into(),
            quota_left: a.f("quotaLeft"),
            headers: a.s("headers").into(),
            resp_body: a.s("respBody").into(),
            req_body: a.s("reqBody").into(),
            ..UpstreamError::default()
        })),
        "SetErrorQuota" => done(db.set_error_quota(a.i("n"), a.f("left"), a.s("class"))),
        "ListUpstreamErrors" => value(db.list_upstream_errors(&ErrorFilter {
            provider: a.s("provider").into(),
            class: a.s("class").into(),
            signature: a.s("signature").into(),
            since: a.s("since").into(),
            status: a.i("status"),
            limit: a.i("limit"),
            full: a.b("full"),
        })),
        "GetUpstreamError" => value(db.get_upstream_error(a.i("n"))),
        "PruneUpstreamErrors" => done(db.prune_upstream_errors(a.i("days"), a.i("max"))),
        "SaveErrorBody" => done(db.save_error_body(a.s("provider"), a.s("signature"), a.i("n"), a.s("body"))),
        "ErrorBody" => value(db.error_body(a.s("provider"), a.s("signature"))),
        "CountUpstreamErrorsSince" => value(Ok(db.count_upstream_errors_since(a.s("provider"), a.s("since")))),
        "AddErrorVerdict" => value(db.add_error_verdict(ErrorVerdict {
            at: a.s("at").into(),
            provider: a.s("provider").into(),
            signature: a.s("signature").into(),
            action: a.s("action").into(),
            applied: a.b("applied"),
            verified: a.b("verified"),
            detail: a.s("detail").into(),
            cause: a.s("cause").into(),
            reason: a.s("reason").into(),
            note: a.s("note").into(),
            by: a.s("by").into(),
            errors: a.i("errors"),
            last_error: a.s("lastError").into(),
            replayed: a.b("replayed"),
            ..ErrorVerdict::default()
        })),
        "ErrorVerdicts" => value(db.error_verdicts()),
        "ListErrorVerdicts" => value(db.list_error_verdicts(a.i("limit"))),
        "GetSetting" => value(db.get_setting(a.s("key"))),
        "SetSetting" => done(db.set_setting(a.s("key"), a.s("value"))),
        "ListFilters" => value(db.list_filters()),
        "SaveFilter" => {
            let f = db.save_filter(a.typed())?;
            names.learn("f", &f.id);
            value(Ok(f))
        }
        "DeleteFilter" => done(db.delete_filter(id)),
        "ListNotifyChannels" => value(db.list_notify_channels()),
        "SaveNotifyChannel" => {
            let c = db.save_notify_channel(a.typed())?;
            names.learn("n", &c.id);
            value(Ok(c))
        }
        "DeleteNotifyChannel" => done(db.delete_notify_channel(id)),
        "NoteNotifySent" => {
            db.note_notify_sent(id, a.s("error"));
            done(Ok(()))
        }
        "PutPendingLogin" => done(db.put_pending_login(&PendingLogin {
            state: a.s("state").into(),
            provider: a.s("provider").into(),
            verifier: a.s("secret").into(),
            label: a.s("label").into(),
            ..PendingLogin::default()
        })),
        "TakePendingLogin" => {
            let p = db.take_pending_login(a.s("state"));
            value(Ok(p.map(|p| [p.state, p.provider, p.verifier, p.label, util::rfc3339(p.created)])))
        }
        "CreateProfile" => {
            let p = db.create_profile(a.s("provider"), a.s("name"), &a.list("members"), &a.list("models"))?;
            names.learn("p", &p.id);
            value(Ok(p))
        }
        "ListProfiles" => value(db.list_profiles()),
        "UpdateProfile" => {
            let given = |key: &str| a.0[key].is_array().then(|| a.list(key));
            let change =
                ProfileUpdate { name: a.0["name"].as_str().map(str::to_owned), members: given("members"), models: given("models") };
            value(db.update_profile(id, change))
        }
        "Profile" => value(db.profile(id)),
        "DeleteProfile" => done(db.delete_profile(id)),
        "ProviderDefs" => value(db.provider_defs()),
        "PutProviderDef" => done(db.put_provider_def(&a.typed::<Def>())),
        "DeleteProviderDef" => done(db.delete_provider_def(id)),

        "UnreviewedShapeChanges" => value(db.unreviewed_shape_changes(a.i("limit"))),
        "SetShapeVerdict" => done(db.set_shape_verdict(a.i("n"), &a.verdict())),
        "UnresolvedShapeChanges" => value(db.unresolved_shape_changes(a.i("limit"))),
        "ShapeChangesSince" => value(db.shape_changes_since(a.s("at"))),
        "LoadShapes" => value(db.load_shapes().map(|(keys, fields)| (keys, NilVec(fields)))),
        "SaveShapes" => {
            let keys = a.0["keys"].as_object().map(|all| all.iter().map(|(k, v)| (k.clone(), v.as_i64().unwrap_or(0))).collect());
            let field = |v: &Value| {
                let f = Op(v);
                ShapeField {
                    key: f.s("key").into(),
                    path: f.s("path").into(),
                    kind: f.s("type").into(),
                    seen: f.i("seen"),
                    first_obs: f.i("firstObs"),
                    last_obs: f.i("lastObs"),
                    gone: f.b("gone"),
                    last_at: f.s("lastAt").into(),
                    legacy: f.b("legacy"),
                }
            };
            let fields: Vec<ShapeField> = a.0["fields"].as_array().map(|all| all.iter().map(field).collect()).unwrap_or_default();
            done(db.save_shapes(&keys.unwrap_or_default(), &fields))
        }
        "AddShapeChange" => done(db.add_shape_change(&ShapeChange {
            at: a.s("at").into(),
            direction: direction.into(),
            provider: a.s("provider").into(),
            endpoint: a.s("endpoint").into(),
            event: a.s("event").into(),
            path: path.into(),
            kind: a.s("kind").into(),
            old_type: a.s("oldType").into(),
            new_type: a.s("newType").into(),
            sample: a.s("sample").into(),
            client: a.s("client").into(),
            client_key_id: a.s("clientKeyId").into(),
            ..ShapeChange::default()
        })),
        // The Go filter has no JSON tags, so its fields are read by name without their case.
        "ListShapeChanges" => value(db.list_shape_changes(&ShapeChangeFilter {
            provider: a.s("provider").into(),
            direction: direction.into(),
            unacked: a.b("unacked"),
            since_id: a.i("sinceId"),
            limit: a.i("limit"),
        })),
        "AckShapeChanges" => {
            let ids: Vec<i64> = a.0["numbers"].as_array().map(|all| all.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
            value(db.ack_shape_changes(&ids))
        }
        "CountUnackedShapeChanges" => value(Ok(db.count_unacked_shape_changes())),

        "GetContractKey" => {
            let key = util::hex(&db.get_contract_key()?);
            names.learn("h", &key);
            value(Ok(key))
        }
        "InsertContractTrace" => done(db.insert_contract_trace(&a.trace())),
        "GetContractTrace" => value(db.get_contract_trace(id)),
        "UpdateContractTraceStatusCAS" => value(db.update_contract_trace_status_cas(id, a.s("old"), a.s("new"))),
        "UpdateContractTraceStatus" => done(db.update_contract_trace_status(id, a.s("new"))),
        "UpdateContractTraceTrusted" => done(db.update_contract_trace_trusted(id, a.b("on"))),
        "ResetStartupTraces" => done(db.reset_startup_traces()),
        "CommitIntactShapesAndSeal" => {
            value(db.commit_intact_shapes_and_seal(id, a.s("new"), a.s("request"), a.s("response"), a.i("time")))
        }
        "UpdateContractTraceVersions" => {
            done(db.update_contract_trace_versions(id, a.s("toolVersion"), a.s("switcherVersion"), a.s("in"), a.s("out")))
        }
        "InsertContractShape" => done(db.insert_contract_shape(id, a.s("half"), direction, a.s("record"), a.i("time"))),
        "BulkShapes" => {
            for i in 0..a.i("n") {
                let id = format!("bulk-{model}-{i}");
                let created = a.i("time") + i;
                let trace = ContractTrace {
                    id: id.clone(),
                    model: model.into(),
                    trusted: true,
                    created,
                    status: "done".into(),
                    ..Default::default()
                };
                db.insert_contract_trace(&trace)?;
                db.insert_contract_shape(&id, "intact", direction, "{}", created)?;
                if i < 25 {
                    db.upsert_contract_finding(&ContractFinding {
                        id: id.clone(),
                        model: model.into(),
                        path: id.clone(),
                        class: "lost".into(),
                        exempt_trace: id,
                        updated_at: a.i("time") + i % 7,
                        ..Default::default()
                    })?;
                }
            }
            done(Ok(()))
        }
        "GetContractShape" => value(db.get_contract_shape(id, a.s("half"), direction)),
        "ListContractShapesForTrace" => value(db.list_contract_shapes_for_trace(id)),
        "CountContractShapes" => value(db.count_contract_shapes(model, direction)),
        "UpsertContractFinding" => done(db.upsert_contract_finding(&a.finding())),
        "GetContractFinding" => value(db.get_contract_finding(id)),
        "GetContractFindingByPath" => value(db.get_contract_finding_by_path(model, format, direction, path)),
        "ListContractFindings" => value(db.list_contract_findings(a.s("status"), a.i("time"), a.b("trustedOnly"))),
        "UnreviewedContractFindings" => value(db.unreviewed_contract_findings(a.i("limit"))),
        "UnresolvedContractFindings" => value(db.unresolved_contract_findings(a.i("limit"))),
        "SetContractFindingReview" => done(db.set_contract_finding_review(id, &a.verdict())),
        "UpdateContractFindingStatus" => {
            value(db.update_contract_finding_status(id, a.s("old"), a.s("new"), a.s("who"), a.s("note"), a.s("fixedIn")))
        }
        "UpsertContractLearned" => done(db.upsert_contract_learned(&ContractLearned {
            kind: a.s("kind").into(),
            subject: a.s("subject").into(),
            direction: direction.into(),
            half: a.s("half").into(),
            format: format.into(),
            event: a.s("event").into(),
            path: path.into(),
            value_type: kind.into(),
            seen: a.i("seen"),
            first_seen: a.i("firstSeen"),
            last_seen: a.i("lastSeen"),
            gone: a.i("gone"),
            reducer_version: a.i("reducerVersion"),
            key_id: a.s("keyId").into(),
            first_trace_id: a.s("firstTraceId").into(),
        })),
        "ListContractLearned" => value(db.list_contract_learned(a.s("kind"), a.s("subject"))),
        "ResetContract" => done(db.reset_contract(id, a.i("version"))),
        "PruneContracts" => done(db.prune_contracts(jiff_ms(a.i("time")), a.i("version"))),
        "MigrateContract" => done(db.migrate()),
        "GetContractSignature" => value(db.get_contract_signature(model, format, direction, path, kind)),
        "InsertContractSignature" => done(db.insert_contract_signature(&ContractSignature {
            model: model.into(),
            client_format: a.s("clientFormat").into(),
            direction: direction.into(),
            path: path.into(),
            value_type: kind.into(),
            verdict: a.s("verdict").into(),
            verdict_state: a.s("verdictState").into(),
            error_count: a.i("errorCount"),
            judged_at: a.i("judgedAt"),
            lease_until: a.i("leaseUntil"),
            key_id: a.s("keyId").into(),
            first_trace_id: a.s("firstTraceId").into(),
            reducer_version: a.i("reducerVersion"),
        })),
        "LeaseContractSignature" => value(db.lease_contract_signature(model, format, direction, path, kind, a.i("time"))),
        "IncrementSignatureError" => done(db.increment_signature_error(model, format, direction, path, kind)),
        "UpdateSignatureVerdict" => {
            let (verdict, state) = (a.s("verdict"), a.s("verdictState"));
            done(db.update_signature_verdict(model, format, direction, path, kind, verdict, state, a.i("time")))
        }
        "ListContractSignatures" => value(db.list_contract_signatures(a.s("state"))),
        "IncrementFindingCleanTraces" => done(db.increment_finding_clean_traces(id)),
        "ListTrustedSwitcherVersions" => value(db.list_trusted_switcher_versions(model)),
        "GetLastFindingHistory" => value(db.get_last_finding_history(id)),
        "IncrementContractCounter" => done(db.increment_contract_counter(a.s("name"), a.i("n"))),
        "GetContractCounter" => value(db.get_contract_counter(a.s("name"))),
        "ListFindingHistory" => value(db.list_finding_history(id)),
        "ListRecentTraces" => value(db.list_recent_traces(a.i("limit"))),
        "ReviewSignatureVerdict" => value(db.review_signature_verdict(model, format, direction, path, kind, a.s("action"))),
        _ => panic!("no operation {name}"),
    }
}

fn jiff_ms(ms: i64) -> intact_store::Timestamp {
    intact_store::Timestamp::from_millisecond(ms).unwrap_or_default()
}

fn script(args: &[Value]) -> Value {
    let mut db = Db::open_store(":memory:").unwrap();
    let clock = Clock::read(&mut db);
    let mut names = Names::default();
    db.exec("UPDATE filters SET created_at = printf('2001-01-01T00:00:00.%06dZ', rowid)", &[]).unwrap();
    for f in db.list_filters().unwrap() {
        names.learn("f", &f.id);
    }
    let changes = |db: &mut Db| db.query_row("SELECT total_changes()", &[]).unwrap().unwrap().int(0);
    let mut out = Vec::new();
    for (seq, op) in args[0].as_array().unwrap().iter().enumerate() {
        let mut op = op.clone();
        names.resolve(&mut op);
        let name = op["op"].as_str().unwrap().to_owned();
        let before = changes(&mut db);
        let mut text = run(&mut db, &mut names, &name, &Op(&op)).unwrap_or_else(|e| format!("error: {e}"));
        for n in &names.order {
            text = text.replace(&names.values[n], n);
        }
        out.push(json!(format!("{name} {}", clock.clean(&text))));
        if changes(&mut db) != before {
            settle(&mut db, &clock, seq);
        }
    }
    Value::Array(out)
}
