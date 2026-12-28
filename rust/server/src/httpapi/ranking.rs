//! Model rankings from LMArena's public leaderboard (the lmarena-ai/leaderboard-dataset on Hugging Face,
//! CC-BY-4.0): a rating from people's votes. intact reads three boards once a day, keeps them in the database, and
//! matches the model ids of each provider to the names of the board.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::Api;
use super::ctx::Ctx;
use super::http::{Req, Writer};
use super::profiles::read_object;
use intact_core::gojson::{self, null_is_zero};
use intact_core::log;
use intact_core::net::{Call, MAX_ANSWER};
use intact_core::util::{Mutex, rfc3339};
use intact_store::parse_rfc3339;

/// The boards that are read: key, dataset config and category.
const BOARDS: [(&str, &str, &str); 3] = [("overall", "text", "overall"), ("coding", "text", "coding"), ("webdev", "webdev", "overall")];

const DATASET: &str = "lmarena-ai/leaderboard-dataset";
const REFRESH: Duration = Duration::from_secs(24 * 3600);
const SETTING: &str = "arena-ranking";
const ALIASES: &str = "arena-aliases";

/// The Hugging Face datasets server. INTACT_ARENA_URL points it at a mirror of the same /rows API.
static ARENA_URL: LazyLock<String> = LazyLock::new(|| match std::env::var("INTACT_ARENA_URL") {
    Ok(url) if !url.is_empty() => url.trim_end_matches('/').to_owned(),
    _ => "https://datasets-server.huggingface.co".to_owned(),
});

/// The place of a model on one board.
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ArenaScore {
    #[serde(deserialize_with = "null_is_zero")]
    pub rating: f64,
    #[serde(deserialize_with = "null_is_zero")]
    pub lower: f64,
    #[serde(deserialize_with = "null_is_zero")]
    pub upper: f64,
    #[serde(deserialize_with = "null_is_zero")]
    pub votes: i64,
    #[serde(deserialize_with = "null_is_zero")]
    pub rank: i64,
    /// S, A, B, C or D by the gap to the top rating of the board.
    #[serde(deserialize_with = "null_is_zero")]
    pub tier: String,
}

/// One entry of the leaderboard across the boards.
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ArenaModel {
    #[serde(deserialize_with = "null_is_zero")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub org: String,
    #[serde(deserialize_with = "null_is_zero")]
    pub scores: BTreeMap<String, ArenaScore>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ArenaData {
    #[serde(deserialize_with = "null_is_zero")]
    fetched_at: String,
    #[serde(deserialize_with = "null_is_zero")]
    published: String,
    #[serde(deserialize_with = "null_is_zero")]
    models: Vec<ArenaModel>,
}

/// The entry that a model of a provider maps to.
#[derive(Clone, Debug, Serialize)]
pub struct ArenaMatch {
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub org: String,
    pub scores: BTreeMap<String, ArenaScore>,
    /// exact (the same normalised name), variant (the name plus an effort such as -high; the one with the most
    /// votes), alias (set by hand).
    pub how: &'static str,
}

fn matched(model: &ArenaModel, how: &'static str) -> ArenaMatch {
    ArenaMatch { name: model.name.clone(), org: model.org.clone(), scores: model.scores.clone(), how }
}

#[derive(Default, Serialize)]
struct NoMatch {
    name: &'static str,
    scores: Option<()>,
    how: &'static str,
}

/// What the boards are, without their models. The fields are in the order of their names, as Go writes a map.
#[derive(Serialize)]
pub struct ArenaMeta {
    #[serde(rename = "fetchedAt")]
    fetched_at: String,
    models: usize,
    published: String,
    source: &'static str,
    top: BTreeMap<String, serde_json::Value>,
}

#[derive(Default)]
struct Boards {
    data: ArenaData,
    /// Normalised name → models.
    index: HashMap<String, Vec<usize>>,
    /// Each board name without its vendor prefix or its note in parentheses. A match through it is a variant.
    loose: HashMap<String, Vec<usize>>,
    /// Every token of every board name. A token of a provider id that no board name uses is a tag (-free), not a
    /// model.
    vocab: HashSet<String>,
}

#[derive(Default)]
pub struct ArenaState {
    boards: Mutex<Boards>,
    busy: Mutex<bool>,
}

/// A rating graded by its gap to the best of the board: 100 points is about a 64% chance to win a vote.
fn tier(gap: f64) -> &'static str {
    match gap {
        g if g <= 25.0 => "S",
        g if g <= 70.0 => "A",
        g if g <= 130.0 => "B",
        g if g <= 250.0 => "C",
        _ => "D",
    }
}

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("a constant")
}

static DATE_SUFFIX: LazyLock<Regex> = LazyLock::new(|| pattern("-([0-9]{8}|[0-9]{4}-[0-9]{2}-[0-9]{2}|[0-9]{4})$"));
static DATE_INSIDE: LazyLock<Regex> = LazyLock::new(|| pattern("-([0-9]{8}|[0-9]{4}-[0-9]{2}-[0-9]{2})-"));
static PAREN_NOTE: LazyLock<Regex> = LazyLock::new(|| pattern(r"[\t\n\f\r ]*\([^)]*\)"));
static DASHES: LazyLock<Regex> = LazyLock::new(|| pattern("-+"));

/// Suffixes that name a build or a packaging of a model, not another model.
const BUILD_SUFFIXES: [&str; 14] =
    ["-latest", "-preview", "-exp", "-fp8-fast", "-fp8", "-fast", "-awq", "-int4", "-instruct", "-it", "-hf", "-versatile", "-001", "-002"];

/// Effort and mode words that a board lists a model under, or a thinking budget such as 32k.
fn mode_token(token: &str) -> bool {
    const WORDS: [&str; 13] =
        ["max", "xhigh", "high", "medium", "low", "minimal", "thinking", "reasoning", "nothink", "non", "instant", "chat", "tiered"];
    let budget = token.strip_suffix('k').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    WORDS.contains(&token) || budget
}

fn has_digit(token: &str) -> bool {
    token.bytes().any(|b| b.is_ascii_digit())
}

/// A model id as a comparable name: no vendor path, no ":free" tag, dots and underscores as dashes, no date or
/// build suffix.
fn norm(id: &str) -> String {
    let lower = id.trim().to_lowercase();
    let mut s = lower.split(':').next().unwrap_or("");
    s = s.rsplit('/').next().unwrap_or("");
    let s = s.replace(['_', '.', ' ', '(', ')'], "-");
    let s = DASHES.replace_all(&s, "-");
    let s = DATE_SUFFIX.replace_all(s.trim_matches('-'), "");
    let s = DATE_INSIDE.replace_all(&s, "-");
    let mut s: &str = &s;
    let mut changed = true;
    while changed {
        changed = false;
        for suffix in BUILD_SUFFIXES {
            if let Some(cut) = s.strip_suffix(suffix).filter(|cut| !cut.is_empty()) {
                (s, changed) = (cut, true);
            }
        }
    }
    s.to_owned()
}

fn votes(model: &ArenaModel) -> i64 {
    model.scores.values().map(|s| s.votes).fold(0, i64::max)
}

impl Boards {
    fn new(data: ArenaData) -> Self {
        let mut boards = Self::default();
        for (i, m) in data.models.iter().enumerate() {
            let name = norm(&m.name);
            boards.index.entry(name.clone()).or_default().push(i);
            boards.vocab.extend(name.split('-').map(str::to_owned));
            let org = norm(&m.org) + "-";
            for key in [name.clone(), norm(&PAREN_NOTE.replace_all(&m.name, ""))] {
                for k in [key.as_str(), key.strip_prefix(&org).unwrap_or(&key)] {
                    if k != name && !k.is_empty() {
                        let all = boards.loose.entry(k.to_owned()).or_default();
                        if !all.contains(&i) {
                            all.push(i);
                        }
                    }
                }
            }
        }
        boards.data = data;
        boards
    }

    /// The entry of a model id: the same normalised name, else that name with mode words after it (the most voted
    /// one). Failing both, trailing tokens are dropped one at a time while each is a mode word or a word of 3+
    /// letters that no board name uses. A digit, a word that the board knows (mini) or a letter stops the search.
    fn find(&self, id: &str) -> Option<ArenaMatch> {
        let name = norm(id);
        let tokens: Vec<&str> = name.split('-').collect();
        for k in (1..=tokens.len()).rev() {
            if let Some(&token) = tokens.get(k)
                && !mode_token(token)
                && (self.vocab.contains(token) || token.len() < 3 || has_digit(token))
            {
                break;
            }
            if let Some(mut found) = self.find_name(&tokens[..k].join("-")) {
                if k < tokens.len() {
                    found.how = "variant";
                }
                return Some(found);
            }
        }
        None
    }

    /// The entry of a normalised name: exact, through a looser board name, with mode words after it, or with sizes
    /// after it when only one entry has them.
    fn find_name(&self, name: &str) -> Option<ArenaMatch> {
        let models = &self.data.models;
        let best = |all: &[usize]| all.iter().copied().reduce(|best, i| if votes(&models[i]) > votes(&models[best]) { i } else { best });
        if let Some(i) = self.index.get(name).and_then(|all| best(all)) {
            return Some(matched(&models[i], "exact"));
        }
        if let Some(i) = self.loose.get(name).and_then(|all| best(all)) {
            return Some(matched(&models[i], "variant"));
        }
        let (mut close, mut sized) = (Vec::new(), Vec::new());
        for (key, all) in self.index.iter().chain(&self.loose) {
            let Some(rest) = key.strip_prefix(name).and_then(|rest| rest.strip_prefix('-')) else { continue };
            if rest.split('-').all(mode_token) {
                close.extend_from_slice(all);
            } else if rest.split('-').all(|t| mode_token(t) || has_digit(t)) {
                // Never a word such as mini, which names another model.
                sized.extend_from_slice(all);
            }
        }
        close.sort_unstable();
        if let Some(i) = best(&close) {
            return Some(matched(&models[i], "variant"));
        }
        sized.sort_unstable();
        sized.dedup();
        match sized[..] {
            [one] => Some(matched(&models[one], "variant")),
            _ => None,
        }
    }

    fn by_name(&self, name: &str) -> Option<&ArenaModel> {
        self.data.models.iter().find(|m| m.name == name)
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SourceRow {
    #[serde(deserialize_with = "null_is_zero")]
    model_name: String,
    #[serde(deserialize_with = "null_is_zero")]
    organization: String,
    #[serde(deserialize_with = "null_is_zero")]
    rating: f64,
    #[serde(deserialize_with = "null_is_zero")]
    rating_lower: f64,
    #[serde(deserialize_with = "null_is_zero")]
    rating_upper: f64,
    #[serde(deserialize_with = "null_is_zero")]
    vote_count: f64,
    #[serde(deserialize_with = "null_is_zero")]
    rank: f64,
    #[serde(deserialize_with = "null_is_zero")]
    leaderboard_publish_date: String,
    #[serde(deserialize_with = "null_is_zero")]
    category: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SourceEntry {
    #[serde(deserialize_with = "null_is_zero")]
    row: SourceRow,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SourcePage {
    #[serde(deserialize_with = "null_is_zero")]
    rows: Vec<SourceEntry>,
    #[serde(deserialize_with = "null_is_zero")]
    num_rows_total: i64,
}

async fn get_page(ctx: &Ctx, url: &str) -> Result<SourcePage, String> {
    let call = Call::get(url).attempts(1);
    ctx.run(async {
        let mut answer = call.send().await?;
        if answer.status != 200 {
            return Err(format!("HTTP {}", answer.status));
        }
        let body = answer.read(MAX_ANSWER).await?;
        Ok(gojson::parse_first::<Option<SourcePage>>(&body)?.unwrap_or_default())
    })
    .await
}

fn round1(f: f64) -> f64 {
    ((f * 10.0 + 0.5) as i64) as f64 / 10.0
}

/// Puts the rows of the boards together, one entry for each model name.
fn combine(mut rows: BTreeMap<(&str, &str), Vec<SourceRow>>) -> Result<ArenaData, String> {
    let mut models: Vec<ArenaModel> = Vec::new();
    let mut at = HashMap::new();
    let mut published = String::new();
    for (key, config, category) in BOARDS {
        let board = rows.remove(&(config, category)).unwrap_or_default();
        if board.is_empty() {
            return Err(format!("{config}/{category}: empty board"));
        }
        let mut top = 0.0;
        for r in &board {
            if r.rating > top {
                top = r.rating;
            }
            if r.leaderboard_publish_date > published {
                published.clone_from(&r.leaderboard_publish_date);
            }
        }
        for r in board {
            let i = *at.entry(r.model_name.clone()).or_insert_with(|| {
                models.push(ArenaModel { name: r.model_name, org: r.organization, scores: BTreeMap::new() });
                models.len() - 1
            });
            let score = ArenaScore {
                rating: round1(r.rating),
                lower: round1(r.rating_lower),
                upper: round1(r.rating_upper),
                votes: r.vote_count as i64,
                rank: r.rank as i64,
                tier: tier(top - r.rating).into(),
            };
            models[i].scores.insert(key.into(), score);
        }
    }
    Ok(ArenaData { fetched_at: rfc3339(jiff::Timestamp::now()), published, models })
}

/// Reads the boards from the datasets server, a page of 100 rows at a time.
async fn fetch(ctx: &Ctx) -> Result<ArenaData, String> {
    let mut all = BTreeMap::new();
    for config in ["text", "webdev"] {
        // The rows come grouped by category, overall first, so reading stops once every wanted category was seen
        // and a page holds none of them. /rows is cached by the server; its /filter is slow and fails often.
        let mut want: BTreeMap<&str, Vec<SourceRow>> = BOARDS.iter().filter(|b| b.1 == config).map(|b| (b.2, Vec::new())).collect();
        for offset in (0..20000i64).step_by(100) {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("config", config)
                .append_pair("dataset", DATASET)
                .append_pair("length", "100")
                .append_pair("offset", &offset.to_string())
                .append_pair("split", "latest")
                .finish();
            let url = format!("{}/rows?{query}", *ARENA_URL);
            let mut page = Err(String::new());
            for _ in 0..3 {
                page = get_page(ctx, &url).await;
                if page.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let page = page.map_err(|err| format!("{config} rows {offset}: {err}"))?;
            let mut hit = false;
            for entry in page.rows {
                if let Some(rows) = want.get_mut(entry.row.category.as_str()) {
                    rows.push(entry.row);
                    hit = true;
                }
            }
            if (want.values().all(|rows| !rows.is_empty()) && !hit) || offset + 100 >= page.num_rows_total {
                break;
            }
        }
        all.extend(want.into_iter().map(|(category, rows)| ((config, category), rows)));
    }
    combine(all)
}

/// Frees the refresh when its caller ends, however it ends.
struct Busy<'a>(&'a Mutex<bool>);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        *self.0.lock() = false;
    }
}

impl Api {
    /// The names that the operator mapped by hand, "provider/model" → board name; "-" means no entry.
    async fn arena_aliases(&self) -> BTreeMap<String, String> {
        let stored = self.store.run(|db| db.get_setting(ALIASES)).await.unwrap_or_default();
        gojson::parse_as(stored.as_bytes()).unwrap_or_default()
    }

    /// The leaderboard entry of each model of a provider that has one.
    pub async fn arena_for(&self, provider: &str, models: &[String]) -> BTreeMap<String, ArenaMatch> {
        let aliases = self.arena_aliases().await;
        let boards = self.arena.boards.lock();
        let found = |model: &String| match aliases.get(&format!("{provider}/{model}")) {
            Some(alias) if alias == "-" => None,
            Some(alias) => boards.by_name(alias).map(|m| matched(m, "alias")),
            None => boards.find(model),
        };
        models.iter().filter_map(|m| Some((m.clone(), found(m)?))).collect()
    }

    pub fn arena_meta(&self) -> ArenaMeta {
        let boards = self.arena.boards.lock();
        let mut top = BTreeMap::<&String, f64>::new();
        for (board, score) in boards.data.models.iter().flat_map(|m| &m.scores) {
            if score.rating > top.get(board).copied().unwrap_or(0.0) {
                top.insert(board, score.rating);
            }
        }
        ArenaMeta {
            fetched_at: boards.data.fetched_at.clone(),
            models: boards.data.models.len(),
            published: boards.data.published.clone(),
            source: "LMArena (lmarena-ai/leaderboard-dataset, CC-BY-4.0)",
            top: top.into_iter().map(|(board, rating)| (board.clone(), gojson::float(rating))).collect(),
        }
    }

    /// Reads the boards again and stores them; one refresh at a time.
    async fn refresh_arena(&self, ctx: &Ctx) -> Result<(), String> {
        if std::mem::replace(&mut *self.arena.busy.lock(), true) {
            return Err("a refresh is running".into());
        }
        let _busy = Busy(&self.arena.busy);
        let data = fetch(ctx).await?;
        let stored = gojson::marshal_string(&data);
        self.store.run(move |db| db.set_setting(SETTING, &stored)).await.map_err(|e| e.message)?;
        let boards = Boards::new(data);
        *self.arena.boards.lock() = boards;
        Ok(())
    }

    /// Reads the stored boards at start.
    pub async fn load_arena(&self) {
        let stored = self.store.run(|db| db.get_setting(SETTING)).await.unwrap_or_default();
        if let Ok(data) = gojson::parse_as::<ArenaData>(stored.as_bytes()) {
            let boards = Boards::new(data);
            *self.arena.boards.lock() = boards;
        }
    }

    fn arena_stale(&self) -> bool {
        let at = parse_rfc3339(&self.arena.boards.lock().data.fetched_at);
        at.is_none_or(|at| jiff::Timestamp::now().duration_since(at).as_secs() >= REFRESH.as_secs() as i64)
    }

    /// Keeps the boards at most a day old.
    pub async fn arena_loop(self: Arc<Self>) {
        tokio::time::sleep(Duration::from_secs(120)).await;
        loop {
            if self.arena_stale()
                && let Err(err) = self.refresh_arena(&Ctx::default().within(Duration::from_secs(180))).await
            {
                log!("rankings: {err}");
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    }

    /// The boards; ?q= filters the names.
    pub async fn rankings(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        /// The meta with the list, in the order of the names.
        #[derive(Serialize)]
        struct Out {
            #[serde(rename = "fetchedAt")]
            fetched_at: String,
            list: Vec<ArenaModel>,
            models: usize,
            published: String,
            source: &'static str,
            top: BTreeMap<String, serde_json::Value>,
        }
        let q = r.query_value("q").to_lowercase();
        let named = |m: &&ArenaModel| q.is_empty() || m.name.to_lowercase().contains(&q);
        let list = self.arena.boards.lock().data.models.iter().filter(named).cloned().collect();
        let ArenaMeta { fetched_at, models, published, source, top } = self.arena_meta();
        w.json(&Out { fetched_at, list, models, published, source, top }).await;
    }

    /// Reads the boards now.
    pub async fn refresh_rankings(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        match self.refresh_arena(&r.ctx.clone().within(Duration::from_secs(120))).await {
            Ok(()) => w.json(&self.arena_meta()).await,
            Err(err) => w.error(502, &format!("cannot read the leaderboard: {err}")).await,
        }
    }

    /// Maps a model by hand: {"provider","model","name"}. Name "" returns to the automatic match, "-" marks the
    /// model as not on the board.
    pub async fn set_arena_alias(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Alias {
            #[serde(deserialize_with = "null_is_zero")]
            provider: String,
            #[serde(deserialize_with = "null_is_zero")]
            model: String,
            #[serde(deserialize_with = "null_is_zero")]
            name: String,
        }
        #[derive(Serialize)]
        struct Out<T> {
            #[serde(rename = "match")]
            found: T,
        }
        let b = read_object::<Alias>(r, 1 << 16).await.filter(|b| !b.provider.is_empty() && !b.model.is_empty());
        let Some(b) = b else { return w.error(400, "provider and model are required").await };
        if !b.name.is_empty() && b.name != "-" && self.arena.boards.lock().by_name(&b.name).is_none() {
            return w.error(400, &format!("no leaderboard entry is named {}", b.name)).await;
        }
        let mut aliases = self.arena_aliases().await;
        let key = format!("{}/{}", b.provider, b.model);
        if b.name.is_empty() {
            aliases.remove(&key);
        } else {
            aliases.insert(key, b.name);
        }
        let stored = gojson::marshal_string(&aliases);
        if self.store.run(move |db| db.set_setting(ALIASES, &stored)).await.is_err() {
            return w.error(500, "cannot save").await;
        }
        match self.arena_for(&b.provider, std::slice::from_ref(&b.model)).await.remove(&b.model) {
            Some(found) => w.json(&Out { found }).await,
            // Go answers a zero entry for a model without a match.
            None => w.json(&Out { found: NoMatch::default() }).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_normalised() {
        for (id, want) in [
            ("openai/gpt-oss-120b:free", "gpt-oss-120b"),
            ("@cf/openai/gpt-oss-120b", "gpt-oss-120b"),
            ("claude-opus-4.6", "claude-opus-4-6"),
            ("claude-haiku-4-5-20251001", "claude-haiku-4-5"),
            ("@cf/meta/llama-3.1-8b-instruct-fp8", "llama-3-1-8b"),
            ("llama-3.1-8b-instruct", "llama-3-1-8b"),
            ("meta-llama/llama-3.3-70b-versatile", "llama-3-3-70b"),
            ("gpt-4o-2024-11-20", "gpt-4o"),
            ("qwen/qwen3.8-max-0902", "qwen3-8-max"),
            ("-latest", "latest"),
        ] {
            assert_eq!(norm(id), want, "{id}");
        }
        assert_eq!([0.0, 25.0, 26.0, 130.0, 250.0, 251.0].map(tier), ["S", "S", "A", "B", "C", "D"]);
    }

    fn boards(names: &[(&str, &str)]) -> Boards {
        let score = ("overall".to_owned(), ArenaScore { votes: 100, ..Default::default() });
        let model = |(name, org): &(&str, &str)| ArenaModel { name: (*name).into(), org: (*org).into(), scores: [score.clone()].into() };
        Boards::new(ArenaData { models: names.iter().map(model).collect(), ..Default::default() })
    }

    fn check(boards: &Boards, cases: &[(&str, &str)]) {
        for (id, want) in cases {
            assert_eq!(boards.find(id).map_or_else(String::new, |m| m.name), *want, "{id}");
        }
    }

    #[test]
    fn a_match_drops_tags_but_not_what_names_another_model() {
        let names = [
            "mimo-v2.6-flash",
            "mimo-v2.6-pro",
            "muse-spark-1.3-max",
            "muse-spark-1.2 (xHigh)",
            "deepseek-v4-flash",
            "claude-opus-4-6",
            "claude-opus-4-6-high",
            "kimi-k2.5-thinking",
            "gemini-3-flash (thinking-minimal)",
            "claude-opus-4-5-20251101",
            "claude-opus-4-5-20251101-high-32k",
            "gpt-5",
            "o4-mini",
            "gpt-oss-120b",
            "gpt-4-0613",
            "gpt-4o",
        ];
        check(
            &boards(&names.map(|n| (n, ""))),
            &[
                ("mimo-v2.6-flash-free", "mimo-v2.6-flash"),
                ("muse-spark-1.3-contributor-free", "muse-spark-1.3-max"),
                ("muse-spark-1.2-contributor-free", "muse-spark-1.2 (xHigh)"),
                ("deepseek-v4-flash-free", "deepseek-v4-flash"),
                ("claude-opus-4-6-thinking", "claude-opus-4-6"),
                ("claude-opus-4.5-thinking", "claude-opus-4-5-20251101"),
                ("kimi-k2.5-thinking", "kimi-k2.5-thinking"),
                ("gemini-3-flash-thinking", "gemini-3-flash (thinking-minimal)"),
                ("gpt-5-mini", ""),
                ("gpt-oss-20b", ""),
                ("gpt-4-o-preview", ""),
                ("space-bunny-free", ""),
            ],
        );
    }

    #[test]
    fn a_match_reads_the_longer_names_of_the_board() {
        let names = [
            ("nvidia-nemotron-3-ultra-550b-a55b-nvfp4", "nvidia"),
            ("nvidia-nemotron-3-super-120b-a12b", "nvidia"),
            ("gpt-5.3-codex (codex-harness)", "openai"),
            ("o4-mini", "openai"),
            ("llama-3.1-8b-instruct", "meta"),
            ("llama-3.1-70b-instruct", "meta"),
        ];
        check(
            &boards(&names),
            &[
                ("nemotron-3-ultra-free", "nvidia-nemotron-3-ultra-550b-a55b-nvfp4"),
                ("gpt-5.3-codex", "gpt-5.3-codex (codex-harness)"),
                ("o4", ""),
                ("llama-3.1", ""),
            ],
        );
    }

    #[test]
    fn the_boards_join_by_name() {
        let row = |name: &str, rating: f64| SourceRow {
            model_name: name.into(),
            rating,
            rank: 1.0,
            vote_count: 9.7,
            leaderboard_publish_date: "2026-09-13".into(),
            ..Default::default()
        };
        let rows = |top: f64| {
            BTreeMap::from([
                (("text", "overall"), vec![row("a", top), row("b", 1380.04)]),
                (("text", "coding"), vec![row("b", 1400.25)]),
                (("webdev", "overall"), vec![row("a", 1600.0)]),
            ])
        };
        let data = combine(rows(1505.0)).unwrap();
        let [a, b] = &data.models[..] else { panic!("two models") };
        assert_eq!((a.name.as_str(), a.scores.keys().collect::<Vec<_>>()), ("a", vec![&"overall".to_owned(), &"webdev".to_owned()]));
        let overall = &b.scores["overall"];
        assert_eq!((overall.rating, overall.tier.as_str(), overall.votes, b.scores["coding"].rating), (1380.0, "B", 9, 1400.3));
        assert_eq!(data.published, "2026-09-13");
        let mut empty = rows(1.0);
        empty.remove(&("text", "coding"));
        assert_eq!(combine(empty).err().unwrap(), "text/coding: empty board");
    }
}
