//! The files of this machine as a network drive, for File Explorer or Finder on another one. Those speak SMB, which
//! travels inside a stream.

use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, bail};
use async_trait::async_trait;
use ignore::WalkBuilder;
use notify::{EventKind, RecursiveMode, Watcher, event::ModifyKind};
use smb_server::{
    BackendCapabilities, Bytes, DirChange, DirChangeKind, DirEntry, DirWatch, Ea, FileInfo, FileTimes, Handle,
    LocalFsBackend, OpenAction, OpenIntent, OpenOptions, Share, ShareBackend, SmbError, SmbPath, SmbResult, SmbServer,
    StreamInfo, StreamName, VolumeInfo,
};
use tokio::{sync::mpsc, task::block_in_place, time::sleep};

use crate::{
    config::{Access, Config, Right, Scope, holds_private, home, is_elsewhere, resolve},
    net::Id,
    node::{blocking, connect, one_line},
    person::Person,
    run::Stop,
    wire::{Stream, reply},
};

/// The name in the login. Only the password, which the caller makes up, keeps other programs of this machine out.
pub const USER: &str = "reach";
/// What Finder and File Explorer write into every folder that someone looks at. It is thrown away.
const CLUTTER: [&str; 2] = [".DS_Store", "Thumbs.db"];
/// FILE_ATTRIBUTE_HIDDEN and FILE_ATTRIBUTE_SYSTEM of Windows. File Explorer can show hidden files and still leave out
/// those that have both.
const HIDDEN: u32 = 2;
const SYSTEM: u32 = 4;
/// How long a change of rights or mode takes to reach files that are open.
const RECHECK: Duration = Duration::from_secs(10);

/// The machine that looks at the files here.
pub struct Guest {
    pub person: Arc<Person>,
    pub scope: Scope,
    pub id: Id,
    pub name: String,
    /// When these change, the drive is connected again.
    pub access: Access,
}

impl Guest {
    fn may(&self, right: Right, path: &Path) -> SmbResult<()> {
        let allowed = self.access.path(right, &path.to_string_lossy());
        allowed.map(drop).map_err(|_| SmbError::AccessDenied)
    }

    /// The same, without another look at the disk where `find` had one.
    fn may_at(&self, right: Right, found: &Found) -> SmbResult<()> {
        let Some(real) = &found.real else { return self.may(right, &found.full) };
        let allowed = self.access.check_start(right, &found.full);
        allowed.and_then(|_| self.access.check_real(right, &found.full, real)).map_err(|_| SmbError::AccessDenied)
    }

    async fn asks(&self, what: &str) -> SmbResult<()> {
        self.person.allows_files(self.id, &self.name, what).await.map_err(|_| SmbError::AccessDenied)
    }
}

/// Serves one connection of the caller's system, for a drive with the name `share`.
pub async fn serve(guest: Guest, share: &str, password: &str, stream: &mut Stream) -> Result<()> {
    let writes = guest.access.check(Right::Write).is_ok();
    let access = if writes { smb_server::Access::ReadWrite } else { smb_server::Access::Read };
    let drive = match Drive::new(guest, writes).await {
        Ok(drive) => Arc::new(drive),
        Err(e) => return reply::<(), _>(&mut stream.w, Err(e)).await,
    };
    let changed = async {
        let Guest { scope, id, access, .. } = &drive.guest;
        let same = |config: Config| {
            let now = config.peer(*id).map(|(_, peer)| config.access(*scope, peer));
            now.is_some_and(|now| [Right::Read, Right::Write].iter().all(|r| now.folders(*r).eq(access.folders(*r))))
        };
        while scope.load().is_ok_and(same) {
            sleep(RECHECK).await;
        }
    };
    // With leases, the other system would keep what it has read and miss what changes here.
    let share = Share::new(share, Shared(drive.clone())).user(USER, access).leases(false).durable_handles(false);
    let server = SmbServer::builder().listen(([127, 0, 0, 1], 0).into()).user(USER, password).share(share).build()?;
    let at = server.bind().await?;
    let stop = server.shutdown_handle();
    let _stop = Stop(Some(move || stop.shutdown()));
    tokio::spawn(server.serve());
    tokio::select! {
        done = connect("127.0.0.1", at.port(), stream) => done,
        // The caller's system connects again, with the new ones.
        () = changed => Ok(()),
    }
}

/// A folder at the top of the drive.
struct Place {
    name: String,
    root: PathBuf,
    /// The same without links on the way.
    real: PathBuf,
    /// Open only while it is used, so that a disk can be ejected and a folder renamed.
    files: Mutex<Weak<LocalFsBackend>>,
    writes: bool,
    /// Keeps the numbers of its files apart from those of another place, which can be on another disk.
    salt: u64,
}

impl Place {
    fn new(name: String, root: PathBuf, real: PathBuf, writes: bool) -> Place {
        let mut salt = DefaultHasher::new();
        real.hash(&mut salt);
        Place { name, root, real, files: Mutex::default(), writes, salt: salt.finish() }
    }

    async fn files(self: &Arc<Self>) -> SmbResult<Arc<LocalFsBackend>> {
        let open = self.files.lock().unwrap().upgrade();
        if let Some(files) = open {
            return Ok(files);
        }
        let place = self.clone();
        let opened = blocking(move || {
            let files = LocalFsBackend::new(&place.real)?;
            // On Linux, one that can write leaves a folder behind.
            let files = Arc::new(if place.writes { files } else { files.read_only() });
            let mut open = place.files.lock().unwrap();
            Ok(open.upgrade().unwrap_or_else(|| {
                *open = Arc::downgrade(&files);
                files
            }))
        });
        let files = opened.await.map_err(|_| SmbError::NotFound)?;
        // Else a copy of many files opens it again for each.
        let held = files.clone();
        tokio::spawn(async {
            sleep(Duration::from_secs(5)).await;
            drop(held);
        });
        Ok(files)
    }
}

/// Those of `before` can be in use, so they stay.
fn places(guest: &Guest, before: &[Arc<Place>], writes: bool) -> Result<Vec<Arc<Place>>> {
    let real = |(name, root): (String, PathBuf)| Some((root.canonicalize().ok()?, name, root));
    let mut all: Vec<_> = guest.access.places()?.into_iter().filter_map(real).collect();
    all.sort_by_key(|(real, ..)| real.components().count());
    let mut places = Vec::<Arc<Place>>::new();
    for (real, name, root) in all {
        // Only one way leads to a file. A Mac that moves one onto itself by another way deletes it.
        if !places.iter().any(|place| real.starts_with(&place.real)) {
            let same = before.iter().find(|place| place.real == real && place.name == name).cloned();
            places.push(same.unwrap_or_else(|| Arc::new(Place::new(name, root, real, writes))));
        }
    }
    Ok(places)
}

fn within(folder: &Path, path: &Path) -> Option<SmbPath> {
    let mut names = path.strip_prefix(folder).ok()?.iter();
    names.try_fold(SmbPath::root(), |inner, name| inner.join(name.to_str()?).ok())
}

struct Drive {
    guest: Guest,
    writes: bool,
    can: BackendCapabilities,
    places: Mutex<Vec<Arc<Place>>>,
    /// The name and number of each place at the last look, and since when they are these.
    seen: Mutex<(Vec<(String, u64)>, SystemTime)>,
    room: Mutex<Option<(Instant, VolumeInfo)>>,
    /// What it did last, for the log.
    last: Mutex<String>,
}

/// Where a path of the drive leads.
struct Found {
    /// The path on this machine.
    full: PathBuf,
    /// Its real location, if there is no link in it.
    real: Option<PathBuf>,
    /// The same in its place. None for a link to nothing, to what the caller may not see, or back to where it is.
    at: Option<(Arc<Place>, SmbPath)>,
    /// Whether it is a link itself, and whether one is on the way.
    link: bool,
    through: bool,
}

impl Found {
    /// What needs the `write` right to remove or move it. A link is a part of the folder it is in.
    fn holder(&self) -> &Path {
        self.full.parent().filter(|_| self.link).unwrap_or(&self.full)
    }
}

fn is_link(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|there| there.is_symlink())
}

/// Whether a link is somewhere in it, or it cannot tell.
fn holds_link(path: &Path) -> bool {
    let is = |kind: Option<fs::FileType>| kind.is_none_or(|kind| kind.is_symlink());
    WalkBuilder::new(path)
        .standard_filters(false)
        .build()
        .any(|entry| entry.map_or(true, |entry| is(entry.file_type())))
}

/// How to mark what the file manager of a Mac or Linux leaves out of this folder: only where someone starts to look
/// around, since Windows shows names with a dot in a project as well.
fn mark_in(folder: &Path) -> u32 {
    match folder.parent() {
        None if cfg!(unix) => HIDDEN | SYSTEM,
        Some(_) if cfg!(unix) && home().is_ok_and(|home| folder == home) => HIDDEN,
        _ => 0,
    }
}

/// Whether a Mac marks it as hidden, such as its system folders.
fn is_marked(_path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    return _path
        .symlink_metadata()
        .is_ok_and(|there| std::os::macos::fs::MetadataExt::st_flags(&there) & libc::UF_HIDDEN != 0);
    #[cfg(not(target_os = "macos"))]
    false
}

fn is_clutter(path: &SmbPath) -> bool {
    path.file_name().is_some_and(|name| CLUTTER.contains(&name))
}

fn describe(what: &str, path: &Path) -> String {
    one_line(&format!("{what} files in {}", path.parent().unwrap_or(path).display()))
}

impl Drive {
    async fn new(guest: Guest, writes: bool) -> Result<Drive> {
        let looked = blocking(move || {
            let places = places(&guest, &[], writes)?;
            Ok((guest, places))
        });
        let (guest, places) = looked.await?;
        for place in &places {
            if let Ok(files) = place.files().await {
                let mut can = files.capabilities();
                can.block_cloning = false;
                let (places, seen) = (Mutex::new(places), Mutex::new((Vec::new(), SystemTime::now())));
                return Ok(Drive { guest, writes, can, places, seen, room: Mutex::default(), last: Mutex::default() });
            }
        }
        bail!("none of your folders is there")
    }

    /// None for a top that lists the places. `follow` says whether to go on to where the last name leads, if that is a
    /// link.
    fn find(&self, path: &SmbPath, follow: bool) -> SmbResult<Option<Found>> {
        // As in `resolve`.
        block_in_place(|| self.look_up(path, follow))
    }

    fn look_up(&self, path: &SmbPath, follow: bool) -> SmbResult<Option<Found>> {
        let places = self.places.lock().unwrap().clone();
        let (place, rest) = match (&*places, path.components()) {
            ([disk], names) if disk.name.is_empty() => (disk, names),
            (_, []) => return Ok(None),
            (_, [first, rest @ ..]) => {
                let place = places.iter().find(|place| place.name.eq_ignore_ascii_case(first));
                (place.ok_or(if rest.is_empty() { SmbError::NotFound } else { SmbError::PathNotFound })?, rest)
            }
        };
        // Windows leaves these out of a path, but the library opens the name as it is.
        if cfg!(windows) && rest.iter().any(|name| name.ends_with(['.', ' '])) {
            return Err(SmbError::AccessDenied);
        }
        let inner = rest.iter().try_fold(SmbPath::root(), |inner, name| inner.join(name))?;
        // Most paths have no link in them, and one look at the whole is faster than one at each name.
        let whole = place.root.join(PathBuf::from_iter(rest));
        if is_elsewhere(&whole) {
            return Err(SmbError::AccessDenied);
        }
        let real = resolve(&whole).ok().filter(|real| *real == place.real.join(PathBuf::from_iter(rest)));
        if real.is_some() {
            return Ok(Some(Found {
                full: whole,
                real,
                at: Some((place.clone(), inner)),
                link: false,
                through: false,
            }));
        }
        let (mut full, mut link, mut through, mut back) = (place.root.clone(), false, false, false);
        let mut holders = Vec::new();
        for name in rest {
            if back {
                return Err(SmbError::PathNotFound);
            }
            full.push(name);
            (link, through) = (is_link(&full), link || through);
            if link {
                holders.extend(full.parent().and_then(|holder| holder.canonicalize().ok()));
                // A copy or a search would go around in it.
                back = full.canonicalize().is_ok_and(|to| holders.iter().any(|holder| holder.starts_with(&to)));
            }
        }
        if !link && !through {
            return Ok(Some(Found { full, real: None, at: Some((place.clone(), inner)), link, through }));
        }
        let leads = if !link || !follow {
            full.parent().and_then(|holder| Some(holder.canonicalize().ok()?.join(full.file_name()?)))
        } else if back || self.guest.may(Right::Read, &full).is_err() {
            None
        } else {
            full.canonicalize().ok()
        };
        // `LocalFsBackend` takes no link that has a full path or leaves its folder.
        let on = |real: &Path| places.iter().find_map(|place| Some((place.clone(), within(&place.real, real)?)));
        Ok(Some(Found { at: leads.and_then(|real| on(&real)), full, real: None, link, through }))
    }

    /// Something to remove or to move, which the places are not.
    fn movable(&self, path: &SmbPath) -> SmbResult<Found> {
        let found =
            self.find(path, false)?.filter(|found| !self.is_place(&found.full)).ok_or(SmbError::AccessDenied)?;
        self.guest.may(Right::Write, found.holder())?;
        if holds_private(&found.full) { Err(SmbError::AccessDenied) } else { Ok(found) }
    }

    fn is_place(&self, path: &Path) -> bool {
        self.places.lock().unwrap().iter().any(|place| place.root == path)
    }

    async fn change(&self, what: &str) -> SmbResult<()> {
        let before = std::mem::replace(&mut *self.last.lock().unwrap(), what.into());
        if before != what {
            self.guest.scope.log(&format!("{}  {what}", self.guest.name));
        }
        self.guest.asks(what).await
    }
}

struct Shared(Arc<Drive>);

impl Shared {
    async fn top(&self) -> SmbResult<Made> {
        let drive = self.0.clone();
        let looked = blocking(move || {
            let before = drive.places.lock().unwrap().clone();
            let now = places(&drive.guest, &before, drive.writes)?;
            *drive.places.lock().unwrap() = now.clone();
            Ok(now)
        });
        let mut inside = Vec::new();
        for place in looked.await.map_err(|_| SmbError::AccessDenied)? {
            let look = async {
                let files = place.files().await?;
                files.open(&SmbPath::root(), OpenOptions::default()).await?.0.stat().await
            };
            match look.await {
                Ok(mut info) => {
                    (info.name, info.file_index) = (place.name.clone(), salted(info.file_index, place.salt));
                    // Windows says of each disk that it is hidden.
                    info.file_attributes = 0;
                    inside.push(DirEntry { info });
                }
                // A disk that comes back has to be opened anew.
                Err(_) => *place.files.lock().unwrap() = Weak::new(),
            }
        }
        let mut seen = self.0.seen.lock().unwrap();
        let now = inside.iter().map(|DirEntry { info }| (info.name.clone(), info.file_index)).collect();
        // With a new date, a Mac asks for all of it again.
        if seen.0 != now {
            *seen = (now, SystemTime::now());
        }
        Ok(Made { inside, ..Made::new("", true, seen.1) })
    }

    /// The caller cannot tell a link from a folder: when it deletes one, it first deletes all that it finds inside.
    async fn delete(&self, path: &SmbPath) -> SmbResult<Found> {
        let found = self.0.movable(path)?;
        if found.through {
            return Err(SmbError::AccessDenied);
        }
        self.0.change(&describe("delete", &found.full)).await?;
        Ok(found)
    }

    async fn change_streams(&self, path: &SmbPath) -> SmbResult<(Arc<Place>, SmbPath)> {
        let found = self.0.find(path, true)?.ok_or(SmbError::AccessDenied)?;
        self.0.guest.may(Right::Write, &found.full)?;
        self.0.change(&describe("write", &found.full)).await?;
        found.at.ok_or(SmbError::AccessDenied)
    }
}

#[async_trait]
impl ShareBackend for Shared {
    async fn open(&self, path: &SmbPath, opts: OpenOptions) -> SmbResult<(Box<dyn Handle>, OpenAction)> {
        let Shared(drive) = self;
        let makes = opts.intent != OpenIntent::Open;
        let found = drive.find(path, true).map_err(|e| if makes { SmbError::AccessDenied } else { e })?;
        let Some(found) = found else { return Ok((Box::new(self.top().await?), OpenAction::Opened)) };
        let there = block_in_place(|| found.full.symlink_metadata());
        let makes = makes && (opts.intent != OpenIntent::OpenOrCreate || there.is_err());
        let writes = makes || opts.write;
        if opts.delete_on_close {
            drive.guest.may(Right::Write, found.holder())?;
        }
        let Some((place, inner)) = &found.at else {
            // Such a link can only be looked at and deleted.
            let time = there.and_then(|there| there.modified()).ok().filter(|_| found.link && !writes);
            let time = time.ok_or(SmbError::AccessDenied)?;
            let folder = block_in_place(|| found.full.is_dir());
            if folder && opts.non_directory || !folder && opts.directory {
                return Err(if folder { SmbError::IsDirectory } else { SmbError::NotADirectory });
            }
            let made = Made::new(path.file_name().unwrap_or_default(), folder, time);
            return Ok((Box::new(made), OpenAction::Opened));
        };
        drive.guest.may_at(Right::Read, &found)?;
        if writes || opts.write_attributes {
            drive.guest.may_at(Right::Write, &found)?;
        }
        // Robocopy sets the attributes of a file that it just wrote, and tries it for ever.
        let drops = writes || opts.write_attributes && there.is_err();
        if drops && is_clutter(path) && !opts.directory {
            let action = match (there.is_ok(), opts.intent) {
                (true, OpenIntent::Create) => return Err(SmbError::Exists),
                (false, OpenIntent::Truncate) => return Err(SmbError::NotFound),
                (_, OpenIntent::Open) | (true, OpenIntent::OpenOrCreate) => OpenAction::Opened,
                (true, _) => OpenAction::Overwritten,
                (false, _) => OpenAction::Created,
            };
            return Ok((Box::new(Made::forgetful(path)), action));
        }
        if makes {
            drive.change(&describe("write", &found.full)).await?;
        }
        let files = place.files().await?;
        let (handle, action) = files.open(inner, opts).await?;
        Ok((Box::new(Opened::new(handle, files, place.salt, drive, path, &found, makes)), action))
    }

    async fn unlink(&self, path: &SmbPath) -> SmbResult<()> {
        self.unlink_open(path, 0).await
    }

    async fn unlink_open(&self, path: &SmbPath, file_index: u64) -> SmbResult<()> {
        let found = self.delete(path).await?;
        let (place, inner) = found.at.ok_or(SmbError::AccessDenied)?;
        // Of a link, the number is that of what it leads to.
        let file_index = if found.link { 0 } else { salted(file_index, place.salt) };
        place.files().await?.unlink_open(&inner, file_index).await
    }

    async fn rename(&self, from: &SmbPath, to: &SmbPath, replace_if_exists: bool) -> SmbResult<()> {
        let (source, target) = (self.0.movable(from)?, self.0.movable(to)?);
        // A Mac deletes a file that is open under such a name later, which `delete` refuses.
        let deletes = source.through && to.file_name().is_some_and(|name| name.starts_with(".smbdelete"));
        let (free, moved) = (self.0.guest.access.everywhere(Right::Write), source.full.clone());
        // A link could be put in place between the check of another path and its use.
        let looked = blocking(move || Ok(holds_link(&moved)));
        let linked = !free && (source.link || looked.await.unwrap_or(true));
        if deletes || linked {
            return Err(SmbError::AccessDenied);
        }
        let (place, from) = source.at.ok_or(SmbError::AccessDenied)?;
        let (other, to) = target.at.ok_or(SmbError::AccessDenied)?;
        if place.real != other.real {
            return Err(SmbError::NotSameDevice);
        }
        let what = match (source.full.parent(), target.full.parent()) {
            (Some(a), Some(b)) if a != b => one_line(&format!("move files from {} to {}", a.display(), b.display())),
            _ => describe("rename", &source.full),
        };
        self.0.change(&what).await?;
        place.files().await?.rename(&from, &to, replace_if_exists).await
    }

    fn capabilities(&self) -> BackendCapabilities {
        self.0.can
    }

    /// That of the disk with the most room, since the caller has to believe that something fits before it tries.
    async fn volume_info(&self) -> SmbResult<VolumeInfo> {
        // Asked for with every open.
        if let Some((at, info)) = &*self.0.room.lock().unwrap()
            && at.elapsed() < Duration::from_secs(5)
        {
            return Ok(info.clone());
        }
        let places = self.0.places.lock().unwrap().clone();
        let (mut most, mut serial) = (None, None);
        for place in places {
            let look = async { place.files().await?.volume_info().await };
            let Ok(mut info) = look.await else { continue };
            let unit = u64::from(info.sectors_per_allocation_unit) * u64::from(info.bytes_per_sector);
            let free = info.caller_available_allocation_units.saturating_mul(unit);
            // The caller's system would take another number for another drive.
            (info.serial_number, info.label) = (*serial.get_or_insert(info.serial_number), None);
            if most.as_ref().is_none_or(|(before, _)| free > *before) {
                most = Some((free, info));
            }
        }
        let (_, info) = most.ok_or(SmbError::NotFound)?;
        *self.0.room.lock().unwrap() = Some((Instant::now(), info.clone()));
        Ok(info)
    }

    async fn open_stream(
        &self,
        file: Box<dyn Handle>,
        path: &SmbPath,
        stream: &StreamName,
        opts: OpenOptions,
    ) -> SmbResult<(Box<dyn Handle>, OpenAction)> {
        file.close().await?;
        let Shared(drive) = self;
        let found = drive.find(path, true)?.ok_or(SmbError::NotSupported)?;
        let makes = opts.intent != OpenIntent::Open;
        let Some((place, inner)) = &found.at else {
            return Err(if makes { SmbError::AccessDenied } else { SmbError::NotFound });
        };
        if makes || opts.write || opts.write_attributes {
            drive.guest.may(Right::Write, &found.full)?;
        }
        let files = place.files().await?;
        // Those of exFAT and FAT32 have none, which is no reason to refuse a file. But a resource fork is a part of it.
        let has_streams = files.capabilities().named_streams;
        let drops = is_clutter(path) || !has_streams && stream.as_str() != "AFP_Resource";
        if drops && (makes || opts.write) {
            return Ok((Box::new(Made::forgetful(path)), OpenAction::Created));
        }
        if !has_streams {
            return Err(if makes { SmbError::NotSupported } else { SmbError::NotFound });
        }
        if makes {
            drive.change(&describe("write", &found.full)).await?;
        }
        let (file, _) = files.open(inner, OpenOptions::default()).await?;
        let (handle, action) = files.open_stream(file, inner, stream, opts).await?;
        Ok((Box::new(Opened::new(handle, files, place.salt, drive, path, &found, makes)), action))
    }

    async fn remove_stream(&self, path: &SmbPath, file_index: u64, stream: &StreamName) -> SmbResult<()> {
        let (place, inner) = self.change_streams(path).await?;
        place.files().await?.remove_stream(&inner, salted(file_index, place.salt), stream).await
    }

    async fn rename_stream(
        &self,
        path: &SmbPath,
        file_index: u64,
        from: Option<&StreamName>,
        to: Option<&StreamName>,
        replace_if_exists: bool,
    ) -> SmbResult<()> {
        let (place, inner) = self.change_streams(path).await?;
        let file_index = salted(file_index, place.salt);
        place.files().await?.rename_stream(&inner, file_index, from, to, replace_if_exists).await
    }
}

/// 0 stands for a file without a number.
fn salted(file_index: u64, salt: u64) -> u64 {
    if file_index == 0 { 0 } else { file_index ^ salt }
}

/// What is on no disk: a top that lists the places, a link that leads nowhere, or a file that is thrown away. It has no
/// number, and after the first one a Mac tells files apart by path. By number, it takes two hard links for one file and
/// deletes the wrong one.
struct Made {
    info: FileInfo,
    inside: Vec<DirEntry>,
    /// How much was written to it, if it takes that.
    taken: Option<AtomicU64>,
}

impl Made {
    fn new(name: &str, is_directory: bool, time: SystemTime) -> Made {
        // Windows counts in steps of 100 ns since 1601.
        let since = time.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() / 100;
        let time = since as u64 + 116_444_736_000_000_000;
        let mut info = FileInfo::new(name);
        info.is_directory = is_directory;
        (info.creation_time, info.last_access_time) = (time, time);
        (info.last_write_time, info.change_time) = (time, time);
        Made { info, inside: Vec::new(), taken: None }
    }

    fn forgetful(path: &SmbPath) -> Made {
        let made = Made::new(path.file_name().unwrap_or_default(), false, SystemTime::now());
        Made { taken: Some(AtomicU64::new(0)), ..made }
    }

    fn taken(&self) -> SmbResult<&AtomicU64> {
        self.taken.as_ref().ok_or(SmbError::AccessDenied)
    }
}

#[async_trait]
impl Handle for Made {
    async fn read(&self, _: u64, _: u32) -> SmbResult<Bytes> {
        if self.info.is_directory { Err(SmbError::IsDirectory) } else { Ok(Bytes::new()) }
    }
    async fn write(&self, offset: u64, data: &[u8]) -> SmbResult<u32> {
        self.taken()?.fetch_max(offset + data.len() as u64, Ordering::Relaxed);
        Ok(data.len() as u32)
    }
    async fn flush(&self) -> SmbResult<()> {
        Ok(())
    }
    async fn stat(&self) -> SmbResult<FileInfo> {
        let mut info = self.info.clone();
        info.end_of_file = self.taken.as_ref().map_or(0, |taken| taken.load(Ordering::Relaxed));
        Ok(info)
    }
    async fn set_times(&self, _: FileTimes) -> SmbResult<()> {
        self.taken().map(drop)
    }
    async fn set_attributes(&self, _: u32) -> SmbResult<()> {
        self.taken().map(drop)
    }
    async fn truncate(&self, len: u64) -> SmbResult<()> {
        self.taken()?.store(len, Ordering::Relaxed);
        Ok(())
    }
    async fn list_dir(&self, pattern: Option<&str>) -> SmbResult<Vec<DirEntry>> {
        let fits = |name: &str| pattern.is_none_or(|p| p.contains(['*', '<']) || p.eq_ignore_ascii_case(name));
        Ok(self.inside.iter().filter(|place| fits(&place.info.name)).cloned().collect())
    }
    async fn close(self: Box<Self>) -> SmbResult<()> {
        Ok(())
    }
}

/// A file or folder that asks the person before it changes.
struct Opened {
    inner: Box<dyn Handle>,
    /// Keeps it open.
    _files: Arc<LocalFsBackend>,
    drive: Arc<Drive>,
    path: SmbPath,
    full: PathBuf,
    salt: u64,
    mark: u32,
    /// Whether it is a link or was reached through one.
    linked: bool,
    /// When it was last allowed to change.
    allowed: Mutex<Option<Instant>>,
}

impl Opened {
    fn new(
        inner: Box<dyn Handle>,
        files: Arc<LocalFsBackend>,
        salt: u64,
        drive: &Arc<Drive>,
        path: &SmbPath,
        found: &Found,
        allowed: bool,
    ) -> Opened {
        let linked = found.link || found.through;
        // The link can lead elsewhere by the time of a change.
        let real = if linked { resolve(&found.full).ok() } else { None };
        Opened {
            inner,
            _files: files,
            drive: drive.clone(),
            path: path.clone(),
            full: real.unwrap_or_else(|| found.full.clone()),
            salt,
            mark: found.full.parent().map(mark_in).filter(|mark| *mark != 0 && is_marked(&found.full)).unwrap_or(0),
            linked,
            allowed: Mutex::new(allowed.then(Instant::now)),
        }
    }

    async fn change(&self) -> SmbResult<()> {
        let before = *self.allowed.lock().unwrap();
        if before.is_none_or(|at| at.elapsed() > RECHECK) {
            // `open` does not hear of every kind of change.
            self.drive.guest.may(Right::Write, &self.full)?;
            let what = describe("write", &self.full);
            if before.is_none() {
                self.drive.change(&what).await?;
            } else {
                self.drive.guest.asks(&what).await?;
            }
            *self.allowed.lock().unwrap() = Some(Instant::now());
        }
        Ok(())
    }

    /// Adds what the library does not know to a list of this folder.
    fn complete(&self, all: &mut [DirEntry]) {
        let mark = mark_in(&self.full);
        for DirEntry { info } in all {
            info.file_index = salted(info.file_index, self.salt);
            let full = self.full.join(&info.name);
            // `stat` does not say it of a name with a dot, since nothing can write over a file that is hidden.
            if [".DS_Store", ".localized"].contains(&&*info.name) {
                info.file_attributes |= HIDDEN | SYSTEM;
            } else if mark != 0 && (info.name.starts_with('.') || is_marked(&full)) {
                info.file_attributes |= mark;
            }
            // The disk lists a link as an empty file, and only that of a Mac or Linux says that it is one.
            let empty = !info.is_directory && info.end_of_file == 0;
            if !info.unix_mode.map_or(empty, |mode| mode & 0o170000 == 0o120000) || !is_link(&full) {
                continue;
            }
            let found = self.path.join(&info.name).and_then(|path| self.drive.find(&path, true));
            let leads = found.is_ok_and(|found| found.is_some_and(|found| found.at.is_some()));
            let there = full.metadata().ok();
            info.is_directory = there.as_ref().is_some_and(|there| there.is_dir());
            info.end_of_file = there.as_ref().filter(|_| leads).map_or(0, |there| there.len());
            #[cfg(unix)]
            (info.unix_mode = Some(there.map_or(0o100644, |there| std::os::unix::fs::MetadataExt::mode(&there))));
        }
    }
}

#[async_trait]
impl Handle for Opened {
    async fn read(&self, offset: u64, len: u32) -> SmbResult<Bytes> {
        self.inner.read(offset, len).await
    }
    async fn write(&self, offset: u64, data: &[u8]) -> SmbResult<u32> {
        self.change().await?;
        self.inner.write(offset, data).await
    }
    async fn write_owned(&self, offset: u64, data: Vec<u8>) -> SmbResult<u32> {
        self.change().await?;
        self.inner.write_owned(offset, data).await
    }
    async fn flush(&self) -> SmbResult<()> {
        self.inner.flush().await
    }
    async fn stat(&self) -> SmbResult<FileInfo> {
        let mut info = self.inner.stat().await?;
        info.file_index = salted(info.file_index, self.salt);
        if self.drive.is_place(&self.full) {
            // The top of a whole disk has no number, for the reason given at `Made`.
            (info.file_index, info.file_attributes) = (0, 0);
        } else {
            info.file_attributes |= self.mark;
        }
        Ok(info)
    }
    async fn set_times(&self, times: FileTimes) -> SmbResult<()> {
        self.change().await?;
        self.inner.set_times(times).await
    }
    async fn set_attributes(&self, attributes: u32) -> SmbResult<()> {
        self.change().await?;
        self.inner.set_attributes(attributes).await
    }
    async fn truncate(&self, len: u64) -> SmbResult<()> {
        self.change().await?;
        self.inner.truncate(len).await
    }
    async fn list_dir(&self, pattern: Option<&str>) -> SmbResult<Vec<DirEntry>> {
        self.list_dir_sized(pattern, true).await
    }
    async fn list_dir_sized(&self, pattern: Option<&str>, ea_size: bool) -> SmbResult<Vec<DirEntry>> {
        let mut all = self.inner.list_dir_sized(pattern, ea_size).await?;
        // Neither Windows nor a Mac can ask for these.
        all.retain(|entry| !entry.info.name.ends_with(['.', ' ']));
        block_in_place(|| self.complete(&mut all));
        Ok(all)
    }
    async fn close(self: Box<Self>) -> SmbResult<()> {
        self.inner.close().await
    }
    async fn link_count(&self) -> SmbResult<u32> {
        self.inner.link_count().await
    }
    async fn dir_is_empty(&self) -> SmbResult<bool> {
        // Deleting a link leaves what it leads to.
        if self.linked { Ok(true) } else { self.inner.dir_is_empty().await }
    }
    async fn watch(&self) -> SmbResult<Option<Box<dyn DirWatch>>> {
        Ok(match self.inner.watch().await? {
            Some(watch) => Some(watch),
            None => watch(&self.full).ok().map(|changes| Box::new(changes) as Box<dyn DirWatch>),
        })
    }
    async fn streams(&self) -> SmbResult<Vec<StreamInfo>> {
        match self.inner.streams().await {
            Err(SmbError::NotSupported) => Ok(Vec::new()),
            streams => streams,
        }
    }
    async fn peek_streams(
        &self,
        entries: &[(&str, &[(StreamName, u32)])],
    ) -> SmbResult<Vec<Vec<Option<(u64, Bytes)>>>> {
        self.inner.peek_streams(entries).await
    }
    async fn eas(&self) -> SmbResult<Vec<Ea>> {
        self.inner.eas().await
    }
    async fn set_eas(&self, eas: &[Ea]) -> SmbResult<()> {
        self.change().await?;
        self.inner.set_eas(eas).await
    }
}

/// What anyone changes in a folder, so that an open window there shows it.
struct Changes {
    seen: mpsc::UnboundedReceiver<Vec<DirChange>>,
    _watcher: notify::RecommendedWatcher,
}

#[async_trait]
impl DirWatch for Changes {
    async fn next(&mut self) -> Option<Vec<DirChange>> {
        self.seen.recv().await
    }
}

fn watch(folder: &Path) -> Result<Changes> {
    // macOS reports real paths.
    let folder = folder.canonicalize()?;
    let (tell, seen) = mpsc::unbounded_channel();
    let within = folder.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(event) = event else { return };
        if event.need_rescan() {
            let _ = tell.send(vec![DirChange::new("", DirChangeKind::Lost, false)]);
        }
        let change = |path: &PathBuf| {
            let there = path.symlink_metadata();
            let kind = match event.kind {
                _ if there.is_err() => DirChangeKind::Removed,
                EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_)) => DirChangeKind::Added,
                _ => DirChangeKind::Modified,
            };
            let name = path.file_name().filter(|_| path.parent() == Some(&within))?.to_str()?;
            Some(DirChange::new(name, kind, there.is_ok_and(|m| m.is_dir())))
        };
        let changes: Vec<_> = event.paths.iter().filter_map(change).collect();
        if !changes.is_empty() {
            let _ = tell.send(changes);
        }
    })?;
    watcher.watch(&folder, RecursiveMode::NonRecursive)?;
    Ok(Changes { seen, _watcher: watcher })
}
