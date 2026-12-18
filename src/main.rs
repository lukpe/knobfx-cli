//! Browse, download and update Knob FX from samplemods.com on an MPC Sample SD card.

mod card;
mod catalog;
mod install;
#[cfg(test)]
mod tests;
mod theme;
mod ui;
mod updates;

use std::collections::HashSet;
use std::env;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use anyhow::{Result, bail, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};

use card::{Card, Kind, State, Status, find_cards, status};
use catalog::{Catalog, Fx, Sort, arrange};
use updates::CheckState;

/// Set by the release workflow; local builds use the version in Cargo.toml.
const VERSION: &str = match option_env!("KNOBFX_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// Knob FX from samplemods.com for the Akai MPC Sample.
///
/// Without a command, this opens the full-screen dashboard.
#[derive(Parser)]
#[command(version = VERSION)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
    #[command(flatten)]
    options: Opts,
}

#[derive(Args)]
struct Opts {
    /// Where to install (the dashboard asks when this isn't given)
    #[arg(long, global = true)]
    to: Option<Place>,
    /// SD card folder [default: found automatically, or $MPC_CARD]
    #[arg(long, global = true, value_name = "PATH")]
    card: Option<PathBuf>,
    /// Local folder [default: $KNOBFX_FOLDER or ~/Downloads/MPC Knob FX]
    #[arg(long, global = true, value_name = "PATH", conflicts_with = "card")]
    folder: Option<PathBuf>,
    #[arg(long, global = true, default_value = "updated")]
    sort: Sort,
    /// Reverse the order
    #[arg(long, global = true)]
    reverse: bool,
    /// Only show installed Knob FX
    #[arg(long, global = true)]
    installed: bool,
    /// Filter by name, description or maker
    #[arg(long, global = true, default_value = "", value_name = "TEXT", hide_default_value = true)]
    search: String,
    /// Replace folders this tool didn't install without asking
    #[arg(short, long, global = true)]
    yes: bool,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Place {
    Card,
    Folder,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the list
    #[command(alias = "ls")]
    List,
    /// Download and copy to the destination
    #[command(alias = "add")]
    Install {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Look through the destination's plugin folders for updates
    #[command(alias = "outdated")]
    Check,
    /// Update installed Knob FX (all of them without a name)
    #[command(alias = "upgrade")]
    Update { names: Vec<String> },
    /// Delete Knob FX this tool installed
    #[command(alias = "rm")]
    Remove {
        #[arg(required = true)]
        names: Vec<String>,
    },
}

/// A path with the home folder as "~".
pub fn tilde(path: &Path) -> String {
    let home = env::var("HOME").unwrap_or_default();
    match path.strip_prefix(&home) {
        Ok(rest) if !home.is_empty() => format!("~/{}", rest.display()),
        _ => path.display().to_string(),
    }
}

impl Opts {
    fn local_folder(&self) -> Result<PathBuf> {
        let path = self
            .folder
            .clone()
            .or_else(|| env::var_os("KNOBFX_FOLDER").filter(|p| !p.is_empty()).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join("Downloads/MPC Knob FX"));
        Ok(std::path::absolute(path)?)
    }

    fn card_path(&self) -> Result<Option<PathBuf>> {
        let given = self.card.clone().or_else(|| env::var_os("MPC_CARD").filter(|p| !p.is_empty()).map(PathBuf::from));
        let Some(path) = given else { return Ok(None) };
        ensure!(path.is_dir(), "Card path not found: {}", path.display());
        Ok(Some(std::path::absolute(path)?))
    }

    fn is_given(&self) -> bool {
        self.to.is_some() || self.card.is_some() || self.folder.is_some()
    }

    /// The card if there is one, unless the flags say otherwise.
    fn find(&self) -> Result<Option<Card>> {
        if self.to == Some(Place::Folder) || (self.to.is_none() && self.folder.is_some()) {
            return Card::open(self.local_folder()?, Kind::Folder).map(Some);
        }
        if let Some(path) = self.card_path()? {
            return Card::open(path, Kind::Card).map(Some);
        }
        match &find_cards()[..] {
            [path] => Card::open(path, Kind::Card).map(Some),
            [] if self.to == Some(Place::Card) => bail!("No SD card found. Insert it, or pass --card <PATH>"),
            [] => Ok(None),
            several => {
                let list: Vec<String> = several.iter().map(|p| p.display().to_string()).collect();
                bail!("Several cards found ({}). Pick one with --card", list.join(", "))
            }
        }
    }

    /// Like `find`, but falls back to the local folder.
    fn destination(&self) -> Result<Card> {
        if let Some(card) = self.find()? {
            return Ok(card);
        }
        let folder = self.local_folder()?;
        println!("No SD card found, so this uses the local folder {}", tilde(&folder));
        Card::open(folder, Kind::Folder)
    }
}

fn paint(code: &str, text: &str) -> String {
    if std::io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

fn describe(fx: &Fx, st: &Status) -> String {
    let have = st.have().unwrap_or_default();
    let latest = st.latest.as_ref().map(|v| format!("v{v}")).or_else(|| fx.version());
    match st.state {
        State::Installed => paint("32", &format!("✓ installed {have}")),
        State::Update => paint("33", &format!("↑ update {have} → {}", latest.unwrap_or_else(|| "new".into()))),
        State::Untracked => paint("34", &format!("● already there {have}")),
        State::Missing => paint("31", "✗ folder deleted"),
        State::Absent if fx.price != "free" => format!("{} · website", fx.price),
        State::Absent if fx.downloadable() => format!("↓ download {}", latest.unwrap_or_default()),
        State::Absent => "website only".into(),
    }
}

fn install_one(fx: &Fx, card: &mut Card, yes: bool) -> Result<bool> {
    let st = status(fx, card, &card.scan());
    let mut packages = install::resolve(fx)?;
    if matches!(st.state, State::Update | State::Installed) {
        packages = install::same_picks(packages, &st.picks());
    }
    let staged = install::stage(packages, &|s| println!("  {s}"), &|_, _| {}, &AtomicBool::new(false))?;
    let mut keep = HashSet::new();
    if !yes {
        for folder in staged.conflicts(fx, card) {
            println!(
                "  Skipped \"{folder}\": it's already there and this tool didn't install it. Use --yes to replace it."
            );
            keep.insert(folder);
        }
    }
    let done = !staged.commit(fx, card, &keep, &|s| println!("  {s}"))?.is_empty();
    if done {
        let version = fx.version().map(|v| format!(" {v}")).unwrap_or_default();
        println!("{}", paint("32", &format!("✓ {}{version} is {}", fx.name, card.at())));
    }
    Ok(done)
}

/// Install each entry; returns whether all of them worked.
fn install_all(list: &[&Fx], card: &mut Card, yes: bool) -> bool {
    let mut ok = true;
    for fx in list {
        println!("{}", paint("1", &fx.name));
        match install_one(fx, card, yes) {
            Ok(done) => ok &= done,
            Err(err) => {
                eprintln!("  {}", paint("31", &format!("{err:#}")));
                ok = false;
            }
        }
    }
    ok
}

fn find_all<'a>(all: &'a [Fx], names: &[String]) -> Result<Vec<&'a Fx>> {
    names
        .iter()
        .map(|n| {
            catalog::find(all, n).ok_or_else(|| {
                anyhow::anyhow!("No single Knob FX matches \"{n}\". Try: knobfx-cli list --search \"{n}\"")
            })
        })
        .collect()
}

fn print_list(all: &[Fx], options: &Opts, card: Option<&Card>) {
    let scanned = card.map(Card::scan).unwrap_or_default();
    if card.is_none() {
        println!("No SD card found, so install status isn't shown. Use --folder to look in a local folder.\n");
    }
    let mut n = 0;
    for i in arrange(all, options.sort, options.reverse, &options.search) {
        let fx = &all[i];
        let st = card.map(|c| status(fx, c, &scanned)).unwrap_or_default();
        if options.installed && matches!(st.state, State::Absent | State::Missing) {
            continue;
        }
        n += 1;
        let meta = paint("90", &format!("★ {} · {} ·", fx.stars, fx.date()));
        println!("{n:>4}  {}  {meta} {}", paint("1", &fx.name), describe(fx, &st));
        println!("      {}", fx.description);
        println!("      {}", paint("90", &format!("id: {}", fx.id)));
    }
}

fn print_check(all: &[Fx], card: &Card) {
    let rows = updates::check(all, card, &card.scan());
    println!("{}\n", paint("1", &format!("{}: {}", card.place(), card.plugin_dir().display())));
    let version = |v: &Option<String>| v.as_deref().map_or("?".into(), |v| format!("v{}", v.trim_start_matches('v')));
    for r in &rows {
        let have = version(&r.installed);
        let (color, text) = match r.state {
            CheckState::Update => ("33", format!("↑ {have} → {}", version(&r.latest))),
            CheckState::Current => ("32", format!("✓ {have} is the latest")),
            CheckState::Unknown => ("34", format!("? {have}, can't compare")),
            CheckState::Unlisted => ("90", format!("  {have}, not in the catalog")),
        };
        println!("  {:<26} {} {}", r.name, paint(color, &format!("{text:<32}")), paint("90", &r.folder));
    }
    match rows.iter().filter(|r| r.state == CheckState::Update).count() {
        0 => println!("\nNothing to update."),
        n => println!("\n{n} can be updated. Run: knobfx-cli update"),
    }
}

fn run(cli: Cli) -> Result<bool> {
    let options = &cli.options;
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let Catalog { entries: all, offline } = catalog::load()?;
    let command = match cli.command {
        Some(command) => command,
        None if !terminal => Cmd::List,
        None => {
            let card = if options.is_given() { options.find()? } else { None };
            ui::run(
                Catalog { entries: all, offline },
                ui::Options {
                    card,
                    card_path: options.card_path()?,
                    folder: options.local_folder()?,
                    sort: options.sort,
                    reverse: options.reverse,
                    installed_only: options.installed,
                    search: options.search.clone(),
                    yes: options.yes,
                },
            );
            return Ok(true);
        }
    };
    if offline {
        eprintln!("You're offline: this uses the last saved catalog.");
    }
    let mut changed = None;
    let ok = match command {
        Cmd::List => {
            print_list(&all, options, options.find()?.as_ref());
            true
        }
        Cmd::Check => {
            print_check(&all, &options.destination()?);
            true
        }
        Cmd::Install { names } => {
            let list = find_all(&all, &names)?;
            let mut card = options.destination()?;
            let ok = install_all(&list, &mut card, options.yes);
            changed = Some(card);
            ok
        }
        Cmd::Update { names } => {
            let wanted: Vec<&Fx> = if names.is_empty() { all.iter().collect() } else { find_all(&all, &names)? };
            let mut card = options.destination()?;
            let scanned = card.scan();
            let list: Vec<&Fx> =
                wanted.into_iter().filter(|fx| status(fx, &card, &scanned).state == State::Update).collect();
            if list.is_empty() {
                println!("Everything installed is up to date.");
            }
            let ok = install_all(&list, &mut card, options.yes);
            changed = Some(card);
            ok
        }
        Cmd::Remove { names } => {
            let list = find_all(&all, &names)?;
            let mut card = options.destination()?;
            let mut ok = true;
            for fx in list {
                let gone = card.uninstall(&fx.id)?;
                if gone.is_empty() {
                    println!("{} wasn't installed by this tool.", fx.name);
                    ok = false;
                } else {
                    println!("Removed {}", gone.join(", "));
                }
            }
            changed = Some(card);
            ok
        }
    };
    if let Some(card) = changed.filter(|c| c.kind == Kind::Card) {
        println!("\nEject {} before you pull the card out.", card.root.display());
    }
    Ok(ok)
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("{}", paint("31", &format!("{err:#}")));
            ExitCode::FAILURE
        }
    }
}
