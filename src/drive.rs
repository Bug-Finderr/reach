//! The files of this machine as a network drive, for File Explorer or Finder on another one. Those speak SMB, which
//! travels inside a stream.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use notify::{EventKind, RecursiveMode, Watcher, event::ModifyKind};
use smb_server::{
    BackendCapabilities, Bytes, DirChange, DirChangeKind, DirEntry, DirWatch, Ea, FileInfo, FileTimes, Handle,
    LocalFsBackend, OpenAction, OpenIntent, OpenOptions, Share, ShareBackend, SmbError, SmbPath, SmbResult, SmbServer,
    StreamInfo, StreamName, VolumeInfo,
};
use tokio::sync::{OnceCell, mpsc};

use crate::{
    config::{Access, Right, Scope, holds_private},
    net::Id,
    node::{blocking, connect, one_line},
    person::Person,
    run::Stop,
    wire::Stream,
};

/// The name in the login, next to a password that the caller makes up. Only the caller reaches the server.
pub const USER: &str = "reach";
/// What Finder and File Explorer write into every folder that someone looks at.
const CLUTTER: [&str; 2] = [".DS_Store", "Thumbs.db"];

/// The machine that looks at the files here.
pub struct Guest {
    pub access: Access,
    pub person: Arc<Person>,
    pub scope: Scope,
    pub id: Id,
    pub name: String,
    /// What it did last, for the log.
    pub last: Mutex<String>,
}

impl Guest {
    fn may(&self, right: Right, path: &Path) -> SmbResult<()> {
        self.access.path(right, &path.to_string_lossy()).map(drop).map_err(|_| SmbError::AccessDenied)
    }

    async fn change(&self, what: &str, path: &Path) -> SmbResult<()> {
        let what = one_line(&format!("{what} files in {}", path.parent().unwrap_or(path).display()));
        if std::mem::replace(&mut *self.last.lock().unwrap(), what.clone()) != what {
            self.scope.log(&format!("{}  {what}", self.name));
        }
        self.person.allows_files(self.id, &self.name, &what).await.map_err(|_| SmbError::AccessDenied)
    }
}

/// Serves one connection of the caller's system, for a drive with the name `share`.
pub async fn serve(guest: Guest, share: &str, password: &str, stream: &mut Stream) -> Result<()> {
    let writes = guest.access.check(Right::Write).is_ok();
    let access = if writes { smb_server::Access::ReadWrite } else { smb_server::Access::Read };
    // Looking for the disks can wait for one that does not answer.
    let drive = blocking(move || Drive::new(guest)).await?;
    // With leases, the other system would keep what it has read and miss what changes here.
    let share = Share::new(share, drive).user(USER, access).leases(false).durable_handles(false);
    let server = SmbServer::builder().listen(([127, 0, 0, 1], 0).into()).user(USER, password).share(share).build()?;
    let at = server.bind().await?;
    let stop = server.shutdown_handle();
    let _stop = Stop(Some(move || stop.shutdown()));
    tokio::spawn(server.serve());
    connect("127.0.0.1", at.port(), stream).await
}

/// A folder at the top of the drive.
struct Place {
    name: String,
    root: PathBuf,
    /// The same folder, without links on the way.
    real: PathBuf,
    files: LocalFsBackend,
    /// Keeps the numbers of its files apart from those of another place, which can be on another disk.
    salt: u64,
}

struct Drive {
    places: Vec<Place>,
    guest: Arc<Guest>,
}

/// Where a path of the drive leads.
struct Found<'a> {
    place: &'a Place,
    inner: SmbPath,
    /// The path on this machine.
    full: PathBuf,
    /// Whether it is a link itself, and whether one is on the way.
    link: bool,
    through: bool,
}

fn is_link(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|there| there.is_symlink())
}

impl Drive {
    fn new(guest: Guest) -> Result<Drive> {
        let place = |(number, (name, root)): (u64, (String, PathBuf))| {
            let (real, files) = (root.canonicalize().ok()?, LocalFsBackend::new(&root).ok()?);
            Some(Place { name, root, real, files, salt: number << 56 })
        };
        let places: Vec<_> = (0..).zip(guest.access.places()?).filter_map(place).collect();
        places.first().context("none of your folders is there")?;
        Ok(Drive { places, guest: Arc::new(guest) })
    }

    /// None for the top. `follow` says whether to go on to where the last name leads, if that is a link.
    fn find(&self, path: &SmbPath, follow: bool) -> SmbResult<Option<Found<'_>>> {
        let Some((first, rest)) = path.components().split_first() else { return Ok(None) };
        let place = self.places.iter().find(|place| place.name.eq_ignore_ascii_case(first));
        let place = place.ok_or(if rest.is_empty() { SmbError::NotFound } else { SmbError::PathNotFound })?;
        let inner = rest.iter().try_fold(SmbPath::root(), |path, name| path.join(name))?;
        let (mut full, mut link, mut through) = (place.root.clone(), false, false);
        for name in rest {
            full.push(name);
            (link, through) = (is_link(&full), link || through);
        }
        // The backend takes no link that has a full path or leaves its folder.
        let real = if through || link && follow { self.real(&full, follow) } else { None };
        let (place, inner) = real.unwrap_or((place, inner));
        Ok(Some(Found { place, inner, full, link, through }))
    }

    fn real(&self, path: &Path, follow: bool) -> Option<(&Place, SmbPath)> {
        let last = || Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?));
        let real = if follow { path.canonicalize().ok() } else { None }.or_else(last)?;
        self.places.iter().find_map(|place| {
            let mut names = real.strip_prefix(&place.real).ok()?.iter();
            Some((place, names.try_fold(SmbPath::root(), |path, name| path.join(name.to_str()?).ok())?))
        })
    }

    /// Something to change, which the top is not.
    async fn change(&self, what: &str, path: &SmbPath) -> SmbResult<Found<'_>> {
        let found = self.find(path, false)?.filter(|found| !found.inner.is_root()).ok_or(SmbError::AccessDenied)?;
        self.guest.may(Right::Write, &found.full)?;
        self.guest.change(what, &found.full).await?;
        Ok(found)
    }

    /// The caller cannot tell a link from a folder: when it deletes one, it first deletes all that it finds inside.
    async fn delete(&self, path: &SmbPath) -> SmbResult<Found<'_>> {
        if self.find(path, false)?.is_none_or(|found| found.through) {
            return Err(SmbError::AccessDenied);
        }
        self.change("delete", path).await
    }

    fn opened(&self, inner: Box<dyn Handle>, found: Found, allowed: bool) -> Box<dyn Handle> {
        let (salt, path, link) = (found.place.salt, found.full, found.link);
        let allowed = OnceCell::new_with(allowed.then_some(()));
        Box::new(Opened { inner, salt, path, link, guest: self.guest.clone(), allowed })
    }
}

#[async_trait]
impl ShareBackend for Drive {
    async fn open(&self, path: &SmbPath, opts: OpenOptions) -> SmbResult<(Box<dyn Handle>, OpenAction)> {
        let makes = opts.intent != OpenIntent::Open;
        // The top holds only the places.
        let found = self.find(path, true).map_err(|e| if makes { SmbError::AccessDenied } else { e })?;
        let Some(found) = found else {
            let mut all = Vec::new();
            for place in &self.places {
                let (folder, _) = place.files.open(&SmbPath::root(), OpenOptions::default()).await?;
                let mut info = folder.stat().await?;
                (info.name, info.file_index) = (place.name.clone(), info.file_index ^ place.salt);
                all.push(DirEntry { info });
            }
            return Ok((Box::new(Top(all)), OpenAction::Opened));
        };
        let Found { place, inner, full, .. } = &found;
        self.guest.may(Right::Read, full)?;
        let makes = makes && (opts.intent != OpenIntent::OpenOrCreate || full.symlink_metadata().is_err());
        if makes || opts.write || opts.write_attributes || opts.delete_on_close {
            self.guest.may(Right::Write, full)?;
        }
        if makes {
            if path.file_name().is_some_and(|name| CLUTTER.contains(&name)) {
                return Err(SmbError::AccessDenied);
            }
            self.guest.change("write", full).await?;
        }
        let (handle, action) = place.files.open(inner, opts).await?;
        Ok((self.opened(handle, found, makes), action))
    }

    async fn unlink(&self, path: &SmbPath) -> SmbResult<()> {
        let Found { place, inner, .. } = self.delete(path).await?;
        place.files.unlink(&inner).await
    }

    async fn unlink_open(&self, path: &SmbPath, file_index: u64) -> SmbResult<()> {
        let Found { place, inner, link, .. } = self.delete(path).await?;
        // Of a link, the number is that of what it leads to.
        let file_index = if link { 0 } else { salted(file_index, place.salt) };
        place.files.unlink_open(&inner, file_index).await
    }

    async fn rename(&self, from: &SmbPath, to: &SmbPath, replace_if_exists: bool) -> SmbResult<()> {
        let target = self.find(to, false)?.ok_or(SmbError::AccessDenied)?;
        self.guest.may(Right::Write, &target.full)?;
        let source = self.change("rename", from).await?;
        if holds_private(&source.full) {
            return Err(SmbError::AccessDenied);
        }
        if !std::ptr::eq(source.place, target.place) {
            return Err(SmbError::NotSameDevice);
        }
        source.place.files.rename(&source.inner, &target.inner, replace_if_exists).await
    }

    fn capabilities(&self) -> BackendCapabilities {
        let mut can = self.places[0].files.capabilities();
        can.block_cloning = false;
        can
    }

    /// The one with the most room, since the caller has to believe that something fits before it tries.
    async fn volume_info(&self) -> SmbResult<VolumeInfo> {
        let mut most = VolumeInfo::default();
        let mut free = None;
        for place in &self.places {
            let info = place.files.volume_info().await?;
            let unit = u64::from(info.sectors_per_allocation_unit) * u64::from(info.bytes_per_sector);
            let here = Some(info.caller_available_allocation_units.saturating_mul(unit));
            if here > free {
                (most, free) = (info, here);
            }
        }
        most.label = None;
        Ok(most)
    }

    async fn open_stream(
        &self,
        file: Box<dyn Handle>,
        path: &SmbPath,
        stream: &StreamName,
        opts: OpenOptions,
    ) -> SmbResult<(Box<dyn Handle>, OpenAction)> {
        file.close().await?;
        let found = self.find(path, true)?.ok_or(SmbError::NotSupported)?;
        let Found { place, inner, full, .. } = &found;
        let makes = opts.intent != OpenIntent::Open;
        if makes || opts.write {
            self.guest.may(Right::Write, full)?;
        }
        if makes {
            self.guest.change("write", full).await?;
        }
        let (file, _) = place.files.open(inner, OpenOptions::default()).await?;
        let (handle, action) = place.files.open_stream(file, inner, stream, opts).await?;
        Ok((self.opened(handle, found, makes), action))
    }

    async fn remove_stream(&self, path: &SmbPath, file_index: u64, stream: &StreamName) -> SmbResult<()> {
        let Found { place, inner, .. } = self.change("write", path).await?;
        place.files.remove_stream(&inner, salted(file_index, place.salt), stream).await
    }

    async fn rename_stream(
        &self,
        path: &SmbPath,
        file_index: u64,
        from: Option<&StreamName>,
        to: Option<&StreamName>,
        replace_if_exists: bool,
    ) -> SmbResult<()> {
        let Found { place, inner, .. } = self.change("write", path).await?;
        place.files.rename_stream(&inner, salted(file_index, place.salt), from, to, replace_if_exists).await
    }
}

/// 0 stands for a file without a number.
fn salted(file_index: u64, salt: u64) -> u64 {
    if file_index == 0 { 0 } else { file_index ^ salt }
}

/// The top of the drive, which has only the places.
struct Top(Vec<DirEntry>);

#[async_trait]
impl Handle for Top {
    async fn read(&self, _: u64, _: u32) -> SmbResult<Bytes> {
        Err(SmbError::IsDirectory)
    }
    async fn write(&self, _: u64, _: &[u8]) -> SmbResult<u32> {
        Err(SmbError::IsDirectory)
    }
    async fn flush(&self) -> SmbResult<()> {
        Ok(())
    }
    async fn stat(&self) -> SmbResult<FileInfo> {
        let mut info = self.0[0].info.clone();
        (info.name, info.file_index) = (String::new(), 0);
        Ok(info)
    }
    async fn set_times(&self, _: FileTimes) -> SmbResult<()> {
        Err(SmbError::AccessDenied)
    }
    async fn set_attributes(&self, _: u32) -> SmbResult<()> {
        Err(SmbError::AccessDenied)
    }
    async fn truncate(&self, _: u64) -> SmbResult<()> {
        Err(SmbError::IsDirectory)
    }
    async fn list_dir(&self, pattern: Option<&str>) -> SmbResult<Vec<DirEntry>> {
        let fits = |name: &str| pattern.is_none_or(|p| p.contains(['*', '<']) || p.eq_ignore_ascii_case(name));
        Ok(self.0.iter().filter(|place| fits(&place.info.name)).cloned().collect())
    }
    async fn close(self: Box<Self>) -> SmbResult<()> {
        Ok(())
    }
}

/// A file or folder that asks the person before its first change.
struct Opened {
    inner: Box<dyn Handle>,
    salt: u64,
    path: PathBuf,
    link: bool,
    guest: Arc<Guest>,
    allowed: OnceCell<()>,
}

impl Opened {
    async fn change(&self) -> SmbResult<()> {
        self.allowed.get_or_try_init(|| self.guest.change("write", &self.path)).await.map(drop)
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
        for DirEntry { info } in &mut all {
            info.file_index = salted(info.file_index, self.salt);
            // The backend lists a link that it does not take as an empty file. Only a Mac or Linux says what is one.
            let empty = !info.is_directory && info.end_of_file == 0;
            if info.unix_mode.map_or(empty, |mode| mode & 0o170000 == 0o120000)
                && let Ok(there) = self.path.join(&info.name).metadata()
            {
                (info.is_directory, info.end_of_file) = (there.is_dir(), there.len());
                #[cfg(unix)]
                (info.unix_mode = Some(std::os::unix::fs::MetadataExt::mode(&there)));
            }
        }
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
        if self.link { Ok(true) } else { self.inner.dir_is_empty().await }
    }
    async fn watch(&self) -> SmbResult<Option<Box<dyn DirWatch>>> {
        Ok(match self.inner.watch().await? {
            Some(watch) => Some(watch),
            None => watch(&self.path).ok().map(|changes| Box::new(changes) as Box<dyn DirWatch>),
        })
    }
    async fn streams(&self) -> SmbResult<Vec<StreamInfo>> {
        self.inner.streams().await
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
