//! How the accounts of a provider take turns.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::Api;
use super::http::{Req, Writer};
use intact_core::gojson::{self, Raw, null_is_zero};
use intact_core::object;
use intact_core::util::Mutex;
use intact_store::Connection;

pub const ROUND_ROBIN: &str = "round-robin";
pub const FALLBACK: &str = "fallback";

/// - round-robin: each account serves `sticky` requests in a row, then the next one takes over;
/// - fallback: the first account in `order` serves every request, and the next one only when it fails.
///
/// `order` is the priority of the accounts, first first; accounts it does not name follow in the order they were
/// added.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rotation {
    #[serde(default, deserialize_with = "null_is_zero")]
    pub mode: String,
    #[serde(default, deserialize_with = "null_is_zero")]
    pub sticky: i64,
    #[serde(default)]
    pub order: Option<Vec<String>>,
}

/// The place of a rotation: the index of the account and how many requests it has served in a row.
#[derive(Default, Clone, Copy)]
struct Cursor {
    index: usize,
    used: i64,
}

/// The cursors, per provider ("p:"), or per model for a pool across providers ("m:").
#[derive(Default)]
pub struct Cursors(Mutex<HashMap<String, Cursor>>);

impl Cursors {
    /// The index of the next account, and how many requests it has served.
    pub fn peek(&self, key: &str) -> (usize, i64) {
        self.0.lock().get(key).map_or((0, 0), |c| (c.index, c.used))
    }

    /// The account for this request. The cursor moves on once that account has served `sticky` in a row.
    fn advance(&self, key: String, count: usize, sticky: i64) -> usize {
        let mut all = self.0.lock();
        let cursor = all.entry(key).or_default();
        cursor.index %= count;
        let index = cursor.index;
        cursor.used += 1;
        if cursor.used >= sticky {
            *cursor = Cursor { index: (index + 1) % count, used: 0 };
        }
        index
    }
}

fn key(provider: &str) -> String {
    format!("rotation:{provider}")
}

impl Rotation {
    fn read(stored: &str) -> Self {
        let empty = Self { mode: ROUND_ROBIN.into(), sticky: 1, order: None };
        let mut r = gojson::parse_as(stored.as_bytes()).unwrap_or(empty);
        if r.mode != FALLBACK {
            r.mode = ROUND_ROBIN.into();
        }
        r.sticky = r.sticky.max(1);
        r
    }

    /// Sorts the connections of a provider by the priority.
    pub fn ordered(&self, mut connections: Vec<Connection>) -> Vec<Connection> {
        let order = self.order.as_deref().unwrap_or_default();
        connections.sort_by_key(|c| order.iter().rposition(|id| *id == c.id).unwrap_or(usize::MAX));
        connections
    }
}

/// Lets the normal accounts take turns from the index that `pick` returns, and puts the standby accounts after
/// all of them, so a standby is tried only when every normal account failed.
pub fn with_standby_last(targets: Vec<Connection>, pick: impl FnOnce(usize) -> usize) -> (Vec<Connection>, usize) {
    if targets.iter().all(|c| !c.standby) {
        let start = pick(targets.len());
        return (targets, start);
    }
    let (standby, mut normal): (Vec<_>, Vec<_>) = targets.into_iter().partition(|c| c.standby);
    if !normal.is_empty() {
        let start = pick(normal.len());
        normal.rotate_left(start);
    }
    normal.extend(standby);
    (normal, 0)
}

impl Api {
    pub async fn rotation(&self, provider: &str) -> Rotation {
        let key = key(provider);
        Rotation::read(&self.store.run(move |db| db.get_setting(&key)).await.unwrap_or_default())
    }

    /// Picks the first account that a request tries and advances the rotation. A pool across providers (a bare
    /// model that several providers list) turns on every request, per model. `scope` separates the cursors: ""
    /// is the provider's own, and the callers of a profile advance their own, so the two take turns apart.
    pub async fn start_for(&self, model: &str, targets: Vec<Connection>, scope: &str) -> (Vec<Connection>, usize) {
        let provider = targets[0].provider.clone();
        if targets.iter().any(|c| c.provider != provider) {
            return with_standby_last(targets, |n| self.cursors.advance(format!("m:{model}"), n, 1));
        }
        let rotation = self.rotation(&provider).await;
        let targets = rotation.ordered(targets);
        if rotation.mode == FALLBACK {
            return with_standby_last(targets, |_| 0);
        }
        with_standby_last(targets, |n| self.cursors.advance(format!("p:{provider}{scope}"), n, rotation.sticky))
    }

    /// The rotation of a provider and whose turn it is: {"rotation":{…},"next":"<connection id>","used":n}.
    pub async fn get_rotation(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        w.json(&self.rotation_state(r.var("id")).await).await;
    }

    async fn rotation_state(&self, provider: &str) -> Raw {
        let rotation = self.rotation(provider).await;
        let connections = rotation.ordered(self.active_connections(provider).await);
        if connections.is_empty() {
            return object! {"rotation": rotation};
        }
        if rotation.mode == FALLBACK {
            let (connections, _) = with_standby_last(connections, |_| 0);
            return object! {"rotation": rotation, "next": connections[0].id};
        }
        let (index, used) = self.cursors.peek(&format!("p:{provider}"));
        let (connections, next) = with_standby_last(connections, |n| index % n);
        object! {"rotation": rotation, "next": connections[next].id, "used": used}
    }

    /// Stores {"mode","sticky","order"}; fields left out keep their value.
    pub async fn set_rotation(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        #[derive(Deserialize)]
        struct Change {
            mode: Option<String>,
            sticky: Option<i64>,
            order: Option<Vec<String>>,
        }
        let provider = r.var("id").to_owned();
        let Some(change) = r.read_json::<Change>(1 << 16).await else { return w.error(400, "bad json").await };
        let mut rotation = self.rotation(&provider).await;
        if let Some(mode) = change.mode {
            if mode != ROUND_ROBIN && mode != FALLBACK {
                return w.error(400, "mode is round-robin or fallback").await;
            }
            rotation.mode = mode;
        }
        if let Some(sticky) = change.sticky {
            if !(1..=1000).contains(&sticky) {
                return w.error(400, "sticky is 1 to 1000").await;
            }
            rotation.sticky = sticky;
        }
        if change.order.is_some() {
            rotation.order = change.order;
        }
        let (key, value) = (key(&provider), gojson::marshal_string(&rotation));
        if self.store.run(move |db| db.set_setting(&key, &value)).await.is_err() {
            return w.error(500, "cannot save").await;
        }
        // A new rotation starts from its first account.
        self.cursors.0.lock().remove(&format!("p:{provider}"));
        w.json(&self.rotation_state(&provider).await).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connections(all: &[(&str, bool)]) -> Vec<Connection> {
        all.iter()
            .map(|(id, standby)| Connection {
                id: (*id).into(),
                provider: "p".into(),
                is_active: true,
                standby: *standby,
                ..Default::default()
            })
            .collect()
    }

    fn ids(all: &[Connection]) -> Vec<&str> {
        all.iter().map(|c| c.id.as_str()).collect()
    }

    #[test]
    fn a_stored_rotation_is_read_with_its_limits() {
        for (stored, mode, sticky) in [
            ("", ROUND_ROBIN, 1),
            (r#"{"mode":"x","sticky":0}"#, ROUND_ROBIN, 1),
            (r#"{"mode":"fallback","sticky":3,"order":["b","a"]}"#, FALLBACK, 3),
            ("{", ROUND_ROBIN, 1),
        ] {
            let r = Rotation::read(stored);
            assert_eq!((r.mode.as_str(), r.sticky), (mode, sticky), "{stored}");
        }
        let r = Rotation { mode: ROUND_ROBIN.into(), sticky: 1, order: Some(vec!["c".into(), "a".into()]) };
        assert_eq!(ids(&r.ordered(connections(&[("a", false), ("b", false), ("c", false), ("d", false)]))), ["c", "a", "b", "d"]);
    }

    #[test]
    fn a_standby_comes_after_the_accounts_that_take_turns() {
        let (all, start) = with_standby_last(connections(&[("a", false), ("s", true), ("b", false), ("c", false)]), |n| n - 1);
        assert_eq!((ids(&all), start), (vec!["c", "a", "b", "s"], 0));
        let (all, start) = with_standby_last(connections(&[("a", false), ("b", false)]), |_| 1);
        assert_eq!((ids(&all), start), (vec!["a", "b"], 1));
        assert_eq!(ids(&with_standby_last(connections(&[("s", true), ("t", true)]), |_| unreachable!()).0), ["s", "t"]);
    }

    #[test]
    fn an_account_serves_its_sticky_requests_in_a_row() {
        let cursors = Cursors::default();
        let turns = |n, sticky, count| (0..count).map(|_| cursors.advance("p:x".into(), n, sticky)).collect::<Vec<_>>();
        assert_eq!(turns(3, 2, 7), [0, 0, 1, 1, 2, 2, 0]);
        assert_eq!(turns(1, 1, 2), [0, 0]);
    }
}
