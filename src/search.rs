//! Finds files by name and by what is in them, with the rules of ripgrep: hidden files and what git ignores stay out.

use std::{
    fmt::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use grep_matcher::LineTerminator;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder, sinks::Lossy};
use ignore::{WalkState, overrides::OverrideBuilder};

use crate::{config::is_private, files::walk_like_git};

const MAX_FOUND: usize = 200;
/// Of one line, since a file that a program made can have everything in one.
const MAX_LINE: usize = 300;

/// Of one thread, for a line or for the regular expression.
const MAX_MEMORY: usize = 16 << 20;

/// `text` is a regular expression and `name` a pattern like `*.rs`. Ends early once nobody waits for it.
pub fn search(root: &Path, text: Option<&str>, name: Option<&str>, awaited: &AtomicBool) -> Result<String> {
    root.metadata().with_context(|| format!("cannot open {}", root.display()))?;
    let mut matcher = RegexMatcherBuilder::new();
    // Each thread has a cache of this size, and by default it could grow to 1 GB.
    matcher.case_smart(true).crlf(true).dfa_size_limit(MAX_MEMORY);
    let matcher = text.map(|text| matcher.build(text)).transpose()?;
    let mut names = OverrideBuilder::new(root);
    names.case_insensitive(true)?;
    match (name, text) {
        (Some(name), _) => drop(names.add(name)?),
        (None, None) => bail!("give a text or a name to look for"),
        (None, Some(_)) => {}
    }
    // Not given to the walk, where a name that fits would bring back hidden files and what git ignores.
    let names = names.build()?;
    let walk = walk_like_git(root)
        // A `.git` file can name any path, even one on the network, and this would open it.
        .git_exclude(false)
        .filter_entry(|entry| !(entry.file_type().is_some_and(|t| t.is_dir()) && is_private(entry.path())))
        .build_parallel();

    let (found, count) = (Mutex::new(Vec::<(PathBuf, String)>::new()), AtomicUsize::new(0));
    walk.run(|| {
        let mut searcher = SearcherBuilder::new();
        let searcher = searcher
            .line_terminator(LineTerminator::crlf())
            .binary_detection(BinaryDetection::quit(0))
            .heap_limit(Some(MAX_MEMORY));
        let mut searcher = searcher.build();
        let (names, matcher, found, count) = (&names, &matcher, &found, &count);
        Box::new(move |entry| {
            if !awaited.load(Ordering::Relaxed) || count.load(Ordering::Relaxed) >= MAX_FOUND {
                return WalkState::Quit;
            }
            let Some(entry) = entry.ok().filter(|e| e.file_type().is_some_and(|t| t.is_file())) else {
                return WalkState::Continue;
            };
            if names.matched(entry.path(), false).is_ignore() {
                return WalkState::Continue;
            }
            let mut lines = String::new();
            if let Some(matcher) = matcher {
                let each = Lossy(|number, line| {
                    let line = line.trim();
                    let _ = write!(lines, "\n  {number}: {}", &line[..line.floor_char_boundary(MAX_LINE)]);
                    Ok(count.fetch_add(1, Ordering::Relaxed) + 1 < MAX_FOUND)
                });
                // A file that cannot be read has nothing to show.
                let _ = searcher.search_path(matcher, entry.path(), each);
                if lines.is_empty() {
                    return WalkState::Continue;
                }
            } else {
                count.fetch_add(1, Ordering::Relaxed);
            }
            found.lock().unwrap().push((entry.into_path(), lines));
            WalkState::Continue
        })
    });
    let mut found = found.into_inner().unwrap();
    found.sort();
    let mut shown: Vec<String> = found.iter().map(|(path, lines)| format!("{}{lines}", path.display())).collect();
    if shown.is_empty() {
        shown.push("Nothing found.".into());
    }
    if count.into_inner() >= MAX_FOUND {
        shown.push(format!("[stopped after {MAX_FOUND}: look for something narrower]"));
    }
    Ok(shown.join("\n"))
}
