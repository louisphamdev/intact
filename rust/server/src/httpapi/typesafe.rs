//! The test of a TypeSafe model. System One models answer typed questions, not chat, so the test is one call that
//! asks one question of each type about a state whose answers are not in doubt.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;

use super::Api;
use super::ctx::Ctx;
use super::models::ModelTest;
use intact_core::gojson::{self, null_is_zero};
use intact_core::util::{head, quote};

const STATE: &str = "I was charged twice for my subscription this month. Refund the extra charge today, I need that money back urgently.";

/// One typed answer of System One.
#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct TypeSafeAnswer {
    #[serde(rename = "type", deserialize_with = "null_is_zero")]
    pub kind: String,
    pub noul: Option<f64>,
    #[serde(deserialize_with = "null_is_zero")]
    pub choice: String,
    pub score: Option<f64>,
    pub confidence: Option<f64>,
    #[serde(deserialize_with = "null_is_zero")]
    pub probabilities: BTreeMap<String, f64>,
}

/// A short summary of an answer to the test questions, or what is wrong with it.
fn check(raw: &[u8]) -> Result<String, String> {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Answers {
        #[serde(deserialize_with = "null_is_zero")]
        model: String,
        #[serde(deserialize_with = "null_is_zero")]
        answers: BTreeMap<String, Option<TypeSafeAnswer>>,
    }
    let d = gojson::parse_as::<Option<Answers>>(raw).map_err(|_| "answer is not JSON")?.unwrap_or_default();
    let mut problems = Vec::new();
    let mut get = |key: &str, asked: &str, wrong: &dyn Fn(&TypeSafeAnswer) -> Option<String>| {
        let answer = d.answers.get(key).map(|a| a.clone().unwrap_or_default());
        let problem = match &answer {
            None => Some(format!("no answer to {}", quote(key))),
            Some(a) if !a.kind.is_empty() && a.kind != asked => Some(format!("{} answered as {}, asked as {asked}", quote(key), a.kind)),
            Some(a) => wrong(a),
        };
        problems.extend(problem);
        answer.unwrap_or_default()
    };
    let yes_or_no = |name: &'static str, yes: bool| {
        move |a: &TypeSafeAnswer| match a.noul {
            Some(n) if (0.0..=1.0).contains(&n) => {
                ((n >= 0.5) != yes).then(|| format!("{name}: {n:.2}, expected {}", if yes { "yes" } else { "no" }))
            }
            _ => Some(format!("{name}: noul missing or out of 0..1")),
        }
    };
    let urgent = get("urgent", "noul", &yes_or_no("urgent", true));
    let bug = get("bug", "noul", &yes_or_no("bug", false));
    let team = get("team", "choice", &|a| {
        if a.confidence.is_none() || a.probabilities.len() != 3 {
            Some("team: confidence or probabilities missing".into())
        } else {
            (a.choice != "billing").then(|| format!("team: {}, expected billing", quote(&a.choice)))
        }
    });
    let feeling = get("feeling", "score", &|a| match a.score {
        Some(s) if (0.0..=2.0).contains(&s) && a.confidence.is_some() => (s < 0.5).then(|| format!("feeling: {s:.2}, expected upset")),
        _ => Some("feeling: score out of 0..2 or confidence missing".into()),
    });
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    let [urgent, bug, upset] = [urgent.noul, bug.noul, feeling.score].map(Option::unwrap_or_default);
    Ok(format!("{}: urgent {urgent:.2} · bug {bug:.2} · {} · upset {upset:.2}", d.model, team.choice))
}

impl Api {
    /// Sends the System One test through /v1, as a client would.
    pub async fn run_typesafe_test(self: &Arc<Self>, ctx: &Ctx, prov: &str, model: &str) -> ModelTest {
        let questions = json!({
            "urgent": {"type": "noul", "instructions": "Does this message express urgency?"},
            "bug": {"type": "noul", "instructions": "Does this message report a software bug or crash?"},
            "team": {"type": "choice", "instructions": "Which team should handle this", "criteria":
                {"billing": "Payment, charge or refund issues", "technical": "Bugs or integration problems",
                    "sales": "Pricing questions from new customers"}},
            "feeling": {"type": "score", "instructions": "How upset is the customer?", "criteria": ["Calm", "Frustrated", "Very angry"]},
        });
        let body = json!({"model": format!("{prov}/{model}"), "state": STATE, "questions": questions});
        let (status, ms, raw) = self.test_call(ctx, "/v1/systemone", gojson::marshal(&body)).await;
        let checked = if status == 200 { check(&raw) } else { Err(String::from_utf8_lossy(&raw).trim().to_owned()) };
        let ok = checked.is_ok();
        let mut message = checked.unwrap_or_else(|problem| problem);
        message.truncate(head(&message, 300).len());
        ModelTest { ok, status, ms, message, ..ModelTest::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"{"model":"m","answers":{"urgent":{"type":"noul","noul":0.9},"bug":{"noul":0.1},
        "team":{"choice":"billing","confidence":0.8,"probabilities":{"billing":0.9,"technical":0.05,"sales":0.05}},
        "feeling":{"type":"score","score":1.5,"confidence":0.7}}}"#;

    #[test]
    fn an_answer_is_checked_for_its_shape_and_its_sense() {
        assert_eq!(check(GOOD.as_bytes()).unwrap(), "m: urgent 0.90 · bug 0.10 · billing · upset 1.50");
        for (from, to, want) in [
            (r#""noul":0.9"#, r#""noul":0.2"#, "urgent: 0.20, expected yes"),
            (r#""noul":0.1"#, r#""noul":0.5"#, "bug: 0.50, expected no"),
            (r#""noul":0.1"#, r#""noul":2"#, "bug: noul missing or out of 0..1"),
            (r#""choice":"billing""#, r#""choice":"sales""#, r#"team: "sales", expected billing"#),
            (r#""confidence":0.8,"#, "", "team: confidence or probabilities missing"),
            (r#""score":1.5"#, r#""score":0.1"#, "feeling: 0.10, expected upset"),
            (r#""score":1.5"#, r#""score":3"#, "feeling: score out of 0..2 or confidence missing"),
            (r#""type":"noul""#, r#""type":"choice""#, r#""urgent" answered as choice, asked as noul"#),
            (r#""bug""#, r#""other""#, r#"no answer to "bug""#),
            (r#""model":"m""#, r#""model":1"#, "answer is not JSON"),
        ] {
            assert_eq!(check(GOOD.replace(from, to).as_bytes()).unwrap_err(), want);
        }
    }
}
