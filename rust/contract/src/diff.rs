use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::num::IntErrorKind;

use serde::Serialize;

use crate::reduce::{Leaf, ShapeRecord};

/// A field of the input that the output does not have.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub len: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hash: String,
    #[serde(rename = "enum", skip_serializing_if = "String::is_empty")]
    pub enum_value: String,
    pub model: String,
    pub client_format: String,
    pub direction: String,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// The path of the input that an output path stands for.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Mapping {
    pub in_path: String,
    pub out_path: String,
}

/// Fields that change with each request.
const STATIC_NOISE: [&str; 5] = ["id", "created", "system_fingerprint", "date", "x-request-id"];
const MAX_CANDIDATES: usize = 200;
const MAX_UNMATCHED: usize = 20;

/// Compares two shapes, one field to one field. In the direction "request" the input is what the tool sent and the
/// output is what intact received; in "response" the input is the answer of the upstream and the output is what the
/// tool received.
///
/// Each rule runs over all the input before the next one, from the strictest: the same path, an approved mapping,
/// the same hash (8 bytes or more), the same path under one renamed segment, the same enum anywhere. The last one
/// must not take the counterpart of a field that a stricter rule matches.
///
/// Returns the unmatched input, at most 200 fields, and up to 20 unmatched output paths, the options for a rename.
/// An empty container and a null carry no value, and a field where the output was cut proves nothing.
pub fn diff(
    input: &ShapeRecord,
    output: &ShapeRecord,
    mappings: &[Mapping],
    noise: &[String],
    model: &str,
    client_format: &str,
    direction: &str,
) -> (Vec<Candidate>, Vec<String>) {
    let (cut, outs): (Vec<&Leaf>, Vec<&Leaf>) = output.records.iter().flat_map(|r| &r.leaves).partition(|leaf| leaf.kind == "cut");
    let cut: Vec<_> = cut.into_iter().map(|leaf| leaf.path.strip_suffix("{cut}").unwrap_or(&leaf.path)).collect();
    let cut: Vec<_> = cut.into_iter().map(|path| segments(path.strip_suffix('.').unwrap_or(path))).collect();
    let mappings: HashMap<&str, &str> = mappings.iter().map(|m| (&*m.in_path, &*m.out_path)).collect();
    let noise: HashSet<String> = STATIC_NOISE.into_iter().chain(noise.iter().map(String::as_str)).map(str::to_lowercase).collect();
    let is_noise = |leaf: &Leaf| {
        let name = leaf.path.rsplit('.').next().unwrap_or_default();
        noise.contains(&name.strip_suffix("[]").unwrap_or(name).to_lowercase())
    };
    let ins: Vec<&Leaf> =
        input.records.iter().flat_map(|r| &r.leaves).filter(|leaf| !matches!(&*leaf.kind, "cut" | "invalid") && !is_noise(leaf)).collect();

    let mut matched = Matched { ins: vec![false; ins.len()], outs: vec![false; outs.len()] };
    let in_segments: Vec<_> = ins.iter().map(|leaf| segments(&leaf.path)).collect();
    let out_segments: Vec<_> = outs.iter().map(|leaf| segments(&leaf.path)).collect();
    matched.pass(|i, j| outs[j].path == ins[i].path && same_value(ins[i], outs[j]));
    matched.pass(|i, j| mappings.get(&*ins[i].path) == Some(&&*outs[j].path) && same_value(ins[i], outs[j]));
    matched.pass(|i, j| ins[i].len >= 8 && !ins[i].hash.is_empty() && outs[j].len >= 8 && outs[j].hash == ins[i].hash);
    matched.pass(|i, j| ins[i].kind == outs[j].kind && same_value(ins[i], outs[j]) && renamed_segment(&in_segments[i], &out_segments[j]));
    matched.pass(|i, j| !ins[i].enum_value.is_empty() && outs[j].enum_value == ins[i].enum_value);

    let lost = ins
        .iter()
        .zip(&matched.ins)
        .filter(|(leaf, found)| !**found && !matches!(&*leaf.kind, "array" | "object" | "null") && !cut_at(&segments(&leaf.path), &cut));
    let candidate = |leaf: &Leaf| Candidate {
        path: leaf.path.clone(),
        kind: leaf.kind.clone(),
        len: leaf.len,
        hash: leaf.hash.clone(),
        enum_value: leaf.enum_value.clone(),
        model: model.to_owned(),
        client_format: client_format.to_owned(),
        direction: direction.to_owned(),
    };
    let unmatched = outs.iter().zip(&matched.outs).filter(|(leaf, found)| !**found && !leaf.path.is_empty() && leaf.kind != "invalid");
    (
        lost.take(MAX_CANDIDATES).map(|(leaf, _)| candidate(leaf)).collect(),
        unmatched.take(MAX_UNMATCHED).map(|(leaf, _)| leaf.path.clone()).collect(),
    )
}

struct Matched {
    ins: Vec<bool>,
    outs: Vec<bool>,
}

impl Matched {
    fn pass(&mut self, fits: impl Fn(usize, usize) -> bool) {
        for i in 0..self.ins.len() {
            if !self.ins[i]
                && let Some(j) = (0..self.outs.len()).find(|j| !self.outs[*j] && fits(i, *j))
            {
                self.ins[i] = true;
                self.outs[j] = true;
            }
        }
    }
}

/// A null of the output never stands for a value, and an enum must have its value.
fn same_value(a: &Leaf, b: &Leaf) -> bool {
    (b.kind != "null" || a.kind == "null") && a.enum_value == b.enum_value
}

fn segments(path: &str) -> Vec<&str> {
    path.split('.').collect()
}

/// Whether two paths name the same field under one renamed segment: the same start, the same end, one segment of
/// the input between them, and one or two of the output in its place ("tools[].input_schema.x" and
/// "tools[].function.parameters.x"). A top-level rename ("thinking.budget", "reasoning.budget") shares too little.
fn renamed_segment(a: &[&str], b: &[&str]) -> bool {
    let start = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let (a, b) = (&a[start..], &b[start..]);
    let end = a.iter().rev().zip(b.iter().rev()).take_while(|(a, b)| a == b).count();
    end >= 1 && (start >= 1 || end >= 2) && a.len() - end == 1 && (1..=2).contains(&(b.len() - end))
}

/// Whether the output was cut at this field or at a parent of it, under the same path or one renamed segment.
fn cut_at(path: &[&str], cut: &[Vec<&str>]) -> bool {
    // Cut at the root: the whole record was over its limit.
    cut.iter().any(|cut| cut[..] == [""] || (1..=path.len()).any(|n| path[..n] == cut[..] || renamed_segment(&path[..n], cut)))
}

/// Compares two versions of the switcher by number, and then by the time after the "+".
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let parts = |v: &str| {
        let (numbers, time) = v.split_once('+').unwrap_or((v, ""));
        (numbers.split('.').map(number).collect::<Vec<_>>(), time.to_owned())
    };
    let ((mut a, a_time), (mut b, b_time)) = (parts(a), parts(b));
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a.cmp(&b).then_with(|| a_time.cmp(&b_time))
}

/// `n, _ = strconv.Atoi(text)`.
fn number(text: &str) -> i64 {
    text.parse().unwrap_or_else(|err: std::num::ParseIntError| match err.kind() {
        IntErrorKind::PosOverflow => i64::MAX,
        IntErrorKind::NegOverflow => i64::MIN,
        _ => 0,
    })
}
