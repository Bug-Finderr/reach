//! What the person at this machine is asked and shown when another machine uses it. `Mode` says how much they are asked.

#![cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};

use crate::{
    config::{Mode, Scope},
    net::Id,
    run::Stop,
    ui,
};

/// The screen or the files are asked for again once nobody used them for this long.
const IDLE: Duration = Duration::from_secs(600);
/// How long a no to those, or an answer about the network, holds without asking again.
const HOLD: Duration = Duration::from_secs(60);
const LONGER: Duration = Duration::from_secs(15 * 60);
/// How long the screen stays lit after it was used, since agents think between two clicks.
const LINGER: Duration = Duration::from_secs(20);

pub struct Question {
    pub title: String,
    pub text: String,
    pub yes: &'static str,
    /// Yes, for the next 15 minutes too.
    pub longer: Option<&'static str>,
    pub no: &'static str,
    pub seconds: u32,
    /// What happens without an answer.
    pub otherwise: bool,
}

impl Question {
    pub fn text(&self, left: u32) -> String {
        let end = if self.otherwise { "Goes ahead" } else { "Refused" };
        format!("{}\n\n{end} in {left} s if you do nothing.", self.text)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    Longer,
    No,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum About {
    Screen,
    Files,
    Everything,
    Network,
}

/// Until when an answer holds, in the mode it was given in.
type Answers = HashMap<(Id, About, Mode), (Instant, bool)>;

pub struct Person {
    scope: Scope,
    /// Held while a question is open: one at a time.
    asking: tokio::sync::Mutex<()>,
    answers: Mutex<Answers>,
    lit_until: Mutex<Option<Instant>>,
}

impl Person {
    pub fn new(scope: Scope) -> Arc<Person> {
        Arc::new(Person {
            scope,
            asking: Default::default(),
            answers: Default::default(),
            lit_until: Default::default(),
        })
    }

    fn mode(&self) -> Mode {
        self.scope.load().map_or(Mode::Ask, |config| config.mode)
    }

    fn known(&self, id: Id, about: About, mode: Mode) -> Option<bool> {
        let answers = self.answers.lock().unwrap();
        answers.get(&(id, about, mode)).filter(|(until, _)| *until > Instant::now()).map(|(_, yes)| *yes)
    }

    fn remember(&self, id: Id, about: About, mode: Mode, yes: bool, how_long: Duration) {
        self.answers.lock().unwrap().insert((id, about, mode), (Instant::now() + how_long, yes));
    }

    /// A machine whose rights changed starts over.
    pub fn forget(&self, id: Id) {
        self.answers.lock().unwrap().retain(|(of, _, _), _| *of != id);
    }

    async fn ask(&self, question: Question) -> Result<Answer> {
        let (seconds, otherwise) = (question.seconds, question.otherwise);
        let open = Arc::new(AtomicBool::new(true));
        // The question also closes when nobody waits for the answer any more, such as when the cable is back.
        let still_open = open.clone();
        let _close = Stop(Some(move || still_open.store(false, Ordering::Relaxed)));
        let scope = self.scope;
        match tokio::task::spawn_blocking(move || ui::ask(scope, &question, &open)).await? {
            Ok(Some(Answer::No)) => bail!("not allowed: the person at this machine said no"),
            Ok(Some(yes)) => Ok(yes),
            Ok(None) | Err(_) if otherwise => Ok(Answer::Yes),
            Ok(None) => bail!("not allowed: nobody at this machine answered within {seconds} s"),
            Err(e) => bail!("not allowed: this machine asks its person first, and cannot: {e:#}"),
        }
    }

    /// Whether a copy that lost its cable may go on over the network.
    pub async fn allows_network(&self, id: Id, machine: &str, what: &str) -> bool {
        let mode = self.mode();
        if mode == Mode::Bypass {
            return true;
        }
        let _one = self.asking.lock().await;
        if let Some(yes) = self.known(id, About::Network, mode) {
            return yes;
        }
        let question = Question {
            title: format!("The cable to {machine} is unplugged"),
            text: format!("Go on copying {what} over the network? It can be slower."),
            yes: "Use the network",
            longer: None,
            no: "Wait for the cable",
            seconds: 10,
            otherwise: true,
        };
        let yes = self.ask(question).await.is_ok();
        self.remember(id, About::Network, mode, yes, HOLD);
        yes
    }

    /// For every use of the screen. `control` says whether the machine may do more than look.
    pub async fn allows_screen(&self, id: Id, name: &str, control: bool) -> Result<()> {
        let mode = self.mode();
        if mode == Mode::Bypass {
            return Ok(());
        }
        let patient = mode == Mode::Ask;
        let question = Question {
            title: format!("{name} wants to use this computer"),
            text: if control {
                "It will see the screen and use the mouse and keyboard."
            } else {
                "It will see the screen."
            }
            .into(),
            yes: "Allow",
            longer: None,
            no: "Don't allow",
            seconds: if patient { 30 } else { 5 },
            otherwise: !patient,
        };
        self.allows_use(id, About::Screen, mode, question).await
    }

    /// For every change through a network drive, where copying a folder is thousands of them.
    pub async fn allows_files(&self, id: Id, name: &str, what: &str) -> Result<()> {
        let mode = self.mode();
        if mode != Mode::Ask {
            return Ok(());
        }
        let question = Question {
            title: format!("{name} wants to change files here"),
            text: format!("{what}\n\nA yes holds until it has changed nothing for 10 minutes."),
            yes: "Allow",
            longer: None,
            no: "Don't allow",
            seconds: 20, // a Mac gives up on its drive after 30
            otherwise: false,
        };
        self.allows_use(id, About::Files, mode, question).await
    }

    /// An answer holds for as long as the use goes on.
    async fn allows_use(&self, id: Id, about: About, mode: Mode, question: Question) -> Result<()> {
        let known = || {
            if self.known(id, About::Everything, mode) == Some(true) {
                return Some(Ok(()));
            }
            Some(if self.known(id, about, mode)? {
                self.remember(id, about, mode, true, IDLE);
                Ok(())
            } else {
                Err(anyhow!("not allowed: the person at this machine said no a moment ago"))
            })
        };
        // The screen waits also with a yes at hand: no machine may click on an open question.
        if about == About::Files
            && let Some(answer) = known()
        {
            return answer;
        }
        let _one = self.asking.lock().await;
        if let Some(answer) = known() {
            return answer;
        }
        let answer = self.ask(question).await;
        self.remember(id, about, mode, answer.is_ok(), if answer.is_ok() { IDLE } else { HOLD });
        answer.map(drop)
    }

    /// For commands, changes to files and connections. `what` says it in one line.
    pub async fn allows_change(&self, id: Id, name: &str, what: &str) -> Result<()> {
        let free = || self.mode() != Mode::Ask || self.known(id, About::Everything, Mode::Ask) == Some(true);
        if free() {
            return Ok(());
        }
        let _one = self.asking.lock().await;
        if free() {
            return Ok(());
        }
        let role = if self.scope == Scope::System { "as an administrator" } else { "here" };
        let question = Question {
            title: format!("{name} wants to do this {role}"),
            text: what.into(),
            yes: "Allow",
            longer: Some("Allow all for 15 minutes"),
            no: "Don't allow",
            seconds: 30,
            otherwise: false,
        };
        if self.ask(question).await? == Answer::Longer {
            self.remember(id, About::Everything, Mode::Ask, true, LONGER);
        }
        Ok(())
    }

    /// Lights up the edges of the screen, until it has not been used for a while.
    pub fn light(self: &Arc<Self>) {
        let lit = self.lit_until.lock().unwrap().replace(Instant::now() + LINGER).is_some();
        if lit || cfg!(not(any(windows, target_os = "macos"))) {
            return;
        }
        let person = self.clone();
        tokio::spawn(async move {
            // A process of its own, because macOS draws only from a program's first thread. It ends with its input.
            let started = std::env::current_exe().and_then(|program| {
                let mut light = tokio::process::Command::new(program);
                light.arg("glow").stdin(std::process::Stdio::piped());
                #[cfg(windows)]
                light.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
                light.spawn()
            });
            let lit_until = || {
                let mut until = person.lit_until.lock().unwrap();
                until.take_if(|until| *until <= Instant::now());
                *until
            };
            while let Some(until) = lit_until() {
                tokio::time::sleep_until(until.into()).await;
            }
            if let Ok(mut light) = started {
                let _ = light.wait().await; // closes its input first
            }
        });
    }
}
