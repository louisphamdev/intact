//! The tests of new models, by the policy of the provider.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use super::Api;
use super::BoxFuture;
use super::ctx::{Ctx, Token};
use super::http::{Req, Writer};
use super::profiles::read_object;
use intact_core::gojson::{self, null_is_zero};
use intact_core::log;
use intact_core::util::{Mutex, rfc3339};
use intact_store::parse_rfc3339;

const TEST_EVERY: Duration = Duration::from_secs(6 * 3600);
const FETCH_EVERY: Duration = Duration::from_secs(3600);
const LOOP_TICK: Duration = Duration::from_secs(600);
const WORKERS: usize = 3;
const RUN_LIMIT: Duration = Duration::from_secs(2 * 3600);
/// A model still rate-limited after the retry is tested again this much later, not at the next full run.
const LIMITED_RETEST_AFTER: Duration = Duration::from_secs(30 * 60);
/// How long a rate-limited test waits before its one retry.
const RETRY_AFTER: Duration = if cfg!(test) { Duration::from_millis(1) } else { Duration::from_secs(15) };

/// How the models of a provider are switched on without the operator: with `auto_test`, a model is on only when a
/// test call works; with `only_free`, only models whose name says free are on (and tested).
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelPolicy {
    #[serde(deserialize_with = "null_is_zero")]
    pub auto_test: bool,
    #[serde(deserialize_with = "null_is_zero")]
    pub only_free: bool,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub last_run: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub last_result: String,
}

impl ModelPolicy {
    /// Whether the policy lets a model be on at all.
    pub fn wanted(&self, model: &str) -> bool {
        !self.only_free || model.to_lowercase().contains("free")
    }

    /// Whether a model that appears in a list is switched on at once.
    pub fn starts_on(&self, model: &str) -> bool {
        !self.auto_test && self.wanted(model)
    }
}

pub fn policy_key(provider: &str) -> String {
    format!("model-policy:{provider}")
}

#[derive(Clone)]
struct Running {
    ctx: Ctx,
    stop: Token,
    done: Token,
}

type Runs = Arc<Mutex<HashMap<String, Running>>>;

/// The providers being tested, one run at a time each. A run can be stopped, because the policy changed under it.
#[derive(Default)]
pub struct AutoState(Runs);

impl AutoState {
    /// Claims the test run of a provider. `None` when one is running.
    pub fn start(&self, provider: &str) -> Option<AutoRun> {
        let mut all = self.0.lock();
        if all.contains_key(provider) {
            return None;
        }
        let (stop, done) = (Token::default(), Token::default());
        let run = Running { ctx: Ctx::default().with_token(stop.clone()).within(RUN_LIMIT), stop, done };
        all.insert(provider.to_owned(), run.clone());
        Some(AutoRun { all: Arc::clone(&self.0), provider: provider.to_owned(), run })
    }

    /// Stops the run of a provider and waits for its end, so it cannot undo what comes next.
    pub async fn stop(&self, provider: &str) {
        let run = self.0.lock().get(provider).cloned();
        if let Some(run) = run {
            run.stop.cancel();
            run.done.cancelled().await;
        }
    }

    pub fn is_running(&self, provider: &str) -> bool {
        self.0.lock().contains_key(provider)
    }
}

/// The running tests of a provider. Its drop ends the run.
pub struct AutoRun {
    all: Runs,
    provider: String,
    run: Running,
}

impl Drop for AutoRun {
    fn drop(&mut self) {
        self.all.lock().remove(&self.provider);
        self.run.stop.cancel();
        self.run.done.cancel();
    }
}

/// A status that says nothing about the model itself. zencore answers 503 while it waits for a new egress address.
fn busy(status: u16) -> bool {
    matches!(status, 429 | 503)
}

#[derive(Default)]
struct Progress {
    test: VecDeque<String>,
    limited: Vec<String>,
    works: usize,
}

async fn worker(api: Arc<Api>, ctx: Ctx, provider: String, progress: Arc<Mutex<Progress>>) {
    loop {
        let next = progress.lock().test.pop_front();
        let Some(model) = next.filter(|_| ctx.err().is_none()) else { return };
        let mut result = api.run_model_test(&ctx, &provider, &model, "").await;
        if busy(result.status) {
            tokio::select! {
                () = tokio::time::sleep(RETRY_AFTER) => result = api.run_model_test(&ctx, &provider, &model, "").await,
                () = ctx.done() => {}
            }
        }
        if ctx.err().is_some() {
            return;
        }
        if busy(result.status) {
            let why = if result.status == 503 { "provider busy" } else { "rate limited" };
            result.message = format!("{why}, tested again later: {}", result.message);
            progress.lock().limited.push(model.clone());
        }
        let ok = result.ok;
        let id = provider.clone();
        api.store
            .run(move |db| {
                let _ = db.record_model_test(&id, &model, result.ok, result.ms, &result.message, &result.account);
                let _ = db.set_models_active(&id, &[model], result.ok);
            })
            .await;
        if ok {
            progress.lock().works += 1;
        }
    }
}

/// Tests rate-limited models again later. Boxed, because the run that asks for it is the one that it starts.
fn retest_later(api: Arc<Api>, provider: String, models: Vec<String>) -> BoxFuture<'static, ()> {
    Box::pin(async move {
        tokio::time::sleep(LIMITED_RETEST_AFTER).await;
        if api.model_policy(&provider).await.auto_test
            && let Some(run) = api.auto.start(&provider)
        {
            api.auto_test_held(run, &provider, Some(models), true).await;
        }
    })
}

impl Api {
    pub async fn model_policy(&self, provider: &str) -> ModelPolicy {
        let key = policy_key(provider);
        let stored = self.store.run(move |db| db.get_setting(&key)).await.unwrap_or_default();
        gojson::parse_as(stored.as_bytes()).unwrap_or_default()
    }

    async fn save_model_policy(&self, provider: &str, policy: &ModelPolicy) -> Result<(), String> {
        let (key, value) = (policy_key(provider), gojson::marshal_string(policy));
        self.store.run(move |db| db.set_setting(&key, &value)).await.map_err(|e| e.message)
    }

    /// Sets every switch from the policy: without `auto_test`, on when wanted; with it, a full test run in the
    /// background.
    async fn apply_policy(self: &Arc<Self>, provider: &str, policy: &ModelPolicy) -> Result<(), String> {
        if policy.auto_test {
            // Marked running before the reply, so a caller that polls sees the run.
            if let Some(run) = self.auto.start(provider) {
                let (api, provider) = (Arc::clone(self), provider.to_owned());
                tokio::spawn(async move { api.auto_test_held(run, &provider, None, false).await });
            }
            return Ok(());
        }
        let (provider, policy) = (provider.to_owned(), policy.clone());
        self.store
            .run(move |db| {
                let rows = db.list_models(&provider)?;
                let (on, off): (Vec<_>, Vec<_>) = rows.into_iter().map(|row| row.model).partition(|m| policy.wanted(m));
                db.set_models_active(&provider, &on, true)?;
                db.set_models_active(&provider, &off, false).map(drop)
            })
            .await
            .map_err(|e: intact_store::DbError| e.message)
    }

    /// Stores a new policy and applies it.
    pub async fn update_policy(self: &Arc<Self>, provider: &str, auto_test: bool, only_free: bool) -> Result<ModelPolicy, String> {
        // A run under the old policy would undo the new one.
        self.auto.stop(provider).await;
        let mut policy = self.model_policy(provider).await;
        (policy.auto_test, policy.only_free) = (auto_test, only_free);
        self.save_model_policy(provider, &policy).await?;
        self.apply_policy(provider, &policy).await?;
        Ok(policy)
    }

    /// Tests each wanted model and switches it on when it answers, off when it does not. `None` reads the list of
    /// the provider again, which drops the models that it no longer lists, and tests all of them.
    pub async fn auto_test(self: &Arc<Self>, provider: &str, models: Option<Vec<String>>) {
        if let Some(run) = self.auto.start(provider) {
            self.auto_test_held(run, provider, models, false).await;
        }
    }

    /// Tests the models in the run that the caller holds. `None` is every model. A `retest` (of models that were
    /// rate-limited) does not plan another one.
    pub async fn auto_test_held(self: &Arc<Self>, run: AutoRun, provider: &str, models: Option<Vec<String>>, retest: bool) {
        let ctx = run.run.ctx.clone();
        let policy = self.model_policy(provider).await;
        let full = models.is_none();
        let models = match models {
            Some(models) => models,
            None => {
                self.refresh_catalog(&ctx, provider).await;
                let id = provider.to_owned();
                match self.store.run(move |db| db.list_models(&id)).await {
                    Ok(rows) => rows.into_iter().map(|row| row.model).collect(),
                    Err(err) => return log!("autotest {provider}: {}", err.message),
                }
            }
        };
        let (test, off): (Vec<_>, Vec<_>) = models.into_iter().partition(|m| policy.wanted(m));
        let id = provider.to_owned();
        let _ = self.store.run(move |db| db.set_models_active(&id, &off, false)).await;
        let total = test.len();
        let progress = Arc::new(Mutex::new(Progress { test: test.into(), ..Progress::default() }));
        let mut workers = JoinSet::new();
        for _ in 0..WORKERS {
            workers.spawn(worker(Arc::clone(self), ctx.clone(), provider.to_owned(), Arc::clone(&progress)));
        }
        while workers.join_next().await.is_some() {}
        let (limited, works) = {
            let mut progress = progress.lock();
            (std::mem::take(&mut progress.limited), progress.works)
        };
        if !limited.is_empty() && !retest && ctx.err().is_none() {
            tokio::spawn(retest_later(Arc::clone(self), provider.to_owned(), limited));
        }
        if full && ctx.err().is_none() {
            let mut policy = self.model_policy(provider).await;
            policy.last_run = rfc3339(jiff::Timestamp::now());
            policy.last_result = format!("{works} of {total} tested work");
            let _ = self.save_model_policy(provider, &policy).await;
        }
        drop(run);
    }

    /// Keeps the model lists current without a client that asks: it reads again each list that is older than
    /// FETCH_EVERY or that failed, and tests again each provider under `auto_test` after TEST_EVERY.
    pub async fn auto_test_loop(self: Arc<Self>) {
        tokio::time::sleep(Duration::from_secs(60)).await;
        loop {
            for provider in self.active_providers().await {
                let fresh = self.cat.get(&provider).is_some_and(|e| e.ok && !older(e.read_at, FETCH_EVERY));
                if !fresh {
                    self.refresh_catalog(&Ctx::default().within(Duration::from_secs(60)), &provider).await;
                }
                let policy = self.model_policy(&provider).await;
                if !policy.auto_test || parse_rfc3339(&policy.last_run).is_some_and(|at| !older(at, TEST_EVERY)) {
                    continue;
                }
                self.auto_test(&provider, None).await;
            }
            tokio::time::sleep(LOOP_TICK).await;
        }
    }

    pub async fn get_model_policy(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let provider = r.var("id");
        let policy = self.model_policy(provider).await;
        w.json(&PolicyState { policy, running: self.auto.is_running(provider) }).await;
    }

    pub async fn set_model_policy(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(body) = read_object::<ModelPolicy>(r, 1 << 16).await else { return w.error(400, "bad json").await };
        let provider = r.var("id");
        let Ok(policy) = self.update_policy(provider, body.auto_test, body.only_free).await else {
            return w.error(500, "cannot save the policy").await;
        };
        w.json(&PolicyState { policy, running: self.auto.is_running(provider) }).await;
    }
}

#[derive(Serialize)]
struct PolicyState {
    policy: ModelPolicy,
    running: bool,
}

/// `time.Since(at) >= age`.
fn older(at: jiff::Timestamp, age: Duration) -> bool {
    jiff::Timestamp::now().duration_since(at).as_secs() >= age.as_secs() as i64
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::httpapi::oauth::tests::{Seen, api, upstream};

    #[test]
    fn a_policy_decides_the_switch_of_a_new_model() {
        for (auto_test, only_free, model, wanted, on) in [
            (false, false, "m", true, true),
            (true, false, "m", true, false),
            (false, true, "m", false, false),
            (false, true, "x:FREE", true, true),
            (true, true, "x-free", true, false),
        ] {
            let p = ModelPolicy { auto_test, only_free, ..Default::default() };
            assert_eq!((p.wanted(model), p.starts_on(model)), (wanted, on), "{auto_test} {only_free} {model}");
        }
        assert_eq!(gojson::marshal_string(&ModelPolicy::default()), r#"{"autoTest":false,"onlyFree":false}"#);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn one_run_at_a_time_and_stop_waits_for_its_end() {
        let state = Arc::new(AutoState::default());
        let run = state.start("p").unwrap();
        assert!(state.start("p").is_none() && state.is_running("p") && state.start("q").is_some());
        let ctx = run.run.ctx.clone();
        let task = tokio::spawn(async move {
            ctx.done().await;
            tokio::task::yield_now().await;
            drop(run);
        });
        state.stop("p").await;
        assert!(!state.is_running("p") && state.start("p").is_some());
        task.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_busy_model_is_off_and_a_manual_test_sets_the_switch() {
        let works = Arc::new(AtomicBool::new(true));
        let good = Arc::clone(&works);
        let url = upstream(move |seen: Seen| {
            let model = gojson::parse(seen.body.as_bytes()).unwrap_or_default()["model"].as_str().unwrap_or("").to_owned();
            std::future::ready(if seen.path.ends_with("/models") {
                (200, r#"{"data":[{"id":"good"},{"id":"busy"},{"id":"down"}]}"#.to_owned())
            } else if model == "good" && good.load(Ordering::Relaxed) {
                (200, r#"{"choices":[{"message":{"content":"OK"}}]}"#.to_owned())
            } else {
                let status = match model.as_str() {
                    "busy" => 429,
                    "down" => 503,
                    _ => 400,
                };
                (status, r#"{"error":{"message":"no"}}"#.to_owned())
            })
        })
        .await;
        let api = api(&[("groq", &url)]).await;
        api.store.run(|db| db.create_connection("groq", "g", "k")).await.unwrap();
        api.update_policy("groq", true, false).await.unwrap();
        while api.auto.is_running("groq") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let rows = api.store.run(|db| db.list_models("groq")).await.unwrap();
        let row = |name: &str| rows.iter().find(|m| m.model == name).unwrap();
        assert!(row("good").active && !row("busy").active && !row("down").active);
        assert!(row("busy").test_msg.starts_with("rate limited, tested again later"), "{}", row("busy").test_msg);
        assert!(row("down").test_msg.starts_with("provider busy, tested again later"), "{}", row("down").test_msg);
        assert_eq!(api.model_policy("groq").await.last_result, "1 of 3 tested work");

        works.store(false, Ordering::Relaxed);
        let mut r = Req::internal(Ctx::default(), "/providers/groq/models/test", r#"{"model":"good"}"#);
        r.vars = vec![("id", "groq".into())];
        let mut w = Writer::memory();
        api.test_model(&mut r, &mut w).await;
        assert_eq!(w.status(), 200);
        let rows = api.store.run(|db| db.list_models("groq")).await.unwrap();
        assert!(!rows.iter().find(|m| m.model == "good").unwrap().active);
    }
}
