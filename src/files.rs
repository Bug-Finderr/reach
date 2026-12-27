//! Reading, editing and copying files. Each end of a copy runs either `send_tree` or `recv_tree`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsStr,
    fs::{self, File},
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use tokio::{
    io::AsyncWriteExt,
    runtime::Handle,
    sync::{Mutex, OwnedMutexGuard, mpsc},
    task::{JoinHandle, spawn_blocking},
};

use crate::config::is_private;
use crate::wire::{Copied, HEAD, Item, Kind, Reader, Writer, answer, head, read_head, recv, reply, send, send_json};

pub const MAX_TEXT: usize = 32 << 20;
const CHUNK: usize = 1 << 20;
const BLOCK: usize = 4 << 20;
/// A block can go a little over, by the end of its last file.
const MAX_BLOCK: usize = BLOCK + (64 << 10);
const PACKED_AT_ONCE: usize = 6;
/// A virus scanner can take 5 ms to open each new file, so many are opened at once.
const OPENED_AT_ONCE: usize = 16;
/// On Windows, making a file and moving it to its place take far longer than its content.
const WRITTEN_AT_ONCE: usize = 16;
const ENTRIES_PER_MESSAGE: usize = 5000;

pub fn list(path: &Path) -> Result<Vec<Item>> {
    let mut items = Vec::new();
    for entry in fs::read_dir(path).with_context(|| format!("cannot open {}", path.display()))? {
        let entry = entry?;
        let Ok(meta) = fs::metadata(entry.path()).or_else(|_| entry.metadata()) else { continue };
        items.push(Item {
            name: entry.file_name().to_string_lossy().into_owned(),
            folder: meta.is_dir(),
            size: meta.len(),
            modified: meta
                .modified()
                .ok()
                .and_then(|t| jiff::Timestamp::try_from(t).ok())
                .map_or_else(String::new, |t| t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()),
        });
    }
    items.sort_by(|a, b| (!a.folder, &a.name).cmp(&(!b.folder, &b.name)));
    Ok(items)
}

pub fn read(path: &Path, from: u64, max: u64) -> Result<(Vec<u8>, u64)> {
    let meta = path.metadata().with_context(|| format!("cannot open {}", path.display()))?;
    if meta.is_dir() {
        bail!("{} is a folder", path.display());
    }
    // Opening a pipe or a device could wait forever.
    if !meta.is_file() {
        bail!("{} is not a file", path.display());
    }
    let mut file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    file.seek(SeekFrom::Start(from))?;
    let mut data = Vec::new();
    file.take(max.min(MAX_TEXT as u64)).read_to_end(&mut data)?;
    Ok((data, meta.len()))
}

/// How much of `text` to show now, so that a character cut off at its end stays whole in the next part.
pub fn whole_characters(text: &[u8]) -> usize {
    let last = text.utf8_chunks().last().map_or(&[][..], |chunk| chunk.invalid());
    let unfinished = std::str::from_utf8(last).is_err_and(|e| e.error_len().is_none());
    text.len() - if unfinished { last.len() } else { 0 }
}

pub fn write(path: &Path, data: &[u8], append: bool) -> Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    // In place, so that the file keeps its owner, its rights and the links to it.
    let opened = fs::OpenOptions::new().create(true).write(true).append(append).truncate(!append).open(path);
    Ok(opened.with_context(|| format!("cannot write {}", path.display()))?.write_all(data)?)
}

pub fn edit(path: &Path, old: &str, new: &str, all: bool) -> Result<usize> {
    let (text, size) = read(path, 0, u64::MAX)?;
    if size > MAX_TEXT as u64 {
        bail!("{} is over {} MB: `run` something there that changes it", path.display(), MAX_TEXT >> 20);
    }
    let text = String::from_utf8(text).ok().context("not a text file")?;
    // Callers write plain line ends, whatever the file has.
    let exact = old.contains('\n') && text.contains(old);
    let (old, new) = match text.contains("\r\n") && !exact && !old.contains('\r') && !new.contains('\r') {
        true => (&*old.replace('\n', "\r\n"), &*new.replace('\n', "\r\n")),
        false => (old, new),
    };
    let found = if old.is_empty() { 0 } else { text.matches(old).count() };
    match found {
        0 => bail!("the text to replace is not in {}", path.display()),
        2.. if !all => {
            bail!("the text to replace is in {} {found} times: add more around it, or replace all", path.display())
        }
        _ => {}
    }
    write(path, text.replace(old, new).as_bytes(), false)?;
    Ok(found)
}

fn temp_beside(path: &Path) -> Result<(File, PathBuf)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_file_name(format!(".reach-{}-{n}.part", std::process::id()));
    let file = fs::OpenOptions::new().write(true).create_new(true).open(&temp);
    Ok((file.with_context(|| format!("cannot write in {}", path.parent().unwrap_or(path).display()))?, temp))
}

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    /// Parts below the copied item, split by `/`. Empty for the item itself.
    path: String,
    what: What,
    /// Milliseconds since 1970.
    time: i64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum What {
    Folder,
    File { size: u64, mode: Option<u32> },
    Link { to: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Folder,
    File,
    Link,
}

impl Entry {
    fn sort(&self) -> Sort {
        match self.what {
            What::Folder => Sort::Folder,
            What::File { .. } => Sort::File,
            What::Link { .. } => Sort::Link,
        }
    }
}

fn sort_of(meta: &fs::Metadata) -> Sort {
    match meta.is_symlink() {
        true => Sort::Link,
        false if meta.is_dir() => Sort::Folder,
        false => Sort::File,
    }
}

fn millis(time: SystemTime) -> i64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

fn mode_of(_meta: &fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    return Some(std::os::unix::fs::PermissionsExt::mode(&_meta.permissions()) & 0o777);
    #[cfg(windows)]
    None
}

/// Leaves out reach's own folder. Without `all`, also `.git` and what git ignores, even outside of a repo: a folder that
/// `sync` made has the lists but no `.git`.
pub fn walk(root: &Path, all: bool) -> WalkBuilder {
    // In a repo, a list above it does not count.
    let in_repo = root.ancestors().any(|folder| folder.join(".git").exists());
    let mut walk = WalkBuilder::new(root);
    // As git does on these systems, where `Built` and `built` are the same folder.
    walk.ignore_case_insensitive(!cfg!(target_os = "linux"));
    walk.require_git(in_repo).parents(in_repo).filter_entry(move |entry| {
        let folder = entry.file_type().is_some_and(|t| t.is_dir());
        !(folder && is_private(entry.path())) && (all || entry.file_name() != ".git")
    });
    if all {
        walk.standard_filters(false);
    }
    walk
}

/// Folders come before their content.
fn scan(root: &Path, all: bool) -> Result<(Vec<Entry>, Vec<String>)> {
    // The item itself may be a link to what the caller wants; links inside it are copied as links.
    let top = fs::metadata(root).with_context(|| format!("cannot open {}", root.display()))?;
    if !top.is_dir() && !top.is_file() {
        bail!("{} is not a file or folder", root.display());
    }
    if is_private(root) {
        bail!("{} holds reach's own keys and rights, or is another machine", root.display());
    }
    let look = |full: &Path| -> Result<Entry> {
        // Not `DirEntry::metadata`: on Windows that is old for a file that is open or has a second name.
        let meta = if full == root { top.clone() } else { full.symlink_metadata()? };
        let parts = full.strip_prefix(root)?.iter().map(OsStr::to_str).collect::<Option<Vec<_>>>();
        let path = parts.context("its name is not valid text")?.join("/");
        let what = if meta.is_dir() {
            What::Folder
        } else if meta.is_symlink() {
            let to = fs::read_link(full)?.to_string_lossy().into_owned();
            // `link` turns the slashes back.
            What::Link { to: if cfg!(windows) { to.replace('\\', "/") } else { to } }
        } else if meta.is_file() {
            What::File { size: meta.len(), mode: mode_of(&meta) }
        } else {
            bail!("not a file or folder");
        };
        Ok(Entry { path, what, time: meta.modified().map_or(0, millis) })
    };
    let (mut entries, mut problems) = (Vec::new(), Vec::new());
    for found in walk(root, all).hidden(false).ignore(false).build() {
        match found {
            Ok(found) => match look(found.path()) {
                Ok(entry) => entries.push(entry),
                Err(e) => problems.push(format!("{}: {e}", found.path().display())),
            },
            Err(e) => problems.push(e.to_string()),
        }
    }
    Ok((entries, problems))
}

/// Which of these are still in the folder. One that cannot be looked at counts as there.
fn still_there(root: &Path, names: Vec<String>) -> Result<Vec<String>> {
    let gone = |e: std::io::Error| matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory);
    let mut there = Vec::new();
    for name in names {
        let path = root.join(name.split('/').map(plain).collect::<Result<PathBuf>>()?);
        if !path.symlink_metadata().is_err_and(gone) {
            there.push(name);
        }
    }
    Ok(there)
}

/// Without `all`, it is for a folder that is kept like this one: what git ignores stays out, and the receiver asks
/// what is gone.
pub async fn send_tree(root: PathBuf, all: bool, r: &mut Reader, w: &mut Writer) -> Result<Copied> {
    let root = Arc::new(root);
    let scanned = spawn_blocking({
        let root = root.clone();
        move || scan(&root, all)
    });
    let scanned = scanned.await?;
    reply(w, scanned.as_ref().map(drop)).await?;
    let (entries, problems) = scanned?;
    for part in entries.chunks(ENTRIES_PER_MESSAGE) {
        send_json(w, &part).await?;
    }
    // The receiver reports these, since it may be the one that asked.
    send(w, Kind::Eof, &serde_json::to_vec(&problems)?).await?;
    w.flush().await?;
    let mut answered = all;
    while !answered {
        let (root, names): (_, Vec<String>) = (root.clone(), answer(r).await?);
        answered = names.len() < ENTRIES_PER_MESSAGE;
        reply(w, spawn_blocking(move || still_there(&root, names)).await?).await?;
    }
    let wanted: Vec<u32> = answer(r).await?;

    let (tx, mut rx) = mpsc::channel(PACKED_AT_ONCE);
    let reading = spawn_blocking(move || -> Result<()> {
        let mut packer = Packer { block: Vec::new(), to: tx };
        let mut wanted = wanted.into_iter();
        let mut opening = VecDeque::new();
        while !packer.to.is_closed() {
            for index in wanted.by_ref().take(OPENED_AT_ONCE - opening.len()) {
                let entry = entries.get(index as usize).filter(|e| matches!(e.what, What::File { .. }));
                let path = entry.context("the other side asked for something that is not a file")?.path.clone();
                let root = root.clone();
                opening.push_back(spawn_blocking(move || match path.as_str() {
                    "" => File::open(&*root),
                    path => open_file(&root.join(path)),
                }));
            }
            let Some(opened) = opening.pop_front() else { break };
            match Handle::current().block_on(opened)?.and_then(|file| packer.add_file(file)) {
                Ok(()) => packer.add(Kind::Eof, &[]),
                Err(e) => packer.add(Kind::Broken, e.to_string().as_bytes()),
            }
        }
        packer.hand_on();
        Ok(())
    });
    while let Some(packed) = rx.recv().await {
        send(w, Kind::Packed, &packed.await??).await?;
    }
    send(w, Kind::Eof, &[]).await?;
    w.flush().await?;
    reading.await??;
    answer(r).await
}

/// Opens a file, but not one that was swapped for a link since the folder was listed.
fn open_file(path: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path)?;
    if file.metadata()?.is_symlink() {
        return Err(std::io::Error::other("it became a link"));
    }
    Ok(file)
}

/// Many small files in one block travel as fast as a big one.
struct Packer {
    block: Vec<u8>,
    to: mpsc::Sender<JoinHandle<std::io::Result<Vec<u8>>>>,
}

impl Packer {
    fn add(&mut self, kind: Kind, data: &[u8]) {
        self.block.extend(head(kind, data.len()));
        self.block.extend(data);
        if self.block.len() >= BLOCK {
            self.hand_on();
        }
    }

    fn add_file(&mut self, mut file: File) -> std::io::Result<()> {
        while !self.to.is_closed() {
            let start = self.block.len();
            self.block.extend(head(Kind::Data, 0));
            let read = (&mut file).take((BLOCK - start) as u64).read_to_end(&mut self.block);
            let len = match read {
                Ok(len @ 1..) => len,
                end => {
                    self.block.truncate(start);
                    return end.map(drop);
                }
            };
            self.block[start..start + HEAD].copy_from_slice(&head(Kind::Data, len));
            if self.block.len() >= BLOCK {
                self.hand_on();
            }
        }
        Ok(())
    }

    fn hand_on(&mut self) {
        let block = std::mem::take(&mut self.block);
        if block.is_empty() {
            return;
        }
        let _ = self.to.blocking_send(spawn_blocking(move || zstd::bulk::compress(&block, 3)));
    }
}

/// Like `cp`: into `dest` if that is a folder or written like one, else as `dest`.
pub fn place(dest: PathBuf, as_folder: bool, name: &str) -> Result<PathBuf> {
    Ok(if as_folder || dest.is_dir() { dest.join(plain(name)?) } else { dest })
}

type Sorts = HashMap<String, Sort>;

/// What is here because it is on the other side, by the same names as in `Entry`.
pub type Known = Arc<Mutex<Sorts>>;

/// With `known`, what is in there and gone from the other side goes here too.
pub async fn recv_tree(
    root: PathBuf,
    known: Option<Known>,
    links: bool,
    r: &mut Reader,
    w: &mut Writer,
) -> Result<Copied> {
    answer::<()>(r).await?;
    let mut entries: Vec<Entry> = Vec::new();
    let problems: Vec<String> = loop {
        match recv(r).await?.context("the other machine went away")? {
            (Kind::Json, data) => entries.extend(serde_json::from_slice::<Vec<Entry>>(&data)?),
            (Kind::Eof, problems) => break serde_json::from_slice(&problems)?,
            (kind, _) => bail!("unexpected {kind:?} message"),
        }
    };
    let asks = known.is_some();
    // Only now: another sync of the same folder may have changed it while this one waited.
    let known = known.unwrap_or_default().lock_owned().await;
    let mut gone = Vec::new();
    if asks {
        let now: HashMap<&str, Sort> = entries.iter().map(|entry| (&*entry.path, entry.sort())).collect();
        let (missing, mut there) = (missing(&known, &now), HashSet::new());
        let mut parts = missing.chunks(ENTRIES_PER_MESSAGE);
        loop {
            // One that is not full, or empty, is the last.
            let part = parts.next().unwrap_or_default();
            reply(w, anyhow::Ok(part)).await?;
            there.extend(answer::<Vec<String>>(r).await?);
            if part.len() < ENTRIES_PER_MESSAGE {
                break;
            }
        }
        let is_gone = |(name, sort): &(&String, &Sort)| match now.get(&***name) {
            Some(now) => now != *sort,
            None => !there.contains(*name),
        };
        gone.extend(known.iter().filter(is_gone).map(|(name, sort)| (name.clone(), *sort)));
    }
    let planned = spawn_blocking(move || plan(root, known, gone, entries, problems, links)).await?;
    let wanted = planned.as_ref().map(|plan| plan.wanted.iter().map(|f| f.index).collect::<Vec<u32>>());
    reply(w, wanted).await?;
    let plan = planned?;

    let (tx, rx) = mpsc::channel(2);
    let writing = spawn_blocking(move || plan.write(Unpacker { from: rx, block: Vec::new(), at: 0 }));
    let received = async {
        loop {
            match recv(r).await?.context("the other machine went away")? {
                (Kind::Packed, block) => {
                    if tx.send(block).await.is_err() {
                        return Ok(());
                    }
                }
                (Kind::Eof, _) => return Ok(()),
                (kind, _) => bail!("unexpected {kind:?} message"),
            }
        }
    }
    .await;
    drop(tx);
    // Also after an error: the program may end right away, and unfinished files have to be gone by then.
    let copied = writing.await?;
    received?;
    reply(w, copied.as_ref()).await?;
    copied
}

/// Accepts a name from the other machine only if it cannot lead out of the folder it goes in.
fn plain(name: &str) -> Result<&str> {
    let one = matches!(Path::new(name).components().collect::<Vec<_>>()[..], [Component::Normal(_)]);
    let odd = |n: &str| n.contains(['\\', ':', '<', '>', '"', '|', '?', '*']) || n.ends_with(['.', ' ']);
    if !one || name.contains('/') || cfg!(windows) && odd(name) {
        bail!("`{name}` is not a name this machine can use");
    }
    Ok(name)
}

struct Wanted {
    index: u32,
    name: String,
    path: PathBuf,
    #[cfg_attr(windows, allow(dead_code))]
    mode: Option<u32>,
    time: i64,
}

struct Plan {
    wanted: Vec<Wanted>,
    links: Vec<(String, PathBuf, String)>,
    copied: Copied,
    known: OwnedMutexGuard<Sorts>,
}

/// What is known and not in `now`, so that the other side has to say whether it only ignores it.
fn missing(known: &Sorts, now: &HashMap<&str, Sort>) -> Vec<String> {
    let small: HashSet<String> = now.keys().map(|name| name.to_lowercase()).collect();
    // The other side could still find the others: with other capitals, or through a link in place of a folder.
    let is_missing = |name: &&String| {
        let mut above = name.match_indices('/').filter_map(|(at, _)| now.get(&name[..at]));
        !small.contains(&name.to_lowercase()) && above.all(|sort| *sort == Sort::Folder)
    };
    known.keys().filter(is_missing).cloned().collect()
}

/// A folder stays while something else is in it.
fn remove_gone(root: &Path, mut gone: Vec<(String, Sort)>, known: &mut Sorts, copied: &mut Copied) {
    // Content before its folder.
    gone.sort_by_key(|(name, _)| std::cmp::Reverse(name.split('/').count()));
    for (name, sort) in gone {
        let path = root.join(name.split('/').collect::<PathBuf>());
        // Through a link, something outside the folder would go.
        let mut above = path.ancestors().skip(1).take_while(|above| above.starts_with(root));
        let inside = above.all(|above| above.symlink_metadata().is_ok_and(|m| !m.is_symlink()));
        let removed = match path.symlink_metadata() {
            Ok(there) if inside && sort_of(&there) == sort => match sort {
                Sort::Folder => fs::remove_dir(&path).map(|()| 0),
                Sort::File => fs::remove_file(&path).map(|()| 1),
                Sort::Link => remove_link(&path).map(|()| 1),
            },
            // Someone else removed or replaced it.
            _ => Ok(0),
        };
        match removed {
            Ok(files) => {
                known.remove(&name);
                copied.removed += files;
            }
            // What is still known is tried again the next time.
            Err(_) if sort == Sort::Folder => {}
            Err(e) => copied.problems.push(format!("{}: {e}", path.display())),
        }
    }
}

fn plan(
    root: PathBuf,
    known: OwnedMutexGuard<Sorts>,
    gone: Vec<(String, Sort)>,
    entries: Vec<Entry>,
    problems: Vec<String>,
    links: bool,
) -> Result<Plan> {
    let mut plan =
        Plan { wanted: Vec::new(), links: Vec::new(), copied: Copied { problems, ..Copied::default() }, known };
    // First, since a new name can differ from the old one only in capital letters.
    remove_gone(&root, gone, &mut plan.known, &mut plan.copied);
    if let Some(folder) = root.parent() {
        fs::create_dir_all(folder).with_context(|| format!("cannot create {}", folder.display()))?;
    }
    let mut folders = HashSet::new();
    for (index, entry) in entries.into_iter().enumerate() {
        let path = match entry.path.split('/').map(plain).collect::<Result<PathBuf>>() {
            _ if entry.path.is_empty() => root.clone(),
            Ok(inner) => root.join(inner),
            Err(e) => {
                plan.copied.problems.push(e.to_string());
                continue;
            }
        };
        // Parents come first. One that was refused, or that is a link here, is not in `folders`.
        if path != root && !path.parent().is_some_and(|p| folders.contains(p)) {
            plan.copied.problems.push(format!("{}: its folder could not be used", path.display()));
            continue;
        }
        match entry.what {
            What::Folder if is_private(&path) => {
                let why = "holds reach's own keys and rights, or is another machine";
                plan.copied.problems.push(format!("{}: {why}", path.display()));
            }
            What::Folder => {
                // Through a link, the copy would land outside the folder that was checked.
                if path == root && root.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
                    bail!("{} is a link: name the folder it points to", root.display());
                }
                if path == root {
                    fs::create_dir_all(&path).with_context(|| format!("cannot create {}", path.display()))?;
                } else {
                    let _ = fs::create_dir(&path);
                    if !path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                        plan.copied.problems.push(format!("{}: something else is in its place", path.display()));
                        continue;
                    }
                }
                plan.known.insert(entry.path, Sort::Folder);
                folders.insert(path);
            }
            What::File { size, mode } => {
                let there = path.symlink_metadata().ok().filter(fs::Metadata::is_file);
                // Windows has no modes: it sends none, so a script replaced from there stays executable, and keeps none.
                let old_mode = there.as_ref().and_then(mode_of);
                let mode = mode.filter(|_| cfg!(unix)).or(old_mode);
                let unchanged = |m: fs::Metadata| {
                    m.len() == size && m.modified().map_or(0, millis) == entry.time && mode == old_mode
                };
                if there.is_some_and(unchanged) {
                    plan.copied.unchanged += 1;
                    plan.known.insert(entry.path, Sort::File);
                } else {
                    let (index, name) = (u32::try_from(index)?, entry.path);
                    plan.wanted.push(Wanted { index, name, path, mode, time: entry.time });
                }
            }
            What::Link { to } if links => plan.links.push((entry.path, path, to)),
            // One could be put in place between the check of another path and its use.
            What::Link { .. } => {
                plan.copied
                    .problems
                    .push(format!("{}: with access to some folders only, links stay out", path.display()));
            }
        }
    }
    Ok(plan)
}

struct Unpacker {
    from: mpsc::Receiver<Vec<u8>>,
    block: Vec<u8>,
    at: usize,
}

impl Unpacker {
    fn next(&mut self) -> Result<(Kind, &[u8])> {
        while self.at == self.block.len() {
            let packed = self.from.blocking_recv().context("the copy broke off")?;
            self.block = zstd::bulk::decompress(&packed, MAX_BLOCK).context("damaged data")?;
            self.at = 0;
        }
        let left = &self.block[self.at..];
        let (kind, len) = read_head(*left.first_chunk().context("damaged data")?)?;
        let data = left.get(HEAD..HEAD + len).context("damaged data")?;
        self.at += HEAD + len;
        Ok((kind, data))
    }
}

impl Plan {
    fn write(mut self, mut from: Unpacker) -> Result<Copied> {
        let mut writing = VecDeque::new();
        let ended: Result<()> = std::mem::take(&mut self.wanted).into_iter().try_for_each(|wanted| {
            let (to, parts) = mpsc::channel(2);
            writing.push_back(spawn_blocking(move || {
                let written = write_file(&wanted, parts);
                written.map_err(|e| format!("{}: {e:#}", wanted.path.display())).map(|bytes| (wanted.name, bytes))
            }));
            loop {
                let (kind, data) = from.next()?;
                // A file that could not be written does not listen any more. The rest of it is dropped.
                let _ = to.blocking_send((kind, data.to_vec()));
                if kind != Kind::Data {
                    break;
                }
            }
            if writing.len() == WRITTEN_AT_ONCE {
                self.count(writing.pop_front().unwrap());
            }
            Ok(())
        });
        writing.into_iter().for_each(|one| self.count(one));
        ended?;
        // Last, so that nothing in this copy can be written through a link that came with it.
        for (name, path, to) in self.links {
            match link(&to, &path) {
                Ok(()) => drop(self.known.insert(name, Sort::Link)),
                Err(e) => self.copied.problems.push(format!("{}: {e}", path.display())),
            }
        }
        Ok(self.copied)
    }

    fn count(&mut self, writing: JoinHandle<Result<(String, u64), String>>) {
        match Handle::current().block_on(writing) {
            Ok(Ok((name, bytes))) => {
                self.known.insert(name, Sort::File);
                self.copied.files += 1;
                self.copied.bytes += bytes;
            }
            Ok(Err(problem)) => self.copied.problems.push(problem),
            Err(e) => self.copied.problems.push(e.to_string()),
        }
    }
}

/// Written beside its place first: a copy that breaks off must leave the old file whole.
fn write_file(wanted: &Wanted, mut parts: mpsc::Receiver<(Kind, Vec<u8>)>) -> Result<u64> {
    let (mut file, temp) = temp_beside(&wanted.path)?;
    let write = || -> Result<u64> {
        let mut bytes = 0;
        loop {
            match parts.blocking_recv().context("the copy broke off")? {
                (Kind::Data, data) => {
                    file.write_all(&data)?;
                    bytes += data.len() as u64;
                }
                (Kind::Eof, _) => break,
                (Kind::Broken, why) => bail!(String::from_utf8_lossy(&why).into_owned()),
                (kind, _) => bail!("unexpected {kind:?} message"),
            }
        }
        let time = Duration::from_millis(wanted.time.unsigned_abs());
        let epoch = SystemTime::UNIX_EPOCH;
        let time = if wanted.time < 0 { epoch.checked_sub(time) } else { epoch.checked_add(time) };
        file.set_modified(time.context("its date is not possible here")?)?;
        #[cfg(unix)]
        if let Some(mode) = wanted.mode {
            file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(mode & 0o777))?;
        }
        drop(file);
        fs::rename(&temp, &wanted.path).context("cannot replace it")?;
        Ok(bytes)
    };
    write().inspect_err(|_| drop(fs::remove_file(&temp)))
}

/// Windows has two kinds of links, one for folders.
fn remove_link(path: &Path) -> std::io::Result<()> {
    fs::remove_file(path).or_else(|e| if cfg!(windows) { fs::remove_dir(path) } else { Err(e) })
}

fn link(to: &str, path: &Path) -> std::io::Result<()> {
    if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        if fs::read_link(path).is_ok_and(|now| now == Path::new(to)) {
            return Ok(());
        }
        remove_link(path)?;
    }
    #[cfg(unix)]
    return std::os::unix::fs::symlink(to, path);
    #[cfg(windows)]
    {
        let to = to.replace('/', "\\");
        if path.parent().is_some_and(|p| p.join(&to).is_dir()) {
            std::os::windows::fs::symlink_dir(to, path)
        } else {
            std::os::windows::fs::symlink_file(to, path)
        }
    }
}

pub async fn recv_data(r: &mut Reader, most: usize) -> Result<Vec<u8>> {
    let mut all = Vec::new();
    loop {
        match recv(r).await?.context("the other machine went away")? {
            (Kind::Data, data) if all.len() + data.len() <= most => all.extend(data),
            (Kind::Data, _) => bail!("too large: copy it as a file instead"),
            (Kind::Eof, _) => return Ok(all),
            (kind, _) => bail!("unexpected {kind:?} message"),
        }
    }
}

pub async fn send_data(w: &mut Writer, data: &[u8]) -> Result<()> {
    for part in data.chunks(CHUNK) {
        send(w, Kind::Data, part).await?;
    }
    send(w, Kind::Eof, &[]).await?;
    Ok(w.flush().await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Stream;

    async fn receive(to: &Path, name: &str, entries: Vec<Entry>, frames: &[(Kind, &[u8])]) -> Result<Copied> {
        play(place(to.into(), true, name)?, None, entries, frames).await
    }

    /// Plays a sender that says whatever it likes, and returns what the receiver makes of it.
    async fn play(
        root: PathBuf,
        known: Option<Known>,
        entries: Vec<Entry>,
        frames: &[(Kind, &[u8])],
    ) -> Result<Copied> {
        let (near, far) = tokio::io::duplex(1 << 20);
        let (mut sender, mut receiver) = (Stream::new(near), Stream::new(far));
        let w = &mut sender.w;
        reply(w, anyhow::Ok(())).await?;
        send_json(w, &entries).await?;
        send(w, Kind::Eof, b"[]").await?;
        if known.is_some() {
            reply(w, anyhow::Ok([""; 0])).await?;
        }
        let block: Vec<_> = frames.iter().flat_map(|(kind, data)| [&head(*kind, data.len()), *data].concat()).collect();
        send(w, Kind::Packed, &zstd::bulk::compress(&block, 3)?).await?;
        send(w, Kind::Eof, &[]).await?;
        w.flush().await?;
        recv_tree(root, known, true, &mut receiver.r, &mut receiver.w).await
    }

    fn entry(path: &str, what: What) -> Entry {
        Entry { path: path.into(), what, time: 1_700_000_000_000 }
    }

    #[tokio::test]
    async fn a_file_from_another_system_is_sent_once() {
        let to = std::env::temp_dir().join(format!("reach-once-{}", std::process::id()));
        for (mode, unchanged) in [(Some(0o644), 0), (Some(0o644), 1), (None, 1)] {
            let entries = vec![entry("", What::File { size: 4, mode })];
            let copied = receive(&to, "file", entries, &[(Kind::Data, b"good"), (Kind::Eof, b"")]).await.unwrap();
            assert_eq!(copied.unchanged, unchanged);
        }
        fs::remove_dir_all(to).unwrap();
    }

    #[tokio::test]
    async fn only_what_came_is_removed_and_until_it_is_gone() {
        let root = std::env::temp_dir().join(format!("reach-gone-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("theirs"), "theirs").unwrap();
        let known = Known::default();
        let a_file = |path| entry(path, What::File { size: 4, mode: None });
        let a_link = |path| entry(path, What::Link { to: "x".into() });
        let sync = async |mut entries: Vec<Entry>| {
            entries.insert(0, entry("", What::Folder));
            play(root.clone(), Some(known.clone()), entries, &[(Kind::Data, b"good"), (Kind::Eof, b"")]).await.unwrap()
        };
        assert_eq!(sync(vec![a_link("theirs"), a_file("file")]).await.problems.len(), 1);
        let copied = sync(vec![a_link("file")]).await;
        assert!(!root.join("file").is_file() && fs::read(root.join("theirs")).unwrap() == b"theirs");
        assert_eq!(copied.removed, 1);

        assert_eq!(sync(vec![a_file("busy")]).await.files, 1);
        #[cfg(windows)]
        {
            let _busy = std::os::windows::fs::OpenOptionsExt::share_mode(fs::OpenOptions::new().read(true), 0)
                .open(root.join("busy"))
                .unwrap();
            assert_eq!(sync(vec![]).await.problems.len(), 1);
        }
        assert_eq!(sync(vec![]).await.removed, 1);
        assert!(!root.join("busy").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn links_can_change() {
        let root = std::env::temp_dir().join(format!("reach-links-{}", std::process::id()));
        for folder in ["one", "two"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        let current = root.join("current");
        for to in ["one", "two", "missing", "one"] {
            link(to, &current).unwrap();
            assert_eq!(fs::read_link(&current).unwrap(), Path::new(to));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_sender_cannot_leave_the_folder_or_leave_half_a_file() {
        let base = std::env::temp_dir().join(format!("reach-files-{}", std::process::id()));
        let (to, outside) = (base.join("to"), base.join("outside"));
        fs::create_dir_all(to.join("in")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(to.join("in/cut"), "as it was").unwrap();
        let file = || What::File { size: 4, mode: None };

        let mut entries = vec![entry("", What::Folder)];
        entries.push(entry("exit", What::Link { to: outside.to_str().unwrap().into() }));
        let escapes = ["../planted", "/planted", "x/../../planted", "exit/planted", "a//b", "."];
        entries.extend(escapes.map(|path| entry(path, file())));
        entries.push(Entry { time: i64::MIN, ..entry("no-such-date", file()) });
        entries.extend(["broken", "good", "cut"].map(|path| entry(path, file())));
        let frames: [(Kind, &[u8]); 6] = [
            (Kind::Data, b"date"),
            (Kind::Eof, b""),
            (Kind::Data, b"half"),
            (Kind::Broken, b"unreadable"),
            (Kind::Data, b"good"),
            (Kind::Eof, b""),
        ];
        let ended = receive(&to, "in", entries, &[&frames[..], &[(Kind::Data, b"half")]].concat()).await;
        assert!(ended.unwrap_err().to_string().contains("broke off"));
        let mut left: Vec<_> = list(&to.join("in")).unwrap().into_iter().map(|i| i.name).collect();
        left.retain(|name| name != "no-such-date"); // possible on some systems
        assert_eq!(left, ["cut", "good"]);
        assert_eq!(fs::read(to.join("in/cut")).unwrap(), b"as it was");
        assert!(list(&outside).unwrap().is_empty() && !base.join("planted").exists() && !to.join("planted").exists());

        for name in ["..", "../outside", "in/deeper", "/planted", ""] {
            assert!(receive(&to, name, vec![entry("", file())], &frames[4..]).await.is_err(), "{name}");
        }
        fs::remove_dir_all(base).unwrap();
    }
}
