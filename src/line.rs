//! A stream that outlives the connection under it. Each side keeps what the other has not confirmed yet, so after a
//! break both go on over a new connection, exactly where the old one stopped.

use std::{
    collections::VecDeque,
    future::{Future, pending},
    io,
    pin::Pin,
    sync::Mutex,
    task::{Context as Task, Poll},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf, duplex},
    sync::{Notify, watch},
    time::{MissedTickBehavior, interval, timeout},
};

use crate::wire::{HEAD, Kind, Reader, Stream, Writer, read_head, send};

/// Unconfirmed data to hold on each side, which is more than a fast link carries between two confirmations.
const KEEP: usize = 8 << 20;
const PIECE: usize = 256 << 10;
const CONFIRM: u64 = 1 << 20;
const BEAT: Duration = Duration::from_secs(1);
/// Each side says something with every beat, so this much silence means that the connection is dead.
const SILENCE: Duration = Duration::from_secs(4);

/// Where a stream gets its connections from.
pub trait Source: Send {
    /// The next connection, and how much the other side has. None gives up. Once the program here has left, a
    /// connection only serves to tell the other side.
    fn next(&mut self, got: u64, program: &mut Program) -> impl Future<Output = Option<(Stream, u64)>> + Send;
    /// Ends when the connection in use should be left for another one.
    fn better(&mut self) -> impl Future<Output = ()> + Send;
}

pub fn open(source: impl Source + 'static) -> Stream {
    let ((r, to), (w, from), (here, program)) = (duplex(1 << 20), duplex(1 << 20), watch::channel(()));
    tokio::spawn(carry(to, from, Program(program), source));
    Stream::new(Near { r, w, _here: here })
}

/// The program that uses a stream, as seen from the stream.
#[derive(Clone)]
pub struct Program(watch::Receiver<()>);

impl Program {
    pub fn has_left(&self) -> bool {
        self.0.has_changed().is_err()
    }

    pub async fn leaves(&mut self) {
        while self.0.changed().await.is_ok() {}
    }
}

/// The program's end of a stream.
struct Near {
    r: DuplexStream,
    w: DuplexStream,
    _here: watch::Sender<()>,
}

impl AsyncRead for Near {
    fn poll_read(mut self: Pin<&mut Self>, task: &mut Task, buf: &mut ReadBuf) -> Poll<io::Result<()>> {
        Pin::new(&mut self.r).poll_read(task, buf)
    }
}

impl AsyncWrite for Near {
    fn poll_write(mut self: Pin<&mut Self>, task: &mut Task, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.w).poll_write(task, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, task: &mut Task) -> Poll<io::Result<()>> {
        Pin::new(&mut self.w).poll_flush(task)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, task: &mut Task) -> Poll<io::Result<()>> {
        Pin::new(&mut self.w).poll_shutdown(task)
    }
}

/// Positions count the bytes sent, and one more for the end.
#[derive(Default)]
struct State {
    /// Sent, and not yet confirmed as passed on.
    kept: VecDeque<u8>,
    /// Position of the first byte in `kept`.
    start: u64,
    sent: u64,
    ended: bool,
    end_confirmed: bool,
    /// Said when the program here has left, and reads nothing more.
    goodbye: bool,
    /// Arrived, and not yet passed on to the program here.
    waiting: VecDeque<Vec<u8>>,
    got: u64,
    passed_on: u64,
    their_end: bool,
    their_goodbye: bool,
    /// Nothing more arrives.
    over: bool,
}

impl State {
    /// Checks a position that the other side says it has reached.
    fn check(&self, position: u64) -> Result<()> {
        if position < self.start || position > self.sent {
            bail!("the other side confirmed what it cannot have");
        }
        Ok(())
    }

    fn confirm(&mut self, position: u64) -> Result<()> {
        self.check(position)?;
        let data = (position - self.start).min(self.kept.len() as u64);
        self.kept.drain(..data as usize);
        self.start += data;
        self.end_confirmed |= position > self.start;
        Ok(())
    }

    fn piece(&self, position: u64) -> Vec<u8> {
        let (first, second) = self.kept.as_slices();
        let at = (position - self.start) as usize;
        let rest = first.get(at..).filter(|rest| !rest.is_empty()).or(second.get(at.saturating_sub(first.len())..));
        rest.map_or_else(Vec::new, |rest| rest[..rest.len().min(PIECE)].to_vec())
    }

    /// The other side has everything, and so has this one, unless nobody is left here to want it.
    fn complete(&self) -> bool {
        self.end_confirmed && (self.their_end || self.goodbye)
    }
}

#[derive(Default)]
struct Line {
    state: Mutex<State>,
    /// Wakes the sending half.
    news: Notify,
    /// Wakes the half that passes on.
    arrived: Notify,
}

async fn carry(to: DuplexStream, from: DuplexStream, program: Program, source: impl Source) {
    let line = Line::default();
    let talking = async {
        line.talk(from, program, source).await;
        line.state.lock().unwrap().over = true;
        line.arrived.notify_one();
    };
    // Apart: a program that does not read holds up neither what it sends, nor the news that the other side has left.
    tokio::join!(talking, line.pass_on(to));
}

impl Line {
    async fn talk(&self, mut from: DuplexStream, mut program: Program, mut source: impl Source) {
        let mut watched = program.clone();
        loop {
            let got = {
                let state = self.state.lock().unwrap();
                if state.complete() {
                    return;
                }
                state.got
            };
            let Some((mut connection, theirs)) = source.next(got, &mut program).await else { return };
            if self.state.lock().unwrap().check(theirs).is_err() {
                return;
            }
            let sending = async {
                // Not when it fails: the last words from the other side may still be on their way.
                if self.send(&mut connection.w, &mut from, &mut watched, theirs).await.is_err() {
                    pending::<()>().await;
                }
            };
            tokio::select! {
                () = sending => return,
                done = self.receive(&mut connection.r) => if done.unwrap_or(false) { return },
                () = source.better() => {}
            }
        }
    }

    async fn pass_on(&self, mut to: DuplexStream) {
        loop {
            let (piece, last) = {
                let mut state = self.state.lock().unwrap();
                (state.waiting.pop_front(), state.their_end || state.over)
            };
            match piece {
                Some(piece) => {
                    let _ = to.write_all(&piece).await; // fails when nobody is left to read it
                    self.state.lock().unwrap().passed_on += piece.len() as u64;
                    self.news.notify_one();
                }
                None if last => return,
                None => self.arrived.notified().await,
            }
        }
    }

    /// Ends once the program on the other side has left.
    async fn send(&self, w: &mut Writer, from: &mut DuplexStream, program: &mut Program, mut at: u64) -> Result<()> {
        let mut beat = interval(BEAT);
        beat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut buf = vec![0; PIECE];
        let (mut confirmed, mut due, mut end_sent, mut goodbye_sent) = (0, true, false, false);
        loop {
            let (piece, done, their_end, their_goodbye) = {
                let mut state = self.state.lock().unwrap();
                let piece = state.piece(at);
                at += piece.len() as u64;
                state.sent = state.sent.max(at);
                // After the end, there is nothing left to hold back.
                let done = if state.their_end { state.got } else { state.passed_on };
                (piece, done, state.their_end, state.their_goodbye)
            };
            if due || done - confirmed >= CONFIRM || their_end && done > confirmed {
                send(w, Kind::Got, &done.to_le_bytes()).await?;
                (due, confirmed) = (false, done);
            }
            if their_goodbye {
                return Ok(w.shutdown().await?);
            }
            if !piece.is_empty() {
                send(w, Kind::Data, &piece).await?;
                continue;
            }
            let left = program.has_left();
            let (ended, room) = {
                let mut state = self.state.lock().unwrap();
                if state.ended && !end_sent {
                    state.sent = state.start + state.kept.len() as u64 + 1;
                }
                (state.ended, left || state.kept.len() < KEEP)
            };
            if ended && !end_sent {
                send(w, Kind::Eof, &[]).await?;
                end_sent = true;
            }
            if ended && left && !goodbye_sent {
                send(w, Kind::Goodbye, &[]).await?;
                self.state.lock().unwrap().goodbye = true;
                goodbye_sent = true;
            }
            w.flush().await?;
            if self.state.lock().unwrap().complete() {
                w.shutdown().await?;
                pending::<()>().await; // until the other side has closed the connection too
            }
            tokio::select! {
                read = from.read(&mut buf), if room && !ended => {
                    let read = read.unwrap_or(0);
                    let mut state = self.state.lock().unwrap();
                    state.kept.extend(&buf[..read]);
                    state.ended = read == 0;
                }
                () = self.news.notified() => {}
                () = program.leaves(), if !left => {}
                _ = beat.tick() => due = true,
            }
        }
    }

    /// Returns whether the whole stream is done, and not only this connection.
    async fn receive(&self, r: &mut Reader) -> Result<bool> {
        // Of the data message at hand. Its bytes count as they come, so that even short connections get somewhere.
        let mut rest = 0;
        loop {
            if rest > 0 {
                let mut data = vec![0; rest.min(PIECE)];
                let n = some(r, &mut data).await?;
                if n == 0 {
                    return Ok(false);
                }
                data.truncate(n);
                rest -= n;
                let mut state = self.state.lock().unwrap();
                state.got += n as u64;
                if state.got - state.passed_on > 2 * KEEP as u64 {
                    bail!("the other side sends more than it may");
                }
                state.waiting.push_back(data);
                self.arrived.notify_one();
                continue;
            }
            let mut head = [0; HEAD];
            if !fill(r, &mut head).await? {
                return Ok(self.state.lock().unwrap().complete());
            }
            let (kind, len) = read_head(head)?;
            if kind == Kind::Data {
                rest = len;
                continue;
            }
            let mut data = vec![0; len];
            if !fill(r, &mut data).await? {
                return Ok(false);
            }
            match kind {
                Kind::Got => {
                    let position = data.try_into().ok().context("damaged data")?;
                    self.state.lock().unwrap().confirm(u64::from_le_bytes(position))?;
                }
                Kind::Eof => {
                    let mut state = self.state.lock().unwrap();
                    // It comes again on a new connection.
                    let first = !std::mem::replace(&mut state.their_end, true);
                    state.got += u64::from(first);
                    self.arrived.notify_one();
                }
                Kind::Goodbye => self.state.lock().unwrap().their_goodbye = true,
                kind => bail!("unexpected {kind:?} message"),
            }
            self.news.notify_one();
        }
    }
}

/// Returns 0 when the connection ended.
async fn some(r: &mut Reader, buf: &mut [u8]) -> Result<usize> {
    let read = timeout(SILENCE, r.read(buf)).await.context("the other side went silent")?;
    Ok(read.unwrap_or(0))
}

/// Returns false when the connection ended.
async fn fill(r: &mut Reader, buf: &mut [u8]) -> Result<bool> {
    let mut at = 0;
    while at < buf.len() {
        match some(r, &mut buf[at..]).await? {
            0 => return Ok(false),
            n => at += n,
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    /// Connections that both sides get at once. Like a real caller, one gives up when the other side is done.
    struct Breaking(mpsc::Receiver<(Stream, mpsc::Sender<u64>, mpsc::Receiver<u64>)>);

    impl Source for Breaking {
        async fn next(&mut self, got: u64, _: &mut Program) -> Option<(Stream, u64)> {
            let (stream, tell, mut hear) = self.0.recv().await?;
            tell.send(got).await.ok()?;
            Some((stream, hear.recv().await?))
        }

        async fn better(&mut self) {
            pending().await
        }
    }

    /// Joins two streams by connections that each end once they carried `limit` bytes to one side.
    fn joined(limit: u64) -> (Stream, Stream) {
        let ((to_a, a), (to_b, b)) = (mpsc::channel(1), mpsc::channel(1));
        tokio::spawn(async move {
            loop {
                let ((near, cut_near), (far, cut_far)) = (tokio::io::duplex(99_999), tokio::io::duplex(99_999));
                let ((tell_b, hear_a), (tell_a, hear_b)) = (mpsc::channel(1), mpsc::channel(1));
                if to_a.send((Stream::new(near), tell_b, hear_b)).await.is_err()
                    || to_b.send((Stream::new(far), tell_a, hear_a)).await.is_err()
                {
                    return;
                }
                let ((near_r, mut near_w), (far_r, mut far_w)) =
                    (tokio::io::split(cut_near), tokio::io::split(cut_far));
                let (mut near_r, mut far_r) = (near_r.take(limit), far_r.take(limit));
                let there = async { tokio::io::copy(&mut near_r, &mut far_w).await };
                let back = async { tokio::io::copy(&mut far_r, &mut near_w).await };
                tokio::select! { _ = there => {}, _ = back => {} }
            }
        });
        (open(Breaking(a)), open(Breaking(b)))
    }

    #[tokio::test]
    async fn nothing_is_lost_or_doubled_when_connections_break() {
        // One side only answers and leaves at once, as a command does that ends.
        for (limit, size) in [(700_001, 20_000_000), (9_999_999, 20_000_000), (999, 60_000), (300, 5000)] {
            let (mut a, mut b) = joined(limit);
            let sent: Vec<u8> = (0..size).map(|n: u32| (n.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
            let copy = sent.clone();
            tokio::spawn(async move {
                let mut question = [0; 3];
                a.r.read_exact(&mut question).await.unwrap();
                a.w.write_all(&copy).await.unwrap();
                a.w.flush().await.unwrap();
            });
            b.w.write_all(b"ask").await.unwrap();
            b.w.flush().await.unwrap();
            let mut received = Vec::new();
            timeout(Duration::from_secs(20), b.r.read_to_end(&mut received)).await.expect("it stopped").unwrap();
            assert!(received == sent, "{} of {} at {limit}", received.len(), sent.len());
        }
    }

    #[tokio::test]
    async fn one_side_may_read_only_after_it_has_sent_everything() {
        for limit in [u64::MAX, 3_000_001] {
            let (a, mut b) = joined(limit);
            let data = vec![7; 20_000_000];
            let (mut r, mut w, sent) = (a.r, a.w, data.clone());
            tokio::spawn(async move {
                w.write_all(&sent).await.unwrap();
                w.shutdown().await.unwrap();
            });
            let answer = tokio::spawn(async move {
                let mut all = Vec::new();
                r.read_to_end(&mut all).await.map(|_| all)
            });
            let late = async {
                b.w.write_all(&data).await.unwrap();
                b.w.shutdown().await.unwrap();
                let mut all = Vec::new();
                b.r.read_to_end(&mut all).await.unwrap();
                (all, answer.await.unwrap().unwrap())
            };
            let (there, back) = timeout(Duration::from_secs(20), late).await.expect("it stopped");
            assert!(there == data && back == data, "{} and {} at {limit}", there.len(), back.len());
        }
    }

    #[tokio::test]
    async fn a_sender_hears_that_the_reader_left() {
        let (mut a, mut b) = joined(u64::MAX);
        // It leaves while nobody takes what it says.
        let _ = timeout(Duration::from_secs(1), b.w.write_all(&vec![0; 30_000_000])).await;
        drop(b);
        let endless = async { while a.w.write_all(&[0; 100_000]).await.is_ok() {} };
        timeout(Duration::from_secs(5), endless).await.expect("it goes on for ever");
    }
}
