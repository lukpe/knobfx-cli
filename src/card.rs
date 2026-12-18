//! The destination: an MPC Sample SD card, or a local folder with the same layout.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::{fs, io};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::catalog::Fx;
use crate::updates::{self, Candidate};

pub const PLUGIN_DIR: &str = "VST2 Plugins";
/// Shared with the Node version of this tool, so both see the same installs.
const MANIFEST: &str = ".samplemods-knobfx.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Record {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub folders: Vec<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub urls: Vec<String>,
    #[serde(default)]
    pub installed_at: Option<String>,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Manifest {
    #[serde(default)]
    installed: BTreeMap<String, Record>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Card,
    Folder,
}

#[derive(Clone, Debug)]
pub struct Card {
    pub root: PathBuf,
    pub kind: Kind,
    pub installed: BTreeMap<String, Record>,
}

/// A plugin folder found in the destination.
#[derive(Clone, Debug, PartialEq)]
pub struct Scanned {
    pub folder: String,
    pub name: String,
    pub version: Option<String>,
}

/// Mounted volumes that hold a "VST2 Plugins" or "MPC-Sample" folder.
pub fn find_cards() -> Vec<PathBuf> {
    let user = std::env::var("USER").unwrap_or_default();
    let roots = if cfg!(target_os = "macos") {
        vec!["/Volumes".to_owned()]
    } else {
        vec![format!("/media/{user}"), format!("/run/media/{user}"), "/mnt".into()]
    };
    let mut found: Vec<PathBuf> = roots
        .iter()
        .filter_map(|r| fs::read_dir(r).ok())
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join(PLUGIN_DIR).is_dir() || p.join("MPC-Sample").is_dir())
        .collect();
    found.sort();
    found
}

/// Only plain folder names are ever deleted: never "", "..", or a path.
pub fn is_plain_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!((parts.next(), parts.next()), (Some(Component::Normal(p)), None) if p == name)
}

impl Card {
    pub fn open(root: impl Into<PathBuf>, kind: Kind) -> Result<Card> {
        let root = root.into();
        if kind == Kind::Folder {
            fs::create_dir_all(root.join(PLUGIN_DIR))
                .with_context(|| format!("Could not create {}", root.display()))?;
        }
        let installed = match fs::read_to_string(root.join(MANIFEST)) {
            Ok(body) => {
                serde_json::from_str::<Manifest>(&body)
                    .with_context(|| {
                        format!("{} is damaged. Move it away to start a new record", root.join(MANIFEST).display())
                    })?
                    .installed
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(err).context(format!("Could not read {}", root.join(MANIFEST).display())),
        };
        Ok(Card { root, kind, installed })
    }

    pub fn plugin_dir(&self) -> PathBuf {
        self.root.join(PLUGIN_DIR)
    }

    pub fn place(&self) -> &'static str {
        match self.kind {
            Kind::Card => "SD card",
            Kind::Folder => "local folder",
        }
    }

    /// "on the SD card" or "in the local folder".
    pub fn at(&self) -> &'static str {
        match self.kind {
            Kind::Card => "on the SD card",
            Kind::Folder => "in the local folder",
        }
    }

    fn save(&self) -> Result<()> {
        let manifest = Manifest { installed: self.installed.clone() };
        let path = self.root.join(MANIFEST);
        let partial = self.root.join(format!("{MANIFEST}.partial"));
        fs::write(&partial, serde_json::to_string_pretty(&manifest)? + "\n")
            .and_then(|()| fs::rename(&partial, &path))
            .with_context(|| format!("Could not save {}", path.display()))
    }

    pub fn record(&mut self, id: &str, record: Record) -> Result<()> {
        self.installed.insert(id.to_owned(), record);
        self.save()
    }

    pub fn remove_folder(&self, name: &str) -> Result<()> {
        anyhow::ensure!(is_plain_name(name), "Refusing to delete the odd folder name {name:?}");
        match fs::remove_dir_all(self.plugin_dir().join(name)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                Err(err).with_context(|| format!("Could not delete {name}"))
            }
            _ => Ok(()),
        }
    }

    /// Delete the folders this tool installed for an entry.
    pub fn uninstall(&mut self, id: &str) -> Result<Vec<String>> {
        let Some(record) = self.installed.get(id).cloned() else {
            return Ok(Vec::new());
        };
        for folder in &record.folders {
            self.remove_folder(folder)?;
        }
        self.installed.remove(id);
        self.save()?;
        Ok(record.folders)
    }

    /// Every plugin folder, with the name and version it reports.
    pub fn scan(&self) -> Vec<Scanned> {
        let mut out: Vec<Scanned> = fs::read_dir(self.plugin_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !n.starts_with('.') && !n.ends_with(".partial"))
            .map(|folder| {
                let dir = self.plugin_dir().join(&folder);
                let meta: Value = fs::read_to_string(dir.join("plugin.json"))
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let get = |key: &str| meta.get(key).and_then(Value::as_str).map(str::to_owned);
                let version = get("version").filter(|v| !v.is_empty()).or_else(|| {
                    let xml = fs::read_to_string(dir.join("version.xml")).ok()?;
                    let (_, rest) = xml.split_once("<version>")?;
                    Some(rest.split_once("</version>")?.0.trim().to_owned())
                });
                Scanned { name: get("name").unwrap_or_else(|| folder.clone()), folder, version }
            })
            .collect();
        out.sort_by(|a, b| a.folder.cmp(&b.folder));
        out
    }

    pub fn owned(&self) -> HashSet<&str> {
        self.installed.values().flat_map(|r| r.folders.iter().map(String::as_str)).collect()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// Not in the destination.
    #[default]
    Absent,
    Installed,
    Update,
    /// Copied there by hand, and not known to be older.
    Untracked,
    /// Recorded, but the folders are gone.
    Missing,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub state: State,
    /// Set when this tool installed it.
    pub record: Option<Record>,
    pub folder: Option<String>,
    pub version: Option<String>,
    pub latest: Option<String>,
    /// The package the folder came from, for entries with several.
    pub label: Option<String>,
}

impl Status {
    /// What is there now, as "v1.2.0".
    pub fn have(&self) -> Option<String> {
        let version = self.record.as_ref().and_then(|r| r.version.clone()).or_else(|| self.version.clone())?;
        Some(if version.starts_with(|c: char| c.is_ascii_digit()) { format!("v{version}") } else { version })
    }

    /// Labels chosen before, so an update keeps the same effects.
    pub fn picks(&self) -> Vec<String> {
        match &self.record {
            Some(r) => r.labels.clone(),
            None => self.label.iter().cloned().collect(),
        }
    }
}

pub fn status(fx: &Fx, card: &Card, scanned: &[Scanned]) -> Status {
    if let Some(record) = card.installed.get(&fx.id) {
        let present = record.folders.iter().any(|f| scanned.iter().any(|s| &s.folder == f));
        let key = fx.release_key();
        let state = if !present {
            State::Missing
        } else if key.is_some() && key != record.key {
            State::Update
        } else {
            State::Installed
        };
        return Status { state, record: Some(record.clone()), ..Status::default() };
    }
    let owned = card.owned();
    let free: Vec<&Scanned> = scanned.iter().filter(|s| !owned.contains(s.folder.as_str())).collect();
    let hit = updates::candidates(fx)
        .into_iter()
        .find_map(|c: Candidate| updates::match_candidate(&c, &free).map(|s| (c, s)));
    let Some((candidate, found)) = hit else {
        return Status::default();
    };
    let latest = updates::latest_for(fx, &candidate);
    let older = updates::compare(found.version.as_deref(), latest.as_deref()) == Some(std::cmp::Ordering::Less);
    Status {
        state: if older { State::Update } else { State::Untracked },
        record: None,
        folder: Some(found.folder.clone()),
        version: found.version.clone(),
        latest,
        label: candidate.package.map(|p| p.label),
    }
}
