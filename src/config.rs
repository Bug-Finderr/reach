//! Who may do what here. Rights are read from disk for every request, so an edit or a removal applies at once.
//! `port`, `listen` and `cable` are read only at the start.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{IsTerminal, Write},
    net::Ipv4Addr,
    path::{Component, Path, PathBuf, Prefix},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::task::block_in_place;

use crate::net::{self, Id};

const MAX_LOG: u64 = 5 << 20;

/// Which instance this is: `User` acts as the person logged in, `System` as root or SYSTEM. Each has its own key,
/// peers and rights, so user access never leads to admin access.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    User,
    System,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Right {
    Run,
    Read,
    Write,
    /// Only seeing it. `Control` is the mouse and keyboard.
    Screen,
    Control,
    Forward,
}

/// When the person at this machine is asked first (see `person`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Before the screen is used, and before a copy moves from the cable to the network. No answer means yes
    #[default]
    Default,
    /// Also before commands and changes, and no answer to those means no
    Ask,
    /// Never
    Bypass,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&format!("{self:?}").to_lowercase())
    }
}

impl fmt::Display for Right {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&format!("{self:?}").to_lowercase())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub can: BTreeSet<Right>,
    /// Limits `read` and `write` to these folders. Empty means everywhere.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<PathBuf>,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub id: Id,
    #[serde(default)]
    pub groups: Vec<String>,
    pub port: u16,
    pub hosts: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub name: String,
    pub port: u16,
    #[serde(default = "every_address")]
    pub listen: Ipv4Addr,
    /// Whether the system instance on Windows sets up the network on a USB cable to a Mac.
    #[serde(default = "yes")]
    pub cable: bool,
    #[serde(default)]
    pub mode: Mode,
    /// Whether what is copied here can be pasted on the machines that may `control` this one, and the other way round.
    /// They have to share theirs too.
    #[serde(default)]
    pub clipboard: bool,
    /// Whether the other machines show up in File Explorer or Finder here.
    #[serde(default)]
    pub files: bool,
    #[serde(default)]
    pub groups: BTreeMap<String, Group>,
    #[serde(default)]
    pub peers: BTreeMap<String, Peer>,
}

fn every_address() -> Ipv4Addr {
    Ipv4Addr::UNSPECIFIED
}

fn yes() -> bool {
    true
}

pub struct Access {
    groups: Vec<Group>,
    /// Whether commands need a yes from the person first.
    asks: bool,
}

impl Access {
    pub fn rights(&self) -> BTreeSet<Right> {
        self.groups.iter().flat_map(|g| g.can.iter().copied()).collect()
    }

    pub fn check(&self, right: Right) -> Result<()> {
        if !self.groups.iter().any(|g| g.can.contains(&right)) {
            bail!("not allowed: this machine has not given you `{right}`");
        }
        Ok(())
    }

    /// Those of each group that gives the right. No folders in a group stand for all.
    pub fn folders(&self, right: Right) -> impl Iterator<Item = &Vec<PathBuf>> {
        self.groups.iter().filter(move |g| g.can.contains(&right)).map(|g| &g.folders)
    }

    pub fn everywhere(&self, right: Right) -> bool {
        self.folders(right).any(Vec::is_empty)
    }

    /// The folders to start from when looking around, by name. The whole disk of a Mac or Linux has none.
    pub fn places(&self) -> Result<Vec<(String, PathBuf)>> {
        if self.everywhere(Right::Read) {
            #[cfg(unix)]
            return Ok(vec![(String::new(), "/".into())]);
            #[cfg(windows)]
            return Ok(disks().map(|letter| (letter.into(), format!(r"{letter}:\").into())).collect());
        }
        let mut all = BTreeMap::new();
        for folder in self.folders(Right::Read).flatten() {
            let folder = expand(&folder.to_string_lossy())?;
            let name = folder.file_name().map_or("Disk".into(), |name| name.to_string_lossy().into_owned());
            let numbered = (2..).map(|n| format!("{name} {n}"));
            // The systems that look at these do not tell `Work` from `work`.
            let free = |name: &String| {
                all.iter().all(|(other, at): (&String, _)| !other.eq_ignore_ascii_case(name) || *at == folder)
            };
            let name = std::iter::once(name.clone()).chain(numbered).find(free).unwrap();
            all.insert(name, folder);
        }
        Ok(all.into_iter().collect())
    }

    pub fn path(&self, right: Right, path: &str) -> Result<PathBuf> {
        let path = expand(path)?;
        self.check_start(right, &path)?;
        let real = resolve(&path)?;
        self.check_real(right, &path, &real)?;
        Ok(if self.everywhere(right) { path } else { real })
    }

    /// What `path` checks before anything looks at it.
    pub fn check_start(&self, right: Right, path: &Path) -> Result<()> {
        self.check(right)?;
        // Windows sends the person's password hash to the server of any network path it looks at.
        if let Some(Component::Prefix(start)) = path.components().next()
            && !matches!(start.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            && (self.asks || self.check(Right::Run).is_err())
        {
            bail!("not allowed: {} is not on a drive of this machine", path.display());
        }
        Ok(())
    }

    /// What `path` checks once it knows the real location.
    pub fn check_real(&self, right: Right, path: &Path, real: &Path) -> Result<()> {
        if is_own(real) {
            bail!("not allowed: {} holds reach's own keys and rights, or is another machine", path.display());
        }
        let inside = |folder: &PathBuf| {
            expand(&folder.to_string_lossy()).is_ok_and(|f| f.canonicalize().is_ok_and(|f| real.starts_with(f)))
        };
        if !self.everywhere(right) && !self.folders(right).flatten().any(inside) {
            bail!("not allowed: {} is outside your folders", path.display());
        }
        Ok(())
    }
}

/// Without network drives: one whose server is away takes 20 seconds to say so.
#[cfg(windows)]
fn disks() -> impl Iterator<Item = char> {
    use windows_sys::Win32::{Storage::FileSystem::GetDriveTypeW, System::WindowsProgramming::DRIVE_REMOTE};
    ('A'..='Z').filter(|letter| {
        let root = format!(r"{letter}:\");
        unsafe { GetDriveTypeW(crate::wide(&root).as_ptr()) != DRIVE_REMOTE && Path::new(&root).is_dir() }
    })
}

/// Whether a path is inside the folder of any reach instance, of any person. The key in there would let a reader pose
/// as this machine. Or on another machine that is shown here, which gave its rights only to this one.
pub fn is_private(path: &Path) -> bool {
    is_own(&resolve(path).unwrap_or_else(|_| path.to_owned()))
}

/// Whether it is on another machine that a Mac shows. A look at it goes through this reach, and through that one.
pub fn is_elsewhere(_path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    return crate::explorer::shows(_path);
    #[cfg(not(target_os = "macos"))]
    false
}

fn is_own(real: &Path) -> bool {
    if is_elsewhere(real) {
        return true;
    }
    let own = [Scope::User, Scope::System].into_iter().filter_map(|s| s.dir().ok()?.canonicalize().ok());
    own.into_iter().any(|dir| real.starts_with(dir))
        || real.ancestors().any(|p| {
            let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            let parent = p.parent().map(name).unwrap_or_default();
            // A path can have a second form that does not start like `dir`, such as a network path to this machine.
            name(p) == "reach" && [".config", "local", "programdata", "application support"].contains(&&*parent)
        })
}

/// Whether reach's own folder is found through this folder or link, and would not be any more once that is gone.
pub fn holds_private(path: &Path) -> bool {
    let Ok(there) = path.symlink_metadata() else { return false };
    let same = |a: &Path, b: &Path| same_file::is_same_file(a, b).unwrap_or(false);
    let is = |above: &Path| {
        if !there.is_symlink() {
            return there.is_dir() && same(above, path);
        }
        let [name, other] = [above, path].map(|p| p.file_name().unwrap_or_default().to_ascii_lowercase());
        name == other && above.parent().zip(path.parent()).is_some_and(|(a, b)| same(a, b))
    };
    let own = [Scope::User, Scope::System].into_iter().filter_map(|scope| scope.dir().ok());
    own.flat_map(|dir| [dir.canonicalize().ok(), Some(dir)]).flatten().any(|dir| dir.ancestors().any(is))
}

/// The real location of a path whose last parts may not exist yet.
pub fn resolve(path: &Path) -> Result<PathBuf> {
    if is_elsewhere(path) {
        bail!("not allowed: {} is on another machine", path.display());
    }
    // A link can still lead there, and that answers only while the other tasks of this reach go on.
    block_in_place(|| locate(path))
}

fn locate(path: &Path) -> Result<PathBuf> {
    let mut missing = Vec::new();
    let mut at = path;
    loop {
        // A dangling link exists but cannot be resolved: writing to it would land wherever it points.
        if at.symlink_metadata().is_ok() {
            let mut real = at.canonicalize().with_context(|| format!("cannot open {}", at.display()))?;
            real.extend(missing.iter().rev());
            return Ok(real);
        }
        match (at.file_name(), at.parent()) {
            (Some(name), Some(parent)) => {
                missing.push(name);
                at = parent;
            }
            _ => bail!("{} does not exist", path.display()),
        }
    }
}

pub fn home() -> Result<PathBuf> {
    std::env::home_dir().filter(|h| !h.as_os_str().is_empty()).context("no home folder")
}

/// `~` and relative paths start in the home folder.
pub fn expand(path: &str) -> Result<PathBuf> {
    let rest = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => rest.trim_start_matches(['/', '\\']),
        _ => path,
    };
    Ok(home()?.join(rest))
}

impl Scope {
    pub fn dir(self) -> Result<PathBuf> {
        if let Some(dir) = std::env::var_os("REACH_DIR") {
            return Ok(PathBuf::from(dir).join(if self == Scope::System { "system" } else { "user" }));
        }
        Ok(match self {
            #[cfg(windows)]
            Scope::System => PathBuf::from(std::env::var_os("ProgramData").context("no ProgramData")?).join("reach"),
            #[cfg(target_os = "macos")]
            Scope::System => PathBuf::from("/Library/Application Support/reach"),
            #[cfg(all(unix, not(target_os = "macos")))]
            Scope::System => PathBuf::from("/etc/reach"),
            #[cfg(windows)]
            Scope::User => PathBuf::from(std::env::var_os("LOCALAPPDATA").context("no LOCALAPPDATA")?).join("reach"),
            #[cfg(unix)]
            Scope::User => home()?.join(".config/reach"),
        })
    }

    pub fn secret_key(self) -> Result<[u8; 32]> {
        let file = self.dir()?.join("key");
        match fs::read(&file) {
            Ok(bytes) => bytes.try_into().ok().with_context(|| format!("{} is damaged", file.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let key = net::random()?;
                write_private(&file, &key)?;
                Ok(key)
            }
            Err(e) => Err(e).with_context(|| format!("cannot open {}", file.display())),
        }
    }

    pub fn load(self) -> Result<Config> {
        let file = self.dir()?.join("config.toml");
        match fs::read_to_string(&file) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("cannot read {}", file.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let (port, suffix) = if self == Scope::System { (4748, "-admin") } else { (4747, "") };
                let name = clean_name(&hostname()) + suffix;
                let (groups, peers) = (BTreeMap::new(), BTreeMap::new());
                let (listen, mode) = (every_address(), Mode::default());
                let config =
                    Config { name, port, listen, cable: true, mode, clipboard: false, files: false, groups, peers };
                self.save(&config)?;
                Ok(config)
            }
            Err(e) => Err(e).with_context(|| format!("cannot open {}", file.display())),
        }
    }

    pub fn save(self, config: &Config) -> Result<()> {
        write_private(&self.dir()?.join("config.toml"), toml::to_string_pretty(config)?.as_bytes())
    }

    pub fn full(self) -> &'static str {
        if self == Scope::System { "admin" } else { "user" }
    }

    pub fn log(self, text: &str) {
        let line = format!("{}  {text}\n", jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S"));
        if std::io::stderr().is_terminal() {
            eprint!("{line}");
        }
        let Ok(file) = self.dir().map(|dir| dir.join("reach.log")) else { return };
        if file.metadata().is_ok_and(|m| m.len() > MAX_LOG) {
            let _ = fs::rename(&file, file.with_extension("old.log"));
        }
        let opened = fs::OpenOptions::new().append(true).create(true).open(file);
        let _ = opened.and_then(|mut log| log.write_all(line.as_bytes()));
    }
}

impl Config {
    pub fn group(&self, scope: Scope, name: &str) -> Result<Group> {
        if let Some(group) = self.groups.get(name) {
            return Ok(group.clone());
        }
        use Right::*;
        let can = match name {
            "view" => [Read, Screen].into(),
            _ if name == scope.full() => [Run, Read, Write, Screen, Control, Forward].into(),
            "admin" => bail!("admin access belongs to the system instance: use --system, as an administrator"),
            _ => bail!("there is no group called `{name}`"),
        };
        Ok(Group { can, folders: Vec::new() })
    }

    pub fn check_groups(&self, scope: Scope, names: &[String]) -> Result<()> {
        names.iter().try_for_each(|name| self.group(scope, name).map(drop))
    }

    pub fn peer(&self, id: Id) -> Option<(&String, &Peer)> {
        self.peers.iter().find(|(_, p)| p.id == id)
    }

    pub fn access(&self, scope: Scope, peer: &Peer) -> Access {
        let groups = peer.groups.iter().filter_map(|g| self.group(scope, g).ok()).collect();
        Access { groups, asks: self.mode == Mode::Ask }
    }

    pub fn add_peer(&mut self, name: &str, peer: Peer) -> String {
        self.peers.retain(|_, p| p.id != peer.id);
        let base = clean_name(name);
        let numbered = (2..).map(|n| format!("{base}-{n}"));
        let name = std::iter::once(base.clone()).chain(numbered).find(|n| !self.peers.contains_key(n)).unwrap();
        self.peers.insert(name.clone(), peer);
        name
    }
}

/// Keeps names easy to type and safe to print, and never a single letter, which would look like a drive.
fn clean_name(name: &str) -> String {
    let first = name.split('.').next().unwrap_or_default().to_lowercase();
    let clean: String = first.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(40).collect();
    let clean = clean.trim_matches('-');
    if clean.len() < 2 { format!("machine{clean}") } else { clean.to_owned() }
}

/// The name that finds this machine on its own network, with `.local` after it.
pub fn hostname() -> String {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) };
        String::from_utf16_lossy(&buf).trim_end_matches('\0').to_owned()
    }
    #[cfg(target_os = "macos")]
    {
        // Not `gethostname`, which some networks can set.
        let asked = std::process::Command::new("scutil").args(["--get", "LocalHostName"]).output();
        asked.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()).unwrap_or_default()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().into()
}

/// Replaces a file in one step, readable only by its owner. On Windows the folder's own permissions do that.
pub fn write_private(file: &Path, data: &[u8]) -> Result<()> {
    let dir = file.parent().context("no folder")?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let temp = file.with_extension("new");
    let _ = fs::remove_file(&temp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    let mut out = options.open(&temp).with_context(|| format!("cannot write {}", temp.display()))?;
    out.write_all(data)?;
    out.sync_all()?;
    drop(out);
    fs::rename(&temp, file).with_context(|| format!("cannot replace {}", file.display()))
}
