//! Find, download, unpack and copy plugins.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde::Deserialize;
use tempfile::TempDir;

use crate::card::{Card, Record};
use crate::catalog::{Fx, Package, USER_AGENT};
use crate::updates::without_version;

/// No Knob FX comes close; this only stops a broken or hostile ZIP from filling the disk.
const MAX_UNPACKED: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct Asset {
    pub name: String,
    pub size: u64,
    pub browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<Asset>,
}

static TOKEN: LazyLock<Option<String>> = LazyLock::new(|| {
    let set = |name| std::env::var(name).ok().filter(|t| !t.is_empty());
    set("GITHUB_TOKEN").or_else(|| set("GH_TOKEN")).or_else(|| {
        let out = Command::new("gh").args(["auth", "token"]).output().ok()?;
        let token = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        (out.status.success() && !token.is_empty()).then_some(token)
    })
});

fn github<T: serde::de::DeserializeOwned>(path: &str) -> Result<T> {
    let mut request = ureq::get(format!("https://api.github.com{path}"))
        .config()
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .header("user-agent", USER_AGENT)
        .header("accept", "application/vnd.github+json");
    if let Some(token) = TOKEN.as_deref() {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    match request.call() {
        Ok(mut res) => {
            Ok(serde_json::from_str(&res.body_mut().with_config().limit(32 * 1024 * 1024).read_to_string()?)?)
        }
        Err(ureq::Error::StatusCode(403 | 429)) => {
            bail!("GitHub's rate limit is reached. Set GITHUB_TOKEN or run `gh auth login`, then try again")
        }
        Err(err) => Err(err).context("Could not reach GitHub"),
    }
}

static SDK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)[-_.]sdk([-_.])").unwrap());
static ARM64: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)[-_.](?:aarch64|arm64)([-_.])").unwrap());
static ARM32: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)[-_.](?:armv7\w*|arm32|armhf)[-_.]").unwrap());
static SAMPLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)mpc[\s._-]*sample").unwrap());
static MPC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)mpc|akai|vst2|knob").unwrap());
static DESKTOP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[-_. ])(?:source|src|desktop|mac(?:os|osx)?|darwin|win(?:dows|32|64)?|linux|au|vst3|clap)(?:[-_. ]|$)")
        .unwrap()
});

/// The ZIPs meant for the MPC Sample: one 64-bit build per plugin.
///
/// Some makers publish the same plugin three times. "sdk" is the ready-to-copy folder with both
/// builds, "aarch64" is 64-bit only, and "armv7" is 32-bit, which can't run on the Sample.
pub fn pick_assets(assets: Vec<Asset>) -> Vec<Asset> {
    let mut best: BTreeMap<String, (u8, Asset)> = BTreeMap::new();
    for asset in assets {
        let name = &asset.name;
        if !name.to_lowercase().ends_with(".zip") || asset.size == 0 || ARM32.is_match(name) {
            continue;
        }
        let rank = if SDK.is_match(name) {
            0
        } else if ARM64.is_match(name) {
            1
        } else {
            2
        };
        let base = ARM64.replace(&SDK.replace(name, "$1"), "$1").to_lowercase();
        if best.get(&base).is_none_or(|(r, _)| rank < *r) {
            best.insert(base, (rank, asset));
        }
    }
    let mut zips: Vec<Asset> = best.into_values().map(|(_, a)| a).collect();
    if zips.len() > 1 {
        for wanted in [&*SAMPLE, &*MPC] {
            let fits = |a: &Asset| wanted.is_match(&a.name) && !DESKTOP.is_match(&a.name);
            if zips.iter().any(fits) {
                zips.retain(fits);
                break;
            }
        }
    }
    zips
}

/// What an entry offers. Entries with one ZIP per effect return several packages.
pub fn resolve(fx: &Fx) -> Result<Vec<Package>> {
    if !fx.downloadable() {
        bail!("{} can't be downloaded here. Get it from {}", fx.name, fx.website.clone().unwrap_or_else(|| fx.page()));
    }
    let fixed = fx.zips();
    if !fixed.is_empty() {
        return Ok(fixed.into_iter().cloned().collect());
    }
    let repo = fx.repo.as_deref().unwrap_or_default();
    let release = if let Some(prefix) = &fx.release_prefix {
        github::<Vec<Release>>(&format!("/repos/{repo}/releases?per_page=50"))?
            .into_iter()
            .filter(|r| !r.draft && !r.prerelease && r.tag_name.starts_with(prefix.as_str()))
            .max_by(|a, b| a.published_at.cmp(&b.published_at))
    } else {
        match github::<Release>(&format!("/repos/{repo}/releases/latest")) {
            Ok(release) => Some(release),
            // Projects with only pre-releases have no "latest".
            Err(_) => {
                github::<Vec<Release>>(&format!("/repos/{repo}/releases?per_page=10"))?.into_iter().find(|r| !r.draft)
            }
        }
    };
    let packages: Vec<Package> = pick_assets(release.map(|r| r.assets).unwrap_or_default())
        .into_iter()
        .map(|a| Package { label: a.name, url: a.browser_download_url })
        .collect();
    ensure!(!packages.is_empty(), "The latest release of {} has no ZIP for the MPC Sample. See {}", fx.name, fx.page());
    Ok(packages)
}

/// On update, keep the effects picked earlier from a pack.
pub fn same_picks(packages: Vec<Package>, labels: &[String]) -> Vec<Package> {
    let before: HashSet<String> = labels.iter().map(|l| without_version(l)).collect();
    let kept: Vec<Package> = packages.iter().filter(|p| before.contains(&without_version(&p.label))).cloned().collect();
    if kept.is_empty() { packages } else { kept }
}

/// Whether a plugin folder holds a 64-bit ARM library. Reads the ELF header, not the name.
pub fn has_arm64(dir: &Path) -> bool {
    fs::read_dir(dir).into_iter().flatten().flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            return has_arm64(&path);
        }
        let mut head = [0u8; 20];
        path.extension().is_some_and(|e| e.eq_ignore_ascii_case("so"))
            && File::open(&path).and_then(|mut f| f.read_exact(&mut head)).is_ok()
            && head.starts_with(b"\x7fELF")
            && head[4] == 2
            && u16::from_le_bytes([head[18], head[19]]) == 0xb7
    })
}

fn is_junk(name: &str) -> bool {
    name == "__MACOSX" || name.starts_with('.')
}

/// Folders with a plugin.json: each one goes into "VST2 Plugins".
pub fn plugin_folders(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && !is_junk(&e.file_name().to_string_lossy()))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    for sub in dirs {
        if sub.join("plugin.json").is_file() {
            out.push(sub);
        } else {
            out.extend(plugin_folders(&sub));
        }
    }
    out
}

fn fetch(url: &str, file: &Path, progress: &dyn Fn(u64, u64), cancel: &AtomicBool) -> Result<()> {
    let mut res = ureq::get(url)
        .config()
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_global(Some(Duration::from_secs(600)))
        .build()
        .header("user-agent", USER_AGENT)
        .call()
        .with_context(|| format!("Could not download {url}"))?;
    let total = res.body().content_length().unwrap_or(0);
    let mut reader = res.body_mut().as_reader();
    let mut out = File::create(file)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut done = 0;
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Cancelled");
        let n = reader.read(&mut buf).context("The download broke off")?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        done += n as u64;
        progress(done, total);
    }
    ensure!(total == 0 || done == total, "The download broke off");
    Ok(())
}

pub fn unpack(zip: &Path, dir: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(File::open(zip)?).context("The download is not a valid ZIP")?;
    let mut left = MAX_UNPACKED;
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        let Some(name) = entry.enclosed_name() else {
            bail!("Refusing to unpack: {:?} points outside its folder", entry.name());
        };
        if entry.is_symlink() || name.components().any(|c| is_junk(&c.as_os_str().to_string_lossy())) {
            continue;
        }
        let dest = dir.join(name);
        if entry.is_dir() {
            fs::create_dir_all(dest)?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let written = std::io::copy(&mut entry.take(left + 1), &mut File::create(dest)?)?;
        ensure!(written <= left, "The ZIP unpacks to more than 1 GB");
        left -= written;
    }
    Ok(())
}

/// Plugins downloaded and checked, waiting to be copied.
pub struct Staged {
    _tmp: TempDir,
    folders: Vec<PathBuf>,
    packages: Vec<Package>,
}

fn base_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Download and check everything first. The destination isn't touched yet.
pub fn stage(
    packages: Vec<Package>,
    stage: &dyn Fn(&str),
    progress: &dyn Fn(u64, u64),
    cancel: &AtomicBool,
) -> Result<Staged> {
    let tmp = tempfile::Builder::new().prefix("knobfx-cli-").tempdir()?;
    let mut folders: Vec<PathBuf> = Vec::new();
    for (i, package) in packages.iter().enumerate() {
        stage(&format!("Downloading {}", package.label));
        let zip = tmp.path().join(format!("{i}.zip"));
        let out = tmp.path().join(format!("x{i}"));
        fs::create_dir(&out)?;
        fetch(&package.url, &zip, progress, cancel)?;
        unpack(&zip, &out).with_context(|| package.label.clone())?;
        let found = plugin_folders(&out);
        ensure!(!found.is_empty(), "{} has no plugin folder inside, so it has to be installed by hand", package.label);
        for folder in found {
            let name = base_name(&folder);
            ensure!(
                has_arm64(&folder),
                "{name} has no 64-bit ARM build, so it can't run on the MPC Sample. Nothing was copied"
            );
            if !folders.iter().any(|f| base_name(f) == name) {
                folders.push(folder);
            }
        }
    }
    Ok(Staged { _tmp: tmp, folders, packages })
}

impl Staged {
    /// Folders already in the destination that this tool didn't put there for this entry.
    pub fn conflicts(&self, fx: &Fx, card: &Card) -> Vec<String> {
        let mine = card.installed.get(&fx.id).map(|r| r.folders.clone()).unwrap_or_default();
        self.folders
            .iter()
            .map(|f| base_name(f))
            .filter(|n| !mine.contains(n) && card.plugin_dir().join(n).exists())
            .collect()
    }

    /// Copy into the destination, leaving the folders in `keep` alone. Returns what was copied.
    pub fn commit(self, fx: &Fx, card: &mut Card, keep: &HashSet<String>, log: &dyn Fn(&str)) -> Result<Vec<String>> {
        ensure!(card.root.is_dir(), "{} is gone. Is the card still connected?", card.root.display());
        let dir = card.plugin_dir();
        fs::create_dir_all(&dir)?;
        let mut done = Vec::new();
        for src in &self.folders {
            let name = base_name(src);
            if keep.contains(&name) {
                log(&format!("Kept the existing {name}"));
                continue;
            }
            // Copy next to the target first, so a pulled card never holds half a plugin.
            let partial = format!("{name}.partial");
            card.remove_folder(&partial)?;
            if let Err(err) = copy_dir(src, &dir.join(&partial)) {
                let _ = card.remove_folder(&partial);
                return Err(err.context(format!("Could not copy {name}")));
            }
            card.remove_folder(&name)?;
            fs::rename(dir.join(&partial), dir.join(&name)).with_context(|| format!("Could not copy {name}"))?;
            log(&format!("Copied {name}"));
            done.push(name);
        }
        if done.is_empty() {
            return Ok(done);
        }
        let before = card.installed.get(&fx.id).map(|r| r.folders.clone()).unwrap_or_default();
        for old in before.iter().filter(|f| !done.contains(f)) {
            card.remove_folder(old)?;
            log(&format!("Removed {old}, which the new version no longer has"));
        }
        card.record(
            &fx.id,
            Record {
                name: Some(fx.name.clone()),
                version: fx.version(),
                key: fx.release_key(),
                folders: done.clone(),
                labels: self.packages.iter().map(|p| p.label.clone()).collect(),
                urls: self.packages.iter().map(|p| p.url.clone()).collect(),
                installed_at: Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                ..Record::default()
            },
        )?;
        Ok(done)
    }
}

/// Copies contents only: macOS metadata would leave "._" files on the card.
fn copy_dir(src: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let (kind, to) = (entry.file_type()?, dest.join(entry.file_name()));
        if kind.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else if kind.is_file() {
            std::io::copy(&mut File::open(entry.path())?, &mut File::create(to)?)?;
        }
    }
    Ok(())
}
