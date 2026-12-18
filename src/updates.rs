//! Match plugin folders to catalog entries and compare versions.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use crate::card::{Card, Scanned};
use crate::catalog::{Fx, Package};

static DOTTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+(?:\.\d+)+").unwrap());
static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+(?:\.\d+)*").unwrap());
static LABEL_SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+[—–-]\s+").unwrap());
static FOLDER_SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\s+-\s+VST\s+-\s+").unwrap());

fn norm(s: &str) -> String {
    s.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase()
}

/// "v1.4.0", "1.4.0.0" and "Adept-v1.4.0" all give [1, 4].
pub fn parse_version(s: &str) -> Option<Vec<u64>> {
    let mut parts: Vec<u64> = NUMBER.find(s)?.as_str().split('.').map(|p| p.parse().unwrap_or(u64::MAX)).collect();
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

/// `None` when either side has no version.
pub fn compare(a: Option<&str>, b: Option<&str>) -> Option<Ordering> {
    Some(parse_version(a?)?.cmp(&parse_version(b?)?))
}

/// Drop versions from a file name, so names can be compared between releases.
pub fn without_version(s: &str) -> String {
    DOTTED.replace_all(s, "").into_owned()
}

/// A name a plugin folder from an entry could carry.
#[derive(Clone, Debug)]
pub struct Candidate {
    name: String,
    pub package: Option<Package>,
}

/// Packs with one ZIP per effect ("Adept — MPC ZIP") add one name per effect.
pub fn candidates(fx: &Fx) -> Vec<Candidate> {
    let zips = fx.zips();
    let single = if zips.len() == 1 { Some(zips[0].clone()) } else { None };
    let mut out = vec![Candidate { name: fx.name.clone(), package: single }];
    if zips.len() > 1 {
        out.extend(zips.iter().map(|d| Candidate {
            name: LABEL_SPLIT.split(&d.label).next().unwrap_or_default().to_owned(),
            package: Some((*d).clone()),
        }));
    }
    out
}

/// The newest version on offer: from the ZIP name, else the release tag.
pub fn latest_for(fx: &Fx, candidate: &Candidate) -> Option<String> {
    let find = |s: &str| DOTTED.find(s).map(|m| m.as_str().to_owned());
    candidate
        .package
        .as_ref()
        .and_then(|p| find(p.url.rsplit('/').next().unwrap_or_default()))
        .or_else(|| find(fx.tag.as_deref()?))
}

pub fn match_candidate<'a>(candidate: &Candidate, scanned: &[&'a Scanned]) -> Option<&'a Scanned> {
    let want = norm(&candidate.name);
    if want.len() < 3 {
        return None;
    }
    let exact = scanned.iter().find(|s| {
        let tail = FOLDER_SPLIT.split(&s.folder).last().unwrap_or_default();
        norm(&s.name) == want || norm(tail) == want
    });
    exact.or_else(|| scanned.iter().find(|s| want.len() >= 5 && norm(&s.folder).ends_with(&want))).copied()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CheckState {
    Update,
    Unknown,
    Current,
    Unlisted,
}

/// One plugin folder, checked against the catalog.
#[derive(Clone, Debug)]
pub struct Check {
    pub folder: String,
    pub name: String,
    pub installed: Option<String>,
    pub latest: Option<String>,
    /// Index of the catalog entry.
    pub entry: Option<usize>,
    pub state: CheckState,
}

pub fn check(all: &[Fx], card: &Card, scanned: &[Scanned]) -> Vec<Check> {
    let mut owner: HashMap<&str, usize> = HashMap::new();
    for (i, fx) in all.iter().enumerate() {
        for folder in card.installed.get(&fx.id).into_iter().flat_map(|r| &r.folders) {
            owner.insert(folder, i);
        }
    }
    let recorded = card.owned();
    let mut guessed: HashMap<&str, (usize, Candidate)> = HashMap::new();
    for (i, fx) in all.iter().enumerate().filter(|(_, fx)| !card.installed.contains_key(&fx.id)) {
        for candidate in candidates(fx) {
            let free: Vec<&Scanned> = scanned
                .iter()
                .filter(|s| !recorded.contains(s.folder.as_str()) && !guessed.contains_key(s.folder.as_str()))
                .collect();
            if let Some(hit) = match_candidate(&candidate, &free) {
                guessed.insert(&hit.folder, (i, candidate));
            }
        }
    }
    let mut out: Vec<Check> = scanned
        .iter()
        .map(|s| {
            let mut row = Check {
                folder: s.folder.clone(),
                name: s.name.clone(),
                installed: s.version.clone(),
                latest: None,
                entry: None,
                state: CheckState::Unlisted,
            };
            if let Some(&i) = owner.get(s.folder.as_str()) {
                let record = &card.installed[&all[i].id];
                let key = all[i].release_key();
                row.entry = Some(i);
                row.installed = row.installed.or_else(|| record.version.clone());
                row.latest = latest_for(&all[i], &candidates(&all[i])[0]);
                row.state = if key.is_some() && key != record.key { CheckState::Update } else { CheckState::Current };
            } else if let Some((i, candidate)) = guessed.get(s.folder.as_str()) {
                row.entry = Some(*i);
                row.latest = latest_for(&all[*i], candidate);
                row.state = match compare(s.version.as_deref(), row.latest.as_deref()) {
                    None => CheckState::Unknown,
                    Some(Ordering::Less) => CheckState::Update,
                    Some(_) => CheckState::Current,
                };
            }
            row
        })
        .collect();
    out.sort_by(|a, b| a.state.cmp(&b.state).then_with(|| crate::catalog::compare_names(&a.name, &b.name)));
    out
}
