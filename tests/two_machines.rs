//! Starts real instances with their own folders, pairs them, and uses one from the other through the real program.

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    thread::sleep,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

struct Machine {
    name: &'static str,
    dir: PathBuf,
    port: u16,
    serving: Child,
}

impl Machine {
    fn start(name: &'static str) -> Machine {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let test = format!("reach-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(test);
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let shared = dir.join("shared");
        fs::create_dir_all(&shared).unwrap();
        fs::create_dir(dir.join("user")).unwrap();
        let group = format!("[groups.drop]\ncan = [\"read\", \"write\"]\nfolders = [{:?}]\n", shared.to_str().unwrap());
        fs::write(
            dir.join("user/config.toml"),
            format!("name = \"{name}\"\nport = {port}\nlisten = \"127.0.0.1\"\n{group}"),
        )
        .unwrap();
        let serving = Machine::serve(&dir);
        Machine { name, dir, port, serving }
    }

    fn serve(dir: &Path) -> Child {
        let serving = reach(dir, &["serve"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        wait_until("the instance is up", || reach(dir, &["status"]).output().unwrap().status.success());
        serving
    }

    fn restart(&mut self) {
        let _ = (self.serving.kill(), self.serving.wait());
        self.serving = Machine::serve(&self.dir);
    }

    fn run(&self, args: &[&str]) -> Output {
        reach(&self.dir, args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim_end().to_owned()
    }

    fn refused(&self, args: &[&str], why: &str) {
        let output = self.run(args);
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && said.contains(why), "{args:?}: {said}");
    }

    fn path(&self, inner: &str) -> String {
        self.dir.join(inner).components().collect::<PathBuf>().to_str().unwrap().to_owned()
    }

    fn put(&self, file: &str, text: &str) {
        let path = PathBuf::from(self.path(file));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// The same path, as another machine writes it.
    fn remote(&self, inner: &str) -> String {
        format!("{}:{}", self.name, self.path(inner))
    }

    /// Pairs so that this machine gets `gives` on `other`, and `other` gets `takes` here.
    fn join(&self, other: &Machine, gives: &str, takes: &[&str]) {
        let code = other.ok(&["invite", "--as", gives]);
        self.ok(&[&["join", code.strip_prefix("reach join ").unwrap()], takes].concat());
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.serving.kill();
        let _ = self.serving.wait();
        if std::thread::panicking() {
            eprintln!("{}:\n{}", self.name, fs::read_to_string(self.path("user/reach.log")).unwrap_or_default());
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn reach(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_reach"));
    // A test must not reach the real home folder.
    let own = ["REACH_DIR", "HOME", "USERPROFILE", "APPDATA"].map(|name| (name, dir));
    command.envs(own).args(args).stdin(Stdio::null());
    command
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(20), "waited too long until {what}");
        sleep(Duration::from_millis(50));
    }
}

/// Alpha may do everything on beta, and beta may only look at alpha.
fn pair() -> (Machine, Machine) {
    let (alpha, beta) = (Machine::start("alpha"), Machine::start("beta"));
    alpha.join(&beta, "user", &["--allow", "view"]);
    (alpha, beta)
}

#[test]
fn runs_commands_with_input_output_and_exit_code() {
    let (alpha, beta) = pair();
    let output = alpha.run(&["run", "beta", "echo 'ümläut ☃'; exit 7"]);
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim_end(), "ümläut ☃");
    assert_eq!(output.status.code(), Some(7));

    // Several arguments arrive exactly as given, though a shell would change them.
    let code = "import os, sys; n = len(sys.stdin.buffer.read()); \
                print(os.path.basename(os.getcwd()), sys.argv[1:], n); sys.exit('went wrong')";
    let args = ["run", "beta", "--folder", &beta.path("shared"), PYTHON, "-c", code, "a b", "$x & \"q\""];
    let mut command = reach(&alpha.dir, &args);
    let mut running = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    running.stdin.take().unwrap().write_all(&vec![7; 3_000_000]).unwrap();
    let output = running.wait_with_output().unwrap();
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim_end(), r#"shared ['a b', '$x & "q"'] 3000000"#);
    assert_eq!(String::from_utf8(output.stderr).unwrap().trim_end(), "went wrong");
}

/// Something that a shell on `machine` starts, and that adds to a file there for as long as it runs.
fn beat(machine: &Machine, file: &str) -> String {
    let code = "import sys, time\nwhile True:\n open(sys.argv[1], 'a').write('x')\n time.sleep(0.05)";
    fs::write(machine.path("beat.py"), code).unwrap();
    format!("{PYTHON} '{}' '{}'; echo ended", machine.path("beat.py"), machine.path(file))
}

fn wait_until_silent(machine: &Machine, file: &str) {
    let size = || fs::metadata(machine.path(file)).unwrap().len();
    wait_until("it has stopped", || {
        let before = size();
        sleep(Duration::from_millis(500));
        size() == before
    });
}

#[test]
fn commands_end_with_their_caller_and_with_its_rights() {
    let (alpha, beta) = pair();
    let mut caller = reach(&alpha.dir, &["run", "beta", &beat(&beta, "called")]).stdin(Stdio::piped()).spawn().unwrap();
    // The command does not read it, which must not hide that the caller left.
    let mut unread = caller.stdin.take().unwrap();
    std::thread::spawn(move || unread.write_all(&vec![0; 3_000_000]));
    wait_until("it runs", || Path::new(&beta.path("called")).exists());
    let _ = (caller.kill(), caller.wait());
    wait_until_silent(&beta, "called");

    let mut caller = reach(&alpha.dir, &["run", "beta", &beat(&beta, "attached")]).spawn().unwrap();
    let mut agent = Mcp::start(&alpha);
    agent.call("run", json!({"machine": "beta", "command": beat(&beta, "job"), "wait": 0}));
    wait_until("both run", || ["attached", "job"].iter().all(|file| Path::new(&beta.path(file)).exists()));
    beta.ok(&["remove", "alpha"]);
    wait_until("the caller has heard of it", || caller.try_wait().unwrap().is_some_and(|ended| !ended.success()));
    wait_until_silent(&beta, "attached");
    wait_until_silent(&beta, "job");
    alpha.refused(&["run", "beta", "echo no"], "does not know you");
    let write = json!({"machine": "beta", "path": beta.path("no"), "content": "x".repeat(3_000_000)});
    assert!(agent.call("write", write).contains("does not know you"));
}

/// Stands between two machines, and ends each connection after 9 MB one way.
#[derive(Default)]
struct Middle {
    made: AtomicU32,
    /// So many of the first connections pass nothing on any more, though they stay open.
    frozen: AtomicU32,
}

impl Middle {
    fn between(from: &Machine, to: &Machine) -> &'static Middle {
        let middle: &Middle = Box::leak(Box::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = from.path("user/config.toml");
        let (there, here) = (to.port, listener.local_addr().unwrap().port());
        let text = fs::read_to_string(&config).unwrap();
        fs::write(&config, text.replace(&format!("port = {there}"), &format!("port = {here}"))).unwrap();
        std::thread::spawn(move || {
            for near in listener.incoming() {
                let number = middle.made.fetch_add(1, Ordering::Relaxed) + 1;
                let (near, far) = (near.unwrap(), TcpStream::connect(("127.0.0.1", there)).unwrap());
                for (mut from, mut to) in [(near.try_clone().unwrap(), far.try_clone().unwrap()), (far, near)] {
                    std::thread::spawn(move || {
                        let (mut buf, mut passed) = ([0; 16 << 10], 0);
                        while let Ok(n @ 1..) = from.read(&mut buf) {
                            while middle.frozen.load(Ordering::Relaxed) >= number {
                                sleep(Duration::from_millis(50));
                            }
                            passed += n;
                            if to.write_all(&buf[..n]).is_err() || passed > 9_000_000 {
                                break;
                            }
                        }
                        let _ = to.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        middle
    }
}

#[test]
fn work_goes_on_when_the_connection_breaks() {
    let (alpha, beta) = pair();
    let middle = Middle::between(&alpha, &beta);
    let made = || middle.made.load(Ordering::Relaxed);
    let code = "import sys, time\nfor n in range(8):\n print(n, flush=True)\n time.sleep(0.5)\nprint(sys.stdin.read())";
    fs::write(beta.path("count.py"), code).unwrap();
    let command = format!("{PYTHON} '{}'; exit 7", beta.path("count.py"));
    let mut running = reach(&alpha.dir, &["run", "beta", &command]);
    let mut running = running.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(running.stdout.take().unwrap()).lines().map(Result::unwrap);
    assert_eq!(lines.next().unwrap(), "0");
    middle.frozen.store(made(), Ordering::Relaxed);
    running.stdin.take().unwrap().write_all(b"typed later").unwrap();
    assert_eq!(lines.collect::<Vec<_>>(), ["1", "2", "3", "4", "5", "6", "7", "typed later"]);
    assert_eq!(running.wait().unwrap().code(), Some(7));

    // Random enough that packing does not make it smaller.
    let random = |n: u64| n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes();
    let noise: Vec<u8> = (0..7_500_000).flat_map(random).collect();
    fs::write(alpha.path("noise"), &noise).unwrap();
    for (from, to, copied) in [
        (alpha.path("noise"), beta.remote("noise"), beta.path("noise")),
        (beta.remote("noise"), alpha.path("back"), alpha.path("back")),
    ] {
        let before = made();
        alpha.ok(&["copy", &from, &to]);
        assert!(made() - before > 5, "it needed only {} connections", made() - before);
        assert!(fs::read(copied).unwrap() == noise);
    }
}

#[test]
fn a_restart_leaves_nothing_in_the_way() {
    let (mut alpha, mut beta) = pair();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let served = server.local_addr().unwrap().port();
    std::thread::spawn(move || server.incoming().for_each(drop));
    let offer = |alpha: &Machine| {
        let args = ["forward", "beta", &format!("{port}:{served}"), "--reverse"];
        let mut offer = reach(&alpha.dir, &args).stdout(Stdio::piped()).spawn().unwrap();
        let mut said = String::new();
        BufReader::new(offer.stdout.take().unwrap()).read_line(&mut said).unwrap();
        assert!(said.contains(&port.to_string()), "{said}");
        offer
    };
    let mut old = [offer(&alpha), reach(&alpha.dir, &["run", "beta", &beat(&beta, "beat")]).spawn().unwrap()];
    wait_until("it runs", || Path::new(&beta.path("beat")).exists());
    // The answer is over, but this program keeps its side open.
    let mut kept = TcpStream::connect(("127.0.0.1", port)).unwrap();
    assert_eq!(kept.read(&mut [0]).unwrap(), 0);
    alpha.restart();
    wait_until_silent(&beta, "beat");
    let mut again = offer(&alpha);

    alpha.put("app/before", "1");
    let mut following = reach(&alpha.dir, &["sync", &alpha.path("app"), &beta.remote("app")]).spawn().unwrap();
    wait_until("it follows", || Path::new(&beta.path("app/before")).exists());
    beta.restart();
    alpha.put("app/after", "1");
    wait_until("it goes on", || Path::new(&beta.path("app/after")).exists());
    for child in old.iter_mut().chain([&mut again, &mut following]) {
        let _ = (child.kill(), child.wait());
    }
}

/// Shows the other machines, and waits for the drive of one that has `inside` at its top. Gives the sign that it is
/// there, too.
#[cfg(any(windows, target_os = "macos"))]
fn show(machine: &Machine, name: &str, inside: &str) -> (PathBuf, PathBuf) {
    let sign = if cfg!(windows) {
        let shortcuts = PathBuf::from(machine.path(r"Microsoft\Windows\Network Shortcuts"));
        fs::create_dir_all(&shortcuts).unwrap();
        shortcuts.join(format!("{name}.lnk"))
    } else {
        format!("/Volumes/{name}/{inside}").into()
    };
    machine.ok(&["files", "on"]);
    wait_until("the drive is there", || sign.exists());
    let drive = if cfg!(windows) {
        let shortcut = fs::read(&sign).unwrap();
        let target = shortcut[84..].split(|byte| *byte == 0).next().unwrap();
        PathBuf::from(str::from_utf8(target).unwrap())
    } else {
        sign.parent().unwrap().into()
    };
    (sign, drive)
}

#[cfg(any(windows, target_os = "macos"))]
fn names(folder: &Path) -> Vec<std::ffi::OsString> {
    fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().file_name()).collect()
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn a_drive_stays_inside_its_folders() {
    let link = |to: String, at: String| {
        #[cfg(unix)]
        std::os::unix::fs::symlink(to, at).unwrap();
        #[cfg(windows)]
        assert!(Command::new("cmd").args(["/c", "mklink", "/J", &at, &to]).output().unwrap().status.success());
    };
    let name = "reach-test-drive";
    let (alpha, beta) = (Machine::start("alpha"), Machine::start(name));
    alpha.join(&beta, "drop", &[]);
    for file in ["secret/file", "shared/kept/sub/file", "shared/app/src/file"] {
        beta.put(file, "1");
    }
    link(beta.path("secret"), beta.path("shared/out"));
    link(beta.path("shared/kept"), beta.path("shared/app/link"));
    link(beta.path("shared"), beta.path("shared/app/back"));
    link(beta.path("shared/none"), beta.path("shared/app/dead"));

    let (sign, drive) = show(&alpha, name, "shared");
    assert_eq!(names(&drive), ["shared"]);
    let shared = drive.join("shared");
    fs::write(shared.join("new"), "from alpha").unwrap();
    assert_eq!(fs::read_to_string(beta.path("shared/new")).unwrap(), "from alpha");
    assert_eq!(fs::read_to_string(shared.join("app/link/sub/file")).unwrap(), "1");

    assert!(names(&shared.join("out")).is_empty() && names(&shared.join("app/back")).is_empty());
    assert!(fs::read(shared.join("out/file")).is_err() && fs::write(shared.join("out/new"), "").is_err());
    fs::remove_dir_all(shared.join("app")).unwrap();
    assert!(!Path::new(&beta.path("shared/app")).exists());
    assert!(Path::new(&beta.path("shared/kept/sub/file")).exists());

    alpha.ok(&["files", "off"]);
    wait_until("the drive is gone", || !sign.exists());
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn a_whole_disk_looks_as_it_does_there() {
    let name = "reach-test-disk";
    let (alpha, beta) = (Machine::start("alpha"), Machine::start(name));
    alpha.join(&beta, "user", &["--allow", "user"]);
    let (sign, drive) = show(&alpha, name, "Users");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let is_hidden = |path: PathBuf| path.metadata().unwrap().file_attributes() & 2 != 0;
        assert!(!is_hidden(drive.join("C")) && is_hidden(drive.join(r"C\ProgramData")));
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        let is_hidden = |path: PathBuf| path.symlink_metadata().unwrap().st_flags() & 0x8000 != 0;
        assert!(!is_hidden(drive.join("Users")) && is_hidden(drive.join("bin")));
        // A Mac that goes by number takes these two for one file, and can delete the wrong one.
        fs::write(beta.path("one"), "").unwrap();
        fs::hard_link(beta.path("one"), beta.path("two")).unwrap();
        let number = |name| drive.join(&beta.path(name)[1..]).metadata().unwrap().st_ino();
        assert_ne!(number("one"), number("two"));
    }

    // Alpha does not pass on what it gets from beta.
    #[cfg(target_os = "macos")]
    beta.refused(&["copy", &format!("alpha:{}/etc/hosts", drive.display()), &beta.path("x")], "on another machine");

    alpha.ok(&["files", "off"]);
    wait_until("the drive is gone", || !sign.exists());
}

#[test]
fn rights_hold() {
    let (alpha, beta) = pair();
    let gamma = Machine::start("gamma");
    gamma.join(&beta, "drop", &[]);
    fs::write(gamma.path("mine"), "mine").unwrap();
    let mine = &gamma.path("mine");

    // Beta may only look at alpha.
    fs::write(alpha.path("shared/note"), "seen").unwrap();
    beta.ok(&["copy", &alpha.remote("shared/note"), &beta.path("note")]);
    assert_eq!(fs::read_to_string(beta.path("note")).unwrap(), "seen");
    beta.refused(&["copy", &beta.path("note"), &alpha.remote("shared/note")], "not allowed");
    beta.refused(&["run", "alpha", "echo no"], "not allowed");
    if cfg!(windows) {
        beta.refused(&["copy", r"alpha:\\localhost\share\x", &beta.path("x")], "not on a drive");
    }

    // Gamma may use one folder on beta, however a path is written.
    gamma.ok(&["copy", mine, &beta.remote("shared/mine")]);
    assert_eq!(fs::read_to_string(beta.path("shared/mine")).unwrap(), "mine");
    for outside in ["note", "shared/../note", "shared/../new", "new/x"] {
        gamma.refused(&["copy", mine, &beta.remote(outside)], "outside your folders");
    }
    gamma.refused(&["copy", &beta.remote("note"), &gamma.path("taken")], "outside your folders");
    let (link, target) = (beta.path("shared/out"), beta.path(""));
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    assert!(Command::new("cmd").args(["/c", "mklink", "/J", &link, &target]).output().unwrap().status.success());
    gamma.refused(&["copy", mine, &beta.remote("shared/out/planted")], "outside your folders");
    fs::create_dir(gamma.path("out")).unwrap();
    fs::write(gamma.path("out/planted"), "x").unwrap();
    gamma.refused(&["copy", &gamma.path("out"), &beta.remote("shared")], "is a link");
    assert!(!Path::new(&beta.path("planted")).exists());

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/", gamma.path("out/link")).unwrap();
        gamma.refused(&["copy", &gamma.path("out"), &beta.remote("shared/new/")], "links stay out");
        assert!(fs::symlink_metadata(beta.path("shared/new/out/link")).is_err());
    }

    // Nobody reads or replaces reach's own folder, not even as part of a larger one.
    beta.refused(&["copy", &alpha.remote("user/key"), &beta.path("key")], "own keys");
    beta.ok(&["copy", &alpha.remote(""), &beta.path("whole")]);
    assert!(Path::new(&beta.path("whole/shared/note")).exists() && !Path::new(&beta.path("whole/user")).exists());
    let before = fs::read(beta.path("user/config.toml")).unwrap();
    let fake = alpha.path(&format!("fake/{}", beta.dir.file_name().unwrap().to_str().unwrap()));
    fs::create_dir_all(Path::new(&fake).join("user")).unwrap();
    fs::write(Path::new(&fake).join("user/config.toml"), "").unwrap();
    alpha.run(&["copy", &fake, &format!("beta:{}", beta.dir.parent().unwrap().display())]);
    assert_eq!(fs::read(beta.path("user/config.toml")).unwrap(), before);

    // A change applies at once, and a code works once.
    beta.ok(&["allow", "gamma"]);
    gamma.refused(&["copy", mine, &beta.remote("shared/mine")], "not allowed");
    let code = beta.ok(&["invite"]);
    let join: Vec<_> = code.split(' ').skip(1).collect();
    gamma.ok(&join);
    alpha.refused(&join, "not valid any more");
}

/// Only here, since no question comes up on Linux.
#[cfg(target_os = "linux")]
#[test]
fn nothing_changes_without_a_yes() {
    let (alpha, beta) = pair();
    fs::write(beta.path("note"), "seen").unwrap();
    beta.ok(&["mode", "ask"]);
    alpha.refused(&["run", "beta", "echo no"], "asks its person first");
    alpha.refused(&["copy", &alpha.path("user/config.toml"), &beta.remote("planted")], "asks its person first");
    assert!(!Path::new(&beta.path("planted")).exists());
    alpha.ok(&["copy", &beta.remote("note"), &alpha.path("note")]);
    beta.ok(&["mode", "bypass"]);
    alpha.ok(&["run", "beta", "echo yes"]);
}

/// All paths below a folder, with the content of the files.
fn content(root: &str) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let (mut all, mut folders) = (BTreeMap::new(), vec![PathBuf::from(root)]);
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            all.insert(path.strip_prefix(root).unwrap().to_owned(), fs::read(&path).ok());
            if path.is_dir() {
                folders.push(path);
            }
        }
    }
    all
}

#[test]
fn copies_folders_and_only_what_changed() {
    let (alpha, beta) = pair();
    fs::create_dir_all(alpha.path("tree/deep/er")).unwrap();
    fs::create_dir(alpha.path("tree/empty")).unwrap();
    fs::write(alpha.path("tree/small ümläut.txt"), "x").unwrap();
    fs::write(alpha.path("tree/deep/er/text"), "same line\n".repeat(400_000)).unwrap();
    let noise: Vec<u8> = (0..9_000_001u32).map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    fs::write(alpha.path("tree/noise"), &noise).unwrap();
    // Far more than are handled at once. The first is empty.
    for n in 0..97 {
        fs::write(alpha.path(&format!("tree/deep/{n}")), "x".repeat(n)).unwrap();
    }

    // Its program goes on writing it.
    let mut log = fs::File::create(alpha.path("tree/log")).unwrap();

    // Like `cp`: into a folder that exists or is written like one, else under the new name.
    let copy = || alpha.ok(&["copy", &alpha.path("tree"), &beta.remote("shared")]);
    let first = copy();
    assert!(first.starts_with("101 files"), "{first}");
    fs::write(alpha.path("tree/small ümläut.txt"), "changed").unwrap();
    log.write_all(b"line").unwrap();
    let second = copy();
    assert!(second.starts_with("2 files") && second.contains("99 already"), "{second}");
    alpha.ok(&["copy", &beta.remote("shared/tree"), &alpha.path("back")]);
    assert!(content(&alpha.path("back")) == content(&alpha.path("tree")));
    alpha.ok(&["copy", &alpha.path("tree/noise"), &format!("{}/", beta.remote("made"))]);
    assert!(fs::read(beta.path("made/noise")).unwrap() == noise);

    // One that cannot be read is named, and the others still arrive.
    let locked = alpha.path("tree/deep/1");
    #[cfg(windows)]
    let _held = std::os::windows::fs::OpenOptionsExt::share_mode(fs::OpenOptions::new().read(true), 0).open(&locked);
    #[cfg(unix)]
    fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    alpha.refused(&["copy", &alpha.path("tree"), &beta.remote("partly")], "1: ");
    assert_eq!(content(&beta.path("partly")).len(), content(&beta.path("shared/tree")).len() - 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(alpha.path("tree/noise"), PermissionsExt::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("deep/0", alpha.path("tree/link")).unwrap();
        fs::set_permissions(&locked, PermissionsExt::from_mode(0o644)).unwrap();
        copy();
        assert_eq!(fs::metadata(beta.path("shared/tree/noise")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read_link(beta.path("shared/tree/link")).unwrap(), Path::new("deep/0"));
    }
}

#[test]
fn keeps_a_folder_like_the_one_here() {
    let (alpha, beta) = pair();
    alpha.put("app/.gitignore", "built\n");
    // Neither counts for git.
    alpha.put(".gitignore", "*");
    alpha.put("app/.ignore", "a");
    for file in ["app/built/x", "app/.git/HEAD", "app/a", "app/Name", "app/deep/er/b", "app/was"] {
        alpha.put(file, "1");
    }
    beta.put("app/deep/theirs", "kept");

    let mut agent = Mcp::start(&alpha);
    let folders = json!({"from": alpha.path("app"), "to": beta.remote("app")});
    assert!(agent.call("sync", folders.clone()).starts_with("Copied 6 files"));
    let expected = |files: &[(&str, &str)]| {
        let always = [(".gitignore", "built\n"), (".ignore", "a"), ("deep/theirs", "kept")];
        let files = always.iter().chain(files).map(|(file, text)| (file.into(), Some(text.as_bytes().to_vec())));
        let mut there = content(&beta.path("app"));
        there.retain(|_, text| text.is_some());
        assert_eq!(there, files.collect::<BTreeMap<_, _>>());
    };
    expected(&[("Name", "1"), ("a", "1"), ("deep/er/b", "1"), ("was", "1")]);

    alpha.put("app/a", "changed");
    fs::rename(alpha.path("app/Name"), alpha.path("app/name")).unwrap();
    fs::remove_dir_all(alpha.path("app/deep")).unwrap();
    fs::remove_file(alpha.path("app/was")).unwrap();
    alpha.put("app/was/now", "1");
    // Another agent, which was not here for the first time.
    let mut other = Mcp::start(&alpha);
    assert_eq!(other.call("sync", folders.clone()), "Copied 3 files, 0.0 MB, 2 already up to date, 3 removed.");
    expected(&[("a", "changed"), ("name", "1"), ("was/now", "1")]);
    fs::remove_dir_all(alpha.path("app/was")).unwrap();
    // With another spelling of the same folder.
    let same = json!({"from": alpha.path("app") + "/", "to": beta.remote("app")});
    assert_eq!(agent.call("sync", same), "Copied 0 files, 0.0 MB, 4 already up to date, 1 removed.");
    expected(&[("a", "changed"), ("name", "1")]);
    // What git ignores from now on is still here, so it stays there.
    alpha.put("app/.gitignore", "built\nname\n");
    assert_eq!(agent.call("sync", folders.clone()), "Copied 1 files, 0.0 MB, 2 already up to date.");
    fs::remove_file(alpha.path("app/name")).unwrap();
    assert_eq!(agent.call("sync", folders), "Copied 0 files, 0.0 MB, 3 already up to date, 1 removed.");
    for home in ["beta:", "beta:~", "beta:.", &format!("{}/", beta.remote("app"))] {
        alpha.refused(&["sync", &alpha.path("app"), home], "name the folder itself");
    }

    let mut following = reach(&alpha.dir, &["sync", &alpha.path("app"), &beta.remote("app")]).spawn().unwrap();
    // It may start to look only after this change, and then finds it at the start.
    alpha.put("app/later", "1");
    wait_until("it is there", || Path::new(&beta.path("app/later")).exists());
    alpha.put("app/built/x", "ignored");
    alpha.put("app/later", "22");
    wait_until("the change is there", || fs::read(beta.path("app/later")).unwrap() == b"22");
    fs::remove_file(alpha.path("app/later")).unwrap();
    wait_until("it is gone", || !Path::new(&beta.path("app/later")).exists());
    fs::rename(alpha.path("app"), alpha.path("old")).unwrap();
    for file in ["app/new", "app/newer"] {
        alpha.put(file, "1");
        wait_until("a folder made again is followed", || Path::new(&beta.path(file)).exists());
    }
    let _ = (following.kill(), following.wait());
    assert!(!Path::new(&beta.path("app/built")).exists());
    beta.refused(&["sync", &beta.path("app"), &alpha.remote("app")], "not allowed");
}

#[test]
fn finds_files() {
    let (alpha, beta) = pair();
    for (file, text) in [
        ("shared/one.rs", "first\nlet Needle = 1;\n"),
        ("shared/deep/two.txt", "a needle in a haystack"),
        ("shared/.hidden.rs", "needle"),
        ("shared/.gitignore", "ignored.rs"),
        (if cfg!(target_os = "linux") { "shared/ignored.rs" } else { "shared/Ignored.rs" }, "needle"),
        ("shared/binary", "needle\0"),
        ("shared/windows.txt", "first\r\nlast\r\n"),
        ("outside.rs", "needle"),
        ("user/needle.rs", "needle"),
    ] {
        beta.put(file, text);
    }
    let search = |args: &[&str]| alpha.ok(&[&["search", &beta.remote("")], args].concat());
    let (one, two) = (beta.path("shared/one.rs"), beta.path("shared/deep/two.txt"));
    let outside = beta.path("outside.rs");
    let all = format!("{outside}\n  1: needle\n{two}\n  1: a needle in a haystack\n{one}\n  2: let Needle = 1;");
    assert_eq!(search(&["needle"]), all);
    assert_eq!(search(&[r"Needle\s=", "--name", "*.RS"]), format!("{one}\n  2: let Needle = 1;"));
    assert_eq!(search(&["--name", "*.rs"]), format!("{outside}\n{one}"));
    assert_eq!(search(&["^last$"]), format!("{}\n  2: last", beta.path("shared/windows.txt")));
    assert_eq!(search(&["nothing like it"]), "Nothing found.");
    alpha.refused(&["search", &beta.remote(""), "("], "regex");
    fs::write(beta.path("shared/many"), "needle\n".repeat(5000)).unwrap();
    assert!(search(&["needle"]).lines().count() < 220);

    let gamma = Machine::start("gamma");
    gamma.join(&beta, "drop", &[]);
    gamma.refused(&["search", &beta.remote(""), "needle"], "outside your folders");
    assert!(gamma.ok(&["search", &beta.remote("shared"), "--name", "*.rs"]).ends_with("one.rs"));
}

struct Mcp {
    server: Child,
    answers: BufReader<ChildStdout>,
    asked: u64,
}

impl Mcp {
    fn start(machine: &Machine) -> Mcp {
        let mut server = reach(&machine.dir, &["mcp"]);
        let mut server = server.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let answers = BufReader::new(server.stdout.take().unwrap());
        let mut mcp = Mcp { server, answers, asked: 0 };
        mcp.ask("initialize", json!({"protocolVersion": "2025-06-18"}));
        mcp
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.asked += 1;
        let message = json!({"jsonrpc": "2.0", "id": self.asked, "method": method, "params": params});
        writeln!(self.server.stdin.as_mut().unwrap(), "{message}").unwrap();
        let mut line = String::new();
        self.answers.read_line(&mut line).unwrap();
        let mut answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["id"], self.asked);
        answer["result"].take()
    }

    fn call(&mut self, tool: &str, arguments: Value) -> String {
        let result = self.ask("tools/call", json!({"name": tool, "arguments": arguments}));
        result["content"][0]["text"].as_str().unwrap().to_owned()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.server.kill();
    }
}

#[test]
fn agents_run_commands_and_jobs() {
    let (alpha, _beta) = pair();
    let mut agent = Mcp::start(&alpha);
    assert_eq!(agent.ask("tools/list", json!({}))["tools"].as_array().unwrap().len(), 11);
    assert!(agent.call("machines", json!({})).contains("beta"));
    assert_eq!(agent.call("run", json!({"machine": "beta", "command": "echo hi"})), "hi");
    let print = format!("{PYTHON} -c \"print('0123456789' * 300000)\"");
    let shell = if cfg!(windows) { "cmd" } else { "sh" };
    let long = agent.call("run", json!({"machine": "beta", "command": print, "shell": shell}));
    assert!(long.len() < 31_000 && long.matches("left out").count() == 1, "{}", long.len());

    // Another session of the same machine can pick up a job and stop it.
    let left = agent.call("run", json!({"machine": "beta", "command": "echo started; sleep 60", "wait": 0}));
    let job: u64 = left.split("still running as job ").nth(1).unwrap().split(';').next().unwrap().parse().unwrap();
    drop(agent);
    let mut agent = Mcp::start(&alpha);
    assert!(agent.call("job", json!({"machine": "beta"})).contains(&format!("{job}: running")));
    let mut job = |more: Value| {
        let mut arguments = json!({"machine": "beta", "job": job, "wait": 0});
        arguments.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        agent.call("job", arguments)
    };
    wait_until("it prints", || job(json!({})).contains("started"));
    assert!(job(json!({"stop": true, "wait": 20})).contains("ended with"));
}

#[test]
fn agents_read_and_change_files() {
    let (alpha, beta) = pair();
    let mut agent = Mcp::start(&alpha);
    let file = beta.path("agent.txt");
    let mut edit =
        |old: &str, new: &str| agent.call("edit", json!({"machine": "beta", "path": file, "old": old, "new": new}));
    fs::write(&file, "one two one").unwrap();
    assert!(edit("one", "1").contains("2 times"));
    edit("two", "2");
    assert_eq!(fs::read(&file).unwrap(), b"one 2 one");
    // Windows line ends are kept, though agents write plain ones.
    fs::write(&file, "a\r\nb\r\nc\r\n").unwrap();
    edit("a\nb", "x\ny");
    assert_eq!(fs::read(&file).unwrap(), b"x\r\ny\r\nc\r\n");

    agent.call("write", json!({"machine": "beta", "path": beta.path("new/note"), "content": "written"}));
    assert_eq!(agent.call("read", json!({"machine": "beta", "path": beta.path("new/note")})), "written");
    assert!(agent.call("read", json!({"machine": "beta", "path": beta.dir})).contains("shared/"));
    fs::write(beta.path("big.png"), vec![0; 9 << 20]).unwrap();
    assert!(agent.call("read", json!({"machine": "beta", "path": beta.path("big.png")})).contains("over 8 MB"));
}

#[test]
fn forwards_ports() {
    let (alpha, _beta) = pair();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for tcp in server.incoming() {
            std::thread::spawn(move || {
                let mut tcp = tcp.unwrap();
                let mut line = String::new();
                let _ = BufReader::new(tcp.try_clone().unwrap()).read_line(&mut line);
                let _ = tcp.write_all(format!("got {line}").as_bytes());
            });
        }
    });
    for reverse in [&[][..], &["--reverse"]] {
        alpha.refused(&[&["forward", "gamma", "1"], reverse].concat(), "no machine called");
        alpha.refused(&[&["forward", "beta", &format!("{port}:{port}")], reverse].concat(), "is taken");
        let mut forward = reach(&alpha.dir, &[&["forward", "beta", &port.to_string()], reverse].concat());
        let mut forward = forward.stdout(Stdio::piped()).spawn().unwrap();
        let mut said = String::new();
        BufReader::new(forward.stdout.take().unwrap()).read_line(&mut said).unwrap();
        let opened: u16 = said.split([':', ' ']).nth(1).unwrap().parse().unwrap();
        assert!(opened != port, "{said}");
        // Some of them wait their turn, since each says something only once all are connected.
        let mut all: Vec<_> = (0..10).map(|_| TcpStream::connect(("127.0.0.1", opened)).unwrap()).collect();
        for (number, tcp) in all.iter_mut().enumerate().rev() {
            tcp.write_all(format!("{number}\n").as_bytes()).unwrap();
            let mut line = String::new();
            BufReader::new(tcp).read_line(&mut line).unwrap();
            assert_eq!(line, format!("got {number}\n"), "{said}");
        }
        let _ = (forward.kill(), forward.wait());
        wait_until("the port is closed", || TcpStream::connect(("127.0.0.1", opened)).is_err());
    }
}

#[test]
fn opens_a_terminal() {
    let (alpha, _beta) = pair();
    let mut terminal = reach(&alpha.dir, &["shell", "beta"]);
    let mut terminal = terminal.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    // Windows first asks where the cursor is, as it would ask a real terminal.
    let keys = if cfg!(windows) { "\x1b[1;1Recho mark-$(40+2)\rexit 5\r" } else { "echo mark-$((40+2))\nexit 5\n" };
    let mut keyboard = terminal.stdin.take().unwrap();
    keyboard.write_all(keys.as_bytes()).unwrap();
    let output = terminal.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("mark-42"));
    assert_eq!(output.status.code(), Some(5));
}
