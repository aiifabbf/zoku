use std::{collections::VecDeque, ffi::CString, iter::once, os::fd::AsRawFd};

use async_signal::{Signal, Signals};
use nix::{
    libc::{TIOCSWINSZ, ioctl},
    pty::{ForkptyResult, Winsize, forkpty},
    sys::wait::waitpid,
    unistd::execvp,
};
use smol::{
    Unblock, block_on,
    channel::{Receiver, Sender, bounded, unbounded},
    fs::remove_file,
    future::FutureExt,
    io::{AsyncReadExt, AsyncWriteExt, split},
    net::unix::{UnixListener, UnixStream},
    spawn,
    stream::StreamExt,
};

const BUFFER_SIZE: usize = 4096; // bytes
const CHANNEL_SIZE: usize = 1_000; // messages
const REPLAY_SIZE: usize = 10_000; // lines

enum Message {
    Raw(Vec<u8>),
    Resize(u16, u16),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pat {
    Enter,
    Leave,
    Query,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Normal,
    Alternate,
}

struct Replay {
    mode: Mode,
    lines: VecDeque<Vec<u8>>,
    pending: Vec<u8>, // partial escape sequence carried across chunks
}

impl Default for Replay {
    fn default() -> Self {
        Self {
            mode: Mode::Normal,
            lines: VecDeque::new(),
            pending: Vec::new(),
        }
    }
}

const EMPTY: &[u8] = b"";
const ENTER_ALTERNATE: &[u8] = b"\x1b[?1049h";
const LEAVE_ALTERNATE: &[u8] = b"\x1b[?1049l";
const QUERY_COMMANDS: &[&[u8]] = &[
    b"\x1b[6n",  // query cursor position
    b"\x1b[5n",  // query terminal status
    b"\x1b[c",   // request device code
    b"\x1b[0c",  // request device code
    b"\x1b[18t", // request terminal window size
    b"\x1b[13t", // request terminal window position
    b"\x1b[>q",  // report xterm name and version
    b"\x1b[>0q", // report xterm name and version
];
const ESC: u8 = 0x1b;
const MAX_PATTERN: usize = ENTER_ALTERNATE.len(); // 8
// There are so many commands that can cause terminal emulator to respond: https://invisible-island.net/xterm/ctlseqs/ctlseqs.html
// Use regex automata for a complete solution?

fn match_pattern(input: &[u8], mode: Mode) -> Option<(usize, Pat)> {
    if input.first() != Some(&ESC) {
        return None;
    }
    match mode {
        Mode::Normal => {
            if input.starts_with(ENTER_ALTERNATE) {
                return Some((ENTER_ALTERNATE.len(), Pat::Enter));
            }
            if input.starts_with(LEAVE_ALTERNATE) {
                return Some((LEAVE_ALTERNATE.len(), Pat::Leave));
            }
            for q in QUERY_COMMANDS {
                if input.starts_with(q) {
                    return Some((q.len(), Pat::Query));
                }
            }
            None
        }
        Mode::Alternate => {
            if input.starts_with(LEAVE_ALTERNATE) {
                Some((LEAVE_ALTERNATE.len(), Pat::Leave))
            } else {
                None
            }
        }
    }
}

fn is_prefix(input: &[u8], mode: Mode) -> bool {
    if input.is_empty() || input[0] != ESC {
        return false;
    }
    match mode {
        Mode::Normal => {
            ENTER_ALTERNATE.starts_with(input)
                || LEAVE_ALTERNATE.starts_with(input)
                || QUERY_COMMANDS.iter().any(|q| q.starts_with(input))
        }
        Mode::Alternate => LEAVE_ALTERNATE.starts_with(input),
    }
}

impl Replay {
    fn apply(&mut self, pat: Pat) {
        match (self.mode, pat) {
            (Mode::Normal, Pat::Enter) => self.mode = Mode::Alternate,
            (Mode::Alternate, Pat::Leave) => self.mode = Mode::Normal,
            _ => {}
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let lines = &mut self.lines;
        let need_new = lines.back().is_none_or(|l| l.last() == Some(&b'\n'));
        if need_new {
            // Recycle the oldest line's allocation instead of allocating a new one.
            let mut line = if lines.len() >= REPLAY_SIZE {
                lines.pop_front().unwrap()
            } else {
                Vec::new()
            };
            line.clear();
            lines.push_back(line);
        }
        lines.back_mut().unwrap().extend_from_slice(bytes);
    }

    pub fn feed(mut self, bytes: &[u8]) -> Self {
        if bytes.is_empty() {
            return self;
        }

        let mut pos = 0;

        // Finish a sequence that was split across the previous chunk.
        if !self.pending.is_empty() {
            let plen = self.pending.len();
            let need = MAX_PATTERN - plen;
            let take = need.min(bytes.len());
            let mut buf = [0u8; MAX_PATTERN];
            buf[..plen].copy_from_slice(&self.pending);
            buf[plen..plen + take].copy_from_slice(&bytes[..take]);
            let n = plen + take;

            if let Some((mlen, pat)) = match_pattern(&buf[..n], self.mode) {
                self.apply(pat);
                self.pending.clear();
                pos = mlen - plen;
            } else if n < MAX_PATTERN && is_prefix(&buf[..n], self.mode) {
                self.pending.extend_from_slice(&bytes[..take]);
                return self;
            } else {
                // Not a sequence after all: it was ordinary text (in Normal mode).
                let mut pending = std::mem::take(&mut self.pending);
                if self.mode == Mode::Normal {
                    self.append(&pending);
                }
                pending.clear();
                self.pending = pending;
                pos = 0;
            }
        }

        loop {
            if pos >= bytes.len() {
                break;
            }
            match self.mode {
                Mode::Normal => {
                    let rest = &bytes[pos..];
                    let Some(off) = memchr::memchr2(b'\n', ESC, rest) else {
                        self.append(rest);
                        break;
                    };
                    if off > 0 {
                        self.append(&rest[..off]);
                    }
                    let i = pos + off;
                    if rest[off] == b'\n' {
                        self.append(b"\n");
                        pos = i + 1;
                    } else {
                        let esc_rest = &bytes[i..];
                        if let Some((mlen, pat)) = match_pattern(esc_rest, Mode::Normal) {
                            self.apply(pat);
                            pos = i + mlen;
                        } else if esc_rest.len() < MAX_PATTERN && is_prefix(esc_rest, Mode::Normal)
                        {
                            self.pending.extend_from_slice(esc_rest);
                            return self;
                        } else {
                            self.append(&[ESC]);
                            pos = i + 1;
                        }
                    }
                }
                Mode::Alternate => {
                    // Alternate-screen content is not replayed: truncating it
                    // would corrupt the screen, so we only watch for the
                    // sequence that leaves the alternate screen.
                    let rest = &bytes[pos..];
                    let Some(off) = memchr::memchr(ESC, rest) else {
                        break;
                    };
                    let i = pos + off;
                    let esc_rest = &bytes[i..];
                    if let Some((mlen, pat)) = match_pattern(esc_rest, Mode::Alternate) {
                        self.apply(pat);
                        pos = i + mlen;
                    } else if esc_rest.len() < LEAVE_ALTERNATE.len()
                        && is_prefix(esc_rest, Mode::Alternate)
                    {
                        self.pending.extend_from_slice(esc_rest);
                        return self;
                    } else {
                        pos = i + 1;
                    }
                }
            }
        }

        self
    }

    fn replay(&self) -> impl Iterator<Item = &[u8]> {
        match self.mode {
            Mode::Normal => self.lines.iter().map(AsRef::as_ref).chain(once(EMPTY)),
            Mode::Alternate => self
                .lines
                .iter()
                .map(AsRef::as_ref)
                .chain(once(ENTER_ALTERNATE)),
        }
    }
}

async fn handle_new_client(
    client: UnixStream,
    from_master: Receiver<Vec<u8>>,
    to_master: Sender<Message>,
) -> Option<()> {
    let (mut client_read, mut client_write) = split(client);
    let client_read_worker = async move {
        loop {
            let mut buffer = [0; BUFFER_SIZE];
            let mut length = [0; 2];
            if let Ok(_) = client_read.read_exact(&mut length).await {
                let len = i16::from_be_bytes(length);
                if len > 0 {
                    let len = len as usize;
                    client_read.read_exact(&mut buffer[..len]).await.ok()?;
                    let msg = &buffer[..len];
                    to_master.send(Message::Raw(msg.to_owned())).await.ok()?;
                } else {
                    let mut row = [0; 2];
                    let mut col = [0; 2];
                    client_read.read_exact(&mut row).await.ok()?;
                    client_read.read_exact(&mut col).await.ok()?;
                    let row = u16::from_be_bytes(row);
                    let col = u16::from_be_bytes(col);
                    to_master.send(Message::Resize(row, col)).await.ok()?;
                }
            } else {
                break;
            }
        }
        Some(())
    };
    let client_write_worker = async move {
        loop {
            if let Some(delta) = from_master.recv().await.ok() {
                // dbg!("client worker: writing to client {}", from_utf8(&delta));
                client_write.write_all(&delta).await.ok()?;
                client_write.flush().await.ok()?;
            } else {
                break;
            }
        }
        Some(())
    };
    client_write_worker.or(client_read_worker).await?;
    Some(())
}

pub fn main(listener: std::os::unix::net::UnixListener, argv: &[CString]) {
    let winsize = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let bind = listener
        .local_addr()
        .unwrap()
        .as_pathname()
        .unwrap()
        .to_path_buf();
    match unsafe { forkpty(&winsize, None).unwrap() } {
        ForkptyResult::Parent { child, master } => {
            block_on(async {
                let (new_client_sender, new_client_receiver) = unbounded();
                let (from_client_sender, from_client_receiver) = bounded::<Message>(CHANNEL_SIZE);
                let listener = UnixListener::try_from(listener).unwrap();

                let to_master_sender = from_client_sender.clone();
                let listener_worker = async move {
                    while let Ok((client, _addr)) = listener.accept().await {
                        let (from_master_sender, from_master_receiver) =
                            bounded::<Vec<u8>>(CHANNEL_SIZE);
                        // dbg!("sending channels to master");
                        new_client_sender.send(from_master_sender).await.ok()?;
                        let to_master_sender = to_master_sender.clone();
                        spawn(handle_new_client(
                            client,
                            from_master_receiver,
                            to_master_sender,
                        ))
                        .detach();
                    }
                    Some(())
                };

                let mut replay = Replay::default();
                // smol isolates blocking read on another thread. Async read from a file is effectively the same as recv-ing from a bounded channel. This bounded channel has an insanely large buffer size 8MB for TTY device files (which are not real disk files), which causes significant lag when you try to Ctrl+C during `yes`. I notice ~4s lag on macOS between pressing Ctrl+C and seeing `yes` stops.
                // https://docs.rs/smol/latest/smol/struct.Unblock.html#method.with_capacity
                let mut read = Unblock::with_capacity(
                    CHANNEL_SIZE,
                    std::fs::File::from(master.try_clone().unwrap()),
                );
                let mut write = Unblock::with_capacity(
                    CHANNEL_SIZE,
                    std::fs::File::from(master.try_clone().unwrap()),
                );
                let mut signals = Signals::new([Signal::Child]).unwrap();

                let master_worker = async move {
                    while let Some(msg) = from_client_receiver.recv().await.ok() {
                        match msg {
                            Message::Raw(bytes) => {
                                write.write_all(&bytes).await.ok()?;
                                write.flush().await.ok()?;
                            }
                            Message::Resize(row, col) => {
                                let winsize = Winsize {
                                    ws_row: row,
                                    ws_col: col.saturating_sub(1),
                                    ws_xpixel: 0,
                                    ws_ypixel: 0,
                                };
                                unsafe { ioctl(master.as_raw_fd(), TIOCSWINSZ, &winsize) };
                                let winsize = Winsize {
                                    ws_col: col,
                                    ..winsize
                                };
                                unsafe { ioctl(master.as_raw_fd(), TIOCSWINSZ, &winsize) };
                                // Why do it twice? To force redraw. Some TUI app such as vim does not redraw whole screen if new size is the same as old size.
                            }
                        }
                    }
                    Some(())
                };

                let main_worker = async move {
                    enum Event<'a> {
                        Incoming(Sender<Vec<u8>>),
                        Stdout(&'a [u8]),
                        Closed,
                    }

                    let mut clients = vec![];
                    let mut buffer = [0; BUFFER_SIZE];

                    loop {
                        let event = async {
                            if let Some(new_client) = new_client_receiver.recv().await.ok() {
                                Event::Incoming(new_client)
                            } else {
                                Event::Closed
                            }
                        }
                        .or(async {
                            if let Ok(n) = read.read(&mut buffer).await {
                                if n > 0 {
                                    Event::Stdout(&buffer[..n])
                                } else {
                                    Event::Closed
                                }
                            } else {
                                Event::Closed
                            }
                        })
                        .or(async {
                            signals.next().await;
                            Event::Closed
                        })
                        .await;

                        match event {
                            Event::Incoming(to_new_client) => {
                                for line in replay.replay() {
                                    if !to_new_client.send(line.to_owned()).await.is_ok() {
                                        break;
                                    }
                                }
                                clients.push(to_new_client);
                            }
                            Event::Stdout(delta) => {
                                replay = replay.feed(delta);
                                let mut active_clients = vec![];

                                for to_client_sender in clients.into_iter() {
                                    if to_client_sender.send(delta.to_owned()).await.is_ok() {
                                        active_clients.push(to_client_sender);
                                    }
                                }
                                clients = active_clients;
                            }
                            Event::Closed => {
                                waitpid(child, None).ok()?;
                                break;
                            }
                        }
                    }
                    Some(())
                };

                listener_worker.or(master_worker).or(main_worker).await;
                remove_file(bind).await.ok()?;
                Some(())
            });
        }
        #[expect(unreachable_code)]
        ForkptyResult::Child => {
            let sh = CString::new("/bin/sh".as_bytes()).unwrap();
            let path = argv.get(0).unwrap_or(&sh);
            execvp(&path, &argv).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The original per-byte implementation, kept as a reference for
    /// differential testing of the chunked scanner.
    enum Legacy {
        Normal(VecDeque<Vec<u8>>),
        Alternate(VecDeque<Vec<u8>>, VecDeque<u8>),
    }

    impl Default for Legacy {
        fn default() -> Self {
            Self::Normal(VecDeque::new())
        }
    }

    impl Legacy {
        fn feed(self, bytes: &[u8]) -> Self {
            match bytes {
                b"" => self,
                [head, tail @ ..] => match self {
                    Self::Normal(mut replay) => {
                        if let Some(last) = replay.back_mut() {
                            if let Some(b'\n') = last.last() {
                                replay.push_back(vec![*head]);
                            } else {
                                last.extend([head]);
                            }
                        } else {
                            replay.push_back(vec![*head]);
                        }

                        let len = replay.len();
                        if len > REPLAY_SIZE {
                            replay.drain(..len - REPLAY_SIZE);
                        }

                        if let Some(last) = replay.back_mut() {
                            if last.ends_with(ENTER_ALTERNATE) {
                                last.drain(last.len() - ENTER_ALTERNATE.len()..);
                                Self::Alternate(replay, ENTER_ALTERNATE.iter().cloned().collect())
                                    .feed(tail)
                            } else if last.ends_with(LEAVE_ALTERNATE) {
                                last.drain(last.len() - LEAVE_ALTERNATE.len()..);
                                Self::Normal(replay).feed(tail)
                            } else {
                                for nop in QUERY_COMMANDS {
                                    if last.ends_with(nop) {
                                        last.drain(last.len() - nop.len()..);
                                    }
                                }
                                Self::Normal(replay).feed(tail)
                            }
                        } else {
                            Self::Normal(replay).feed(tail)
                        }
                    }
                    Self::Alternate(replay, mut latest) => {
                        latest.extend([head]);

                        let len = latest.len();
                        if len > ENTER_ALTERNATE.len() {
                            latest.drain(..len - ENTER_ALTERNATE.len());
                        }
                        debug_assert!(latest.len() <= ENTER_ALTERNATE.len());

                        if latest
                            .iter()
                            .rev()
                            .take(LEAVE_ALTERNATE.len())
                            .eq(LEAVE_ALTERNATE.iter().rev())
                        {
                            Self::Normal(replay).feed(tail)
                        } else if latest
                            .iter()
                            .rev()
                            .take(ENTER_ALTERNATE.len())
                            .eq(ENTER_ALTERNATE.iter().rev())
                        {
                            Self::Alternate(replay, latest).feed(tail)
                        } else {
                            Self::Alternate(replay, latest).feed(tail)
                        }
                    }
                },
            }
        }

        fn replay(&self) -> impl Iterator<Item = &[u8]> {
            match self {
                Self::Normal(replay) => replay.iter().map(AsRef::as_ref).chain(once(EMPTY)),
                Self::Alternate(replay, _latest) => replay
                    .iter()
                    .map(AsRef::as_ref)
                    .chain(once(ENTER_ALTERNATE)),
            }
        }

        fn is_alternate(&self) -> bool {
            matches!(self, Self::Alternate(..))
        }
    }

    fn workload(kind: &str, size: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(size + 1);
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        match kind {
            "yes" => {
                while out.len() < size {
                    out.extend_from_slice(b"y\n");
                }
            }
            "text" => {
                while out.len() < size {
                    let len = 20 + (rnd() % 180) as usize;
                    for _ in 0..len {
                        out.push(b' ' + (rnd() % 95) as u8);
                    }
                    out.push(b'\n');
                }
            }
            "queries" => {
                while out.len() < size {
                    for _ in 0..40 {
                        out.push(b' ' + (rnd() % 95) as u8);
                    }
                    let q = QUERY_COMMANDS[(rnd() as usize) % QUERY_COMMANDS.len()];
                    out.extend_from_slice(q);
                    out.extend_from_slice(b" tail\n");
                }
            }
            "alt" => {
                while out.len() < size {
                    out.extend_from_slice(b"before\n");
                    out.extend_from_slice(ENTER_ALTERNATE);
                    out.extend_from_slice(b"alt content\r\n\x1b[2Jmore");
                    out.extend_from_slice(LEAVE_ALTERNATE);
                    out.extend_from_slice(b"after\n");
                }
            }
            "mixed" => {
                let alphabet: &[u8] = b"\x1b[?1049hl6nq5ct>0138 xyz\n";
                while out.len() < size {
                    out.push(alphabet[(rnd() as usize) % alphabet.len()]);
                }
            }
            "longline" => {
                while out.len() < size {
                    out.push(b'a');
                }
            }
            "trim" => {
                for i in 0..(REPLAY_SIZE + 5) {
                    out.extend_from_slice(format!("{i}\n").as_bytes());
                }
            }
            _ => unreachable!(),
        }
        out.push(b'\n'); // flush any trailing partial sequence
        out
    }

    fn step(fixed: Option<usize>, seed: &mut u64) -> usize {
        match fixed {
            Some(n) => n,
            None => {
                *seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                1 + ((*seed >> 33) as usize % 8192)
            }
        }
    }

    fn normalize<'a>(it: impl Iterator<Item = &'a [u8]>) -> Vec<Vec<u8>> {
        it.filter(|s| !s.is_empty()).map(|s| s.to_vec()).collect()
    }

    fn feed_legacy(stream: &[u8]) -> (Vec<Vec<u8>>, bool) {
        let mut r = Legacy::default();
        // Feed one byte per call: Legacy::feed recurses once per byte, which
        // overflows the stack on large chunks in unoptimized builds.
        for &b in stream {
            r = r.feed(&[b]);
        }
        (normalize(r.replay()), r.is_alternate())
    }

    fn feed_new(stream: &[u8], fixed: Option<usize>, mut seed: u64) -> (Vec<Vec<u8>>, bool) {
        let mut r = Replay::default();
        let mut pos = 0;
        while pos < stream.len() {
            let end = (pos + step(fixed, &mut seed)).min(stream.len());
            r = r.feed(&stream[pos..end]);
            pos = end;
        }
        (normalize(r.replay()), r.mode == Mode::Alternate)
    }

    fn replay_bytes(r: &Replay) -> Vec<u8> {
        r.replay().flat_map(|s| s.iter().copied()).collect()
    }

    #[test]
    fn matches_legacy_on_workloads() {
        for kind in ["yes", "text", "queries", "alt", "mixed", "longline", "trim"] {
            let stream = workload(kind, 16_000);
            let legacy = feed_legacy(&stream);
            for seed in 0..4 {
                let new = feed_new(&stream, None, seed);
                assert_eq!(legacy, new, "{kind} seed {seed}");
            }
            for chunk in [1, 2, 3, 7, 8, 9, 64] {
                let new = feed_new(&stream, Some(chunk), 0);
                assert_eq!(legacy, new, "{kind} chunk {chunk}");
            }
        }
    }

    #[test]
    fn strips_query_commands_and_keeps_text() {
        let mut r = Replay::default();
        for chunk in [
            b"abc".as_slice(),
            b"\x1b[".as_slice(),
            b"6n".as_slice(),
            b"def\n".as_slice(),
        ] {
            r = r.feed(chunk);
        }
        assert_eq!(replay_bytes(&r), b"abcdef\n");
        assert_eq!(r.mode, Mode::Normal);
    }

    #[test]
    fn splits_escape_sequences_across_chunks() {
        let mut r = Replay::default();
        r = r.feed(b"before\n\x1b[?10");
        r = r.feed(b"49h");
        assert_eq!(r.mode, Mode::Alternate);
        assert_eq!(replay_bytes(&r), b"before\n\x1b[?1049h");

        r = r.feed(b"alt screen junk\r\n\x1b[?10");
        assert_eq!(r.mode, Mode::Alternate);
        r = r.feed(b"49l");
        assert_eq!(r.mode, Mode::Normal);
        r = r.feed(b"after\n");
        assert_eq!(replay_bytes(&r), b"before\nafter\n");
    }

    #[test]
    fn newline_breaks_a_pending_sequence() {
        let mut r = Replay::default();
        r = r.feed(b"x\x1b[6");
        r = r.feed(b"\nn");
        assert_eq!(replay_bytes(&r), b"x\x1b[6\nn");
    }

    #[test]
    fn flushes_mismatched_prefix_as_text() {
        let mut r = Replay::default();
        r = r.feed(b"ab\x1b[1");
        r = r.feed(b"x\n");
        assert_eq!(replay_bytes(&r), b"ab\x1b[1x\n");
    }

    #[test]
    fn alternate_screen_replays_entering_sequence() {
        let mut r = Replay::default();
        r = r.feed(b"hello\n");
        r = r.feed(ENTER_ALTERNATE);
        r = r.feed(b"alt stuff");
        assert_eq!(r.mode, Mode::Alternate);
        assert_eq!(replay_bytes(&r), b"hello\n\x1b[?1049h");

        r = r.feed(LEAVE_ALTERNATE);
        r = r.feed(b"bye\n");
        assert_eq!(r.mode, Mode::Normal);
        assert_eq!(replay_bytes(&r), b"hello\nbye\n");
    }

    #[test]
    fn keeps_last_replay_size_lines() {
        let mut r = Replay::default();
        let mut stream = Vec::new();
        for i in 0..(REPLAY_SIZE + 5) {
            stream.extend_from_slice(format!("{i}\n").as_bytes());
        }
        r = r.feed(&stream);
        let lines = normalize(r.replay());
        assert_eq!(lines.len(), REPLAY_SIZE);
        assert_eq!(lines[0], b"5\n");
        assert_eq!(
            lines[REPLAY_SIZE - 1],
            format!("{}\n", REPLAY_SIZE + 4).as_bytes()
        );
    }
}
