//! The public samplemods.com catalog: loading, sorting and searching.

use std::cmp::Ordering;
use std::path::PathBuf;
use std::time::Duration;
use std::{env, fs};

use anyhow::{Context, Result, bail};
use serde_json::Value;

pub const USER_AGENT: &str = "knobfx-cli";
const CATALOG_URL: &str = "https://samplemods.com/catalog.json";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Package {
    pub label: String,
    pub url: String,
}

#[derive(Clone, Debug, Default)]
pub struct Fx {
    pub id: String,
    pub name: String,
    pub description: String,
    pub author: String,
    pub repo: Option<String>,
    pub website: Option<String>,
    pub price: String,
    pub experimental: bool,
    pub firmware: Option<String>,
    pub stars: i64,
    pub updated: Option<String>,
    pub added: Option<String>,
    pub tag: Option<String>,
    pub release_prefix: Option<String>,
    pub downloads: Vec<Package>,
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(str::to_owned)
}

impl Fx {
    fn from_json(v: &Value) -> Option<Fx> {
        if v.get("section")?.as_str()? != "knob-fx" {
            return None;
        }
        let release = v.get("latest_release").filter(|r| r.is_object());
        let downloads = v.get("downloads").and_then(Value::as_array);
        Some(Fx {
            id: text(v, "id")?,
            name: text(v, "name")?,
            description: text(v, "description").unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" "),
            author: text(v, "author").unwrap_or_default(),
            repo: text(v, "repo"),
            website: text(v, "website"),
            price: text(v, "price").unwrap_or_else(|| "free".into()),
            experimental: text(v, "status").as_deref() == Some("experimental"),
            firmware: text(v, "firmware"),
            stars: v.get("stars").and_then(Value::as_i64).unwrap_or(0),
            updated: release
                .and_then(|r| text(r, "published_at"))
                .or_else(|| text(v, "pushed_at"))
                .or_else(|| text(v, "added")),
            added: text(v, "added"),
            tag: release.and_then(|r| text(r, "tag")),
            release_prefix: text(v, "release_prefix"),
            downloads: downloads
                .into_iter()
                .flatten()
                .filter_map(|d| Some(Package { label: text(d, "label")?, url: text(d, "url")? }))
                .collect(),
        })
    }

    pub fn page(&self) -> String {
        format!("https://samplemods.com/knob-fx/{}/", self.id)
    }

    /// Download links that point straight at a ZIP on GitHub.
    pub fn zips(&self) -> Vec<&Package> {
        self.downloads.iter().filter(|d| is_zip_url(&d.url)).collect()
    }

    /// Changes whenever the maker publishes something new.
    pub fn release_key(&self) -> Option<String> {
        let zips = self.zips();
        if zips.is_empty() {
            return self.tag.clone();
        }
        Some(zips.iter().map(|d| d.url.as_str()).collect::<Vec<_>>().join(" "))
    }

    pub fn version(&self) -> Option<String> {
        // Entries with several effects release each one separately, so one tag would mislead.
        if self.zips().len() > 1 {
            return None;
        }
        let tag = self.tag.as_deref()?;
        let bare = self.release_prefix.as_deref().and_then(|p| tag.strip_prefix(p)).unwrap_or(tag);
        Some(if bare.starts_with(|c: char| c.is_ascii_digit()) { format!("v{bare}") } else { bare.to_owned() })
    }

    /// Whether this tool can fetch a ZIP for the entry by itself.
    pub fn downloadable(&self) -> bool {
        self.price == "free"
            && (!self.zips().is_empty() || (self.repo.is_some() && self.tag.is_some() && self.downloads.is_empty()))
    }

    pub fn date(&self) -> &str {
        self.updated.as_deref().and_then(|d| d.get(..10)).unwrap_or("—")
    }
}

pub fn is_zip_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = path.split(['?', '#']).next().unwrap_or("");
    path.to_ascii_lowercase().ends_with(".zip")
        && ["github.com", "githubusercontent.com"].iter().any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

pub struct Catalog {
    pub entries: Vec<Fx>,
    pub offline: bool,
}

fn cache_path() -> Option<PathBuf> {
    Some(PathBuf::from(env::var_os("HOME")?).join(".cache/samplemods/catalog.json"))
}

fn parse(body: &str) -> Result<Vec<Fx>> {
    let rows: Vec<Value> = serde_json::from_str(body).context("the catalog is not valid JSON")?;
    let entries: Vec<Fx> = rows.iter().filter_map(Fx::from_json).collect();
    if entries.is_empty() {
        bail!("the catalog lists no Knob FX");
    }
    Ok(entries)
}

/// Fetch the catalog, falling back to the last saved copy when offline.
pub fn load() -> Result<Catalog> {
    let url = env::var("SAMPLEMODS_CATALOG").unwrap_or_else(|_| CATALOG_URL.into());
    let fetched = (|| -> Result<(String, Vec<Fx>)> {
        let body = ureq::get(&url)
            .config()
            .timeout_global(Some(Duration::from_secs(20)))
            .build()
            .header("user-agent", USER_AGENT)
            .call()?
            .body_mut()
            .with_config()
            .limit(64 * 1024 * 1024)
            .read_to_string()?;
        let entries = parse(&body)?;
        Ok((body, entries))
    })();
    match fetched {
        Ok((body, entries)) => {
            if let Some(path) = cache_path() {
                // Saving a copy is best effort.
                let _ = path.parent().map(fs::create_dir_all);
                let _ = fs::write(path, body);
            }
            Ok(Catalog { entries, offline: false })
        }
        Err(err) => {
            let saved = cache_path().and_then(|p| fs::read_to_string(p).ok());
            match saved.and_then(|body| parse(&body).ok()) {
                Some(entries) => Ok(Catalog { entries, offline: true }),
                None => Err(err.context(format!("Could not load the catalog from {url}"))),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Sort {
    Updated,
    Name,
    Stars,
}

impl Sort {
    pub const ALL: [Sort; 3] = [Sort::Updated, Sort::Name, Sort::Stars];

    pub fn label(self) -> &'static str {
        match self {
            Sort::Updated => "Last updated",
            Sort::Name => "Name",
            Sort::Stars => "GitHub stars",
        }
    }

    pub fn next(self) -> Sort {
        let at = Sort::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Sort::ALL[(at + 1) % Sort::ALL.len()]
    }
}

/// Compare names ignoring case, with numbers in numeric order ("436C" before "1604").
pub fn compare_names(a: &str, b: &str) -> Ordering {
    fn digits(s: &str) -> (&str, &str) {
        s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()))
    }
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (mut a, mut b) = (a.as_str(), b.as_str());
    loop {
        let (na, ra) = digits(a);
        let (nb, rb) = digits(b);
        if !na.is_empty() && !nb.is_empty() {
            let (x, y) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
            match x.len().cmp(&y.len()).then_with(|| x.cmp(y)) {
                Ordering::Equal => (a, b) = (ra, rb),
                other => return other,
            }
            continue;
        }
        match (a.chars().next(), b.chars().next()) {
            (Some(x), Some(y)) if x == y => {
                (a, b) = (&a[x.len_utf8()..], &b[y.len_utf8()..]);
            }
            (x, y) => return x.cmp(&y),
        }
    }
}

/// Indexes of the entries that match `query`, in order.
pub fn arrange(all: &[Fx], sort: Sort, reverse: bool, query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    let mut list: Vec<usize> = (0..all.len())
        .filter(|&i| {
            let fx = &all[i];
            query.is_empty() || format!("{} {} {}", fx.name, fx.description, fx.author).to_lowercase().contains(&query)
        })
        .collect();
    list.sort_by(|&i, &j| {
        let (a, b) = (&all[i], &all[j]);
        match sort {
            Sort::Updated => b.updated.cmp(&a.updated),
            Sort::Name => Ordering::Equal,
            Sort::Stars => b.stars.cmp(&a.stars),
        }
        .then_with(|| compare_names(&a.name, &b.name))
    });
    if reverse {
        list.reverse();
    }
    list
}

/// Find an entry by id, exact name, or a part of the name that only one entry has.
pub fn find<'a>(all: &'a [Fx], query: &str) -> Option<&'a Fx> {
    let q = query.to_lowercase();
    all.iter().find(|f| f.id == q).or_else(|| all.iter().find(|f| f.name.to_lowercase() == q)).or_else(|| {
        let mut hits = all.iter().filter(|f| f.name.to_lowercase().contains(&q));
        hits.next().filter(|_| hits.next().is_none())
    })
}
