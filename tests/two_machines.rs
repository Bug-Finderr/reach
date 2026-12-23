//! Starts real instances with their own folders, pairs them, and uses one from the other through the real program.

use std::{
    fs,
    io::Write,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    thread::sleep,
    time::{Duration, Instant},
};

const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

struct Machine {
    dir: PathBuf,
    serving: Child,
}

impl Machine {
    fn start(name: &str) -> Machine {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let test = format!("reach-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(test);
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        fs::create_dir_all(dir.join("shared")).unwrap();
        fs::create_dir(dir.join("user")).unwrap();
        fs::write(dir.join("user/config.toml"), format!("name = \"{name}\"\nport = {port}\nlisten = \"127.0.0.1\"\n"))
            .unwrap();
        let serving = reach(&dir, &["serve"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let machine = Machine { dir, serving };
        wait_until("the instance is up", || machine.run(&["status"]).status.success());
        machine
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
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn reach(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_reach"));
    command.env("REACH_DIR", dir).args(args).stdin(Stdio::null());
    command
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(20), "waited too long until {what}");
        sleep(Duration::from_millis(50));
    }
}

/// Alpha may do everything on beta, and beta may do nothing on alpha.
fn pair() -> (Machine, Machine) {
    let (alpha, beta) = (Machine::start("alpha"), Machine::start("beta"));
    alpha.join(&beta, "user", &[]);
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
    wait_until("it runs", || Path::new(&beta.path("attached")).exists());
    beta.ok(&["remove", "alpha"]);
    wait_until("the caller has heard of it", || caller.try_wait().unwrap().is_some_and(|ended| !ended.success()));
    wait_until_silent(&beta, "attached");
    alpha.refused(&["run", "beta", "echo no"], "does not know you");
}

#[test]
fn rights_hold() {
    let (alpha, beta) = pair();
    let gamma = Machine::start("gamma");
    gamma.join(&beta, "user", &[]);
    beta.refused(&["run", "alpha", "echo no"], "not allowed");

    // A change applies at once, and a code works once.
    gamma.ok(&["run", "beta", "echo yes"]);
    beta.ok(&["allow", "gamma"]);
    gamma.refused(&["run", "beta", "echo no"], "not allowed");
    let code = beta.ok(&["invite"]);
    let join: Vec<_> = code.split(' ').skip(1).collect();
    gamma.ok(&join);
    alpha.refused(&join, "not valid any more");
}
