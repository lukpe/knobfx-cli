use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::Path;

use tempfile::{TempDir, tempdir};

use crate::card::{Card, Kind, Record, State, is_plain_name, status};
use crate::catalog::{Fx, Package, Sort, arrange, compare_names, is_zip_url};
use crate::install::{Asset, has_arm64, pick_assets, plugin_folders, same_picks, unpack};
use crate::updates::{CheckState, check, compare, parse_version};

fn fx(id: &str, name: &str, stars: i64, updated: &str, tag: Option<&str>) -> Fx {
    Fx {
        id: id.into(),
        name: name.into(),
        description: format!("About {name}"),
        author: "maker".into(),
        repo: Some(format!("maker/{id}")),
        price: "free".into(),
        stars,
        updated: Some(updated.into()),
        tag: tag.map(Into::into),
        ..Fx::default()
    }
}

fn package(label: &str, url: &str) -> Package {
    Package { label: label.into(), url: url.into() }
}

fn sample() -> Vec<Fx> {
    let mut beta = fx("beta", "beta Verb", 10, "2025-06-01", Some("beta-v0.3.4"));
    beta.release_prefix = Some("beta-v".into());
    let mut paid = fx("gamma", "Gamma", 0, "2024-01-01", None);
    paid.price = "paid".into();
    let mut pack = fx("multi", "Multi", 0, "2023-01-01", Some("Two-v1"));
    pack.downloads = vec![
        package("One — MPC ZIP", "https://github.com/m/multi/releases/download/One-v1.4.1/One-1.4.1-mpc.zip"),
        package("Two — MPC ZIP", "https://github.com/m/multi/releases/download/Two-v1/two-mpc.zip"),
    ];
    vec![fx("alpha", "Alpha Drive", 3, "2026-01-02", Some("v1.2.0")), beta, paid, pack]
}

fn ids(all: &[Fx], order: Vec<usize>) -> Vec<&str> {
    order.into_iter().map(|i| all[i].id.as_str()).collect()
}

#[test]
fn sorts_and_searches() {
    let all = sample();
    assert_eq!(ids(&all, arrange(&all, Sort::Updated, false, "")), ["alpha", "beta", "gamma", "multi"]);
    assert_eq!(ids(&all, arrange(&all, Sort::Stars, false, "")), ["beta", "alpha", "gamma", "multi"]);
    assert_eq!(ids(&all, arrange(&all, Sort::Name, true, "")), ["multi", "gamma", "beta", "alpha"]);
    assert_eq!(ids(&all, arrange(&all, Sort::Name, false, "about BETA")), ["beta"]);
    assert_eq!(compare_names("436C", "1604 Drive"), Ordering::Less);
    assert_eq!(compare_names("b", "A"), Ordering::Greater);
}

#[test]
fn versions_and_downloads() {
    let all = sample();
    assert_eq!(all[0].version().as_deref(), Some("v1.2.0"));
    assert_eq!(all[1].version().as_deref(), Some("v0.3.4"));
    assert_eq!(all[3].version(), None, "a pack has no single version");
    assert_eq!(all.iter().map(Fx::downloadable).collect::<Vec<_>>(), [true, true, false, true]);
    assert!(!is_zip_url("https://drive.google.com/x.zip"));
    assert!(!is_zip_url("https://evilgithub.com/x.zip"));
    assert!(!is_zip_url("https://github.com/a/b/releases"));
    assert_eq!(parse_version("Adept-v1.4.0"), Some(vec![1, 4]));
    assert_eq!(compare(Some("2.0.0.0"), Some("v2.0.0")), Some(Ordering::Equal));
    assert_eq!(compare(Some("1.9"), Some("1.10")), Some(Ordering::Less));
    assert_eq!(compare(None, Some("1.0")), None);
}

fn pick(names: &[&str]) -> Vec<String> {
    let asset = |n: &&str| Asset { name: n.to_string(), size: 1, browser_download_url: String::new() };
    pick_assets(names.iter().map(asset).collect()).into_iter().map(|a| a.name).collect()
}

#[test]
fn picks_one_64_bit_build_per_plugin() {
    assert_eq!(pick(&["X-1.0-mpc-aarch64.zip", "X-1.0-mpc-armv7.zip", "X-1.0-mpc-sdk.zip"]), ["X-1.0-mpc-sdk.zip"]);
    assert_eq!(pick(&["X-1.0-mpc-armv7.zip", "X-1.0-mpc-aarch64.zip"]), ["X-1.0-mpc-aarch64.zip"]);
    assert!(pick(&["X-1.0-mpc-armv7.zip"]).is_empty());
    assert_eq!(pick(&["A-1.0-mpc.zip", "Twinz-1.0-mpc.zip"]), ["A-1.0-mpc.zip", "Twinz-1.0-mpc.zip"]);
    assert_eq!(pick(&["T-1.0-macOS-VST2.zip", "T-1.0-MPC.zip", "notes.txt"]), ["T-1.0-MPC.zip"]);
    assert_eq!(pick(&["T-MPC-One.zip", "T-MPC-Sample.zip", "T-source.zip"]), ["T-MPC-Sample.zip"]);
}

#[test]
fn updates_keep_the_effects_picked_before() {
    let next = vec![package("a-1.1.0-mpc.zip", "a"), package("b-1.1.0-mpc.zip", "b")];
    assert_eq!(same_picks(next.clone(), &["b-1.0.0-mpc.zip".into()]), [next[1].clone()]);
    assert_eq!(same_picks(next.clone(), &["gone".into()]), next);
}

fn plugin(dir: &Path, name: &str, version: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("plugin.json"), format!(r#"{{"name":"{name}","version":"{version}"}}"#)).unwrap();
}

fn destination() -> (TempDir, Card) {
    let dir = tempdir().unwrap();
    let card = Card::open(dir.path(), Kind::Folder).unwrap();
    (dir, card)
}

fn record(key: &str, folder: &str) -> Record {
    Record { key: Some(key.into()), version: Some(key.into()), folders: vec![folder.into()], ..Record::default() }
}

#[test]
fn install_status() {
    let all = sample();
    let (dir, mut card) = destination();
    let folder = "Someone - VST - Alpha Drive";
    let state = |card: &Card| status(&all[0], card, &card.scan()).state;
    assert_eq!(state(&card), State::Absent);
    plugin(&card.plugin_dir().join(folder), "Alpha Drive", "1.0.0");
    assert_eq!(state(&card), State::Update);
    plugin(&card.plugin_dir().join(folder), "Alpha Drive", "1.2.0.0");
    assert_eq!(state(&card), State::Untracked);
    card.record("alpha", record("v1.2.0", folder)).unwrap();
    assert_eq!(state(&Card::open(dir.path(), Kind::Folder).unwrap()), State::Installed, "the record is saved");
    card.record("alpha", record("v1.1.0", folder)).unwrap();
    assert_eq!(state(&card), State::Update);
    card.record("alpha", record("v1.2.0", "Not There")).unwrap();
    assert_eq!(state(&card), State::Missing);
}

#[test]
fn checks_every_folder() {
    let all = sample();
    let (_dir, card) = destination();
    let dir = |name: &str| card.plugin_dir().join(name);
    plugin(&dir("S - VST - Alpha Drive"), "Alpha Drive", "1.0.0");
    plugin(&dir("B - VST - beta Verb"), "beta Verb", "0.3.4");
    plugin(&dir("M - VST - One"), "One", "1.4.0");
    plugin(&dir("Me - VST - Homemade"), "Homemade", "1.0");
    fs::create_dir(dir("Plain")).unwrap();
    fs::write(dir("Plain").join("version.xml"), "<p><version>3.0.0.0</version></p>").unwrap();
    let rows = check(&all, &card, &card.scan());
    let row = |folder: &str| rows.iter().find(|r| r.folder == folder).unwrap();
    assert_eq!(row("S - VST - Alpha Drive").state, CheckState::Update);
    assert_eq!(row("B - VST - beta Verb").state, CheckState::Current);
    assert_eq!((row("M - VST - One").entry, row("M - VST - One").state), (Some(3), CheckState::Update));
    assert_eq!(row("Me - VST - Homemade").state, CheckState::Unlisted);
    assert_eq!(row("Plain").installed.as_deref(), Some("3.0.0.0"));
    assert_eq!(rows[0].state, CheckState::Update, "updates come first");
}

/// Checks the rule only. Nothing here calls the code that deletes.
#[test]
fn only_plain_folder_names_may_be_deleted() {
    assert!(is_plain_name("Maker - VST - Name"));
    for odd in ["", ".", "..", "../..", "/", "/Volumes", "a/b", "a/"] {
        assert!(!is_plain_name(odd), "{odd:?}");
    }
}

#[test]
fn a_damaged_record_is_reported() {
    let (dir, _) = destination();
    fs::write(dir.path().join(".samplemods-knobfx.json"), "{ oops").unwrap();
    assert!(Card::open(dir.path(), Kind::Folder).is_err());
}

fn zip_of(path: &Path, files: &[(&str, &[u8])]) {
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    for (name, body) in files {
        zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(body).unwrap();
    }
    zip.finish().unwrap();
}

#[test]
fn unpacks_only_what_belongs() {
    let dir = tempdir().unwrap();
    let (zip, out) = (dir.path().join("a.zip"), dir.path().join("out"));
    zip_of(
        &zip,
        &[
            ("P/portable/M - VST - A/plugin.json", b"{}"),
            ("B/plugin.json", b"{}"),
            ("__MACOSX/B/plugin.json", b"{}"),
            ("B/._x", b""),
        ],
    );
    unpack(&zip, &out).unwrap();
    let names: HashSet<String> =
        plugin_folders(&out).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    assert_eq!(names, HashSet::from(["M - VST - A".to_owned(), "B".to_owned()]));
    assert!(!out.join("B/._x").exists());

    zip_of(&zip, &[("../escape.txt", b"x")]);
    assert!(unpack(&zip, &dir.path().join("out2")).is_err());
    assert!(!dir.path().join("escape.txt").exists());
}

#[test]
fn finds_arm64_by_its_header() {
    let dir = tempdir().unwrap();
    let elf = |bits: u8, machine: u8| {
        let mut b = vec![0u8; 64];
        b[..4].copy_from_slice(b"\x7fELF");
        (b[4], b[18]) = (bits, machine);
        b
    };
    fs::create_dir(dir.path().join("VST")).unwrap();
    fs::write(dir.path().join("VST/x-arm64.so"), elf(1, 0x28)).unwrap();
    assert!(!has_arm64(dir.path()), "32-bit, whatever the name says");
    fs::write(dir.path().join("VST/x.so"), elf(2, 0xb7)).unwrap();
    assert!(has_arm64(dir.path()));
}
