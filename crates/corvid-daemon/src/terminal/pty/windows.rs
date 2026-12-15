use std::io::{self, Cursor, ErrorKind, Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::time::{Duration, Instant};

use crate::process::ProcessKey;
use anyhow::Result;
use corvid_core::Viewport;
use portable_pty::{Child, CommandBuilder, ExitStatus, MasterPty, native_pty_system};

const CHUNK: usize = 8192;
const OUTPUT_CHUNKS: usize = 16;
const FENCE_TIMEOUT: Duration = Duration::from_millis(250);
const EXIT_DRAIN: Duration = Duration::from_millis(100);
const STOP_KILL_WAIT: Duration = Duration::from_secs(2);
const MAX_DETACHED_REAPERS: usize = 16;

static DETACHED_REAPERS: AtomicUsize = AtomicUsize::new(0);

pub struct TerminalPty {
    master: Option<Box<dyn MasterPty + Send>>,
    child: Option<Box<dyn Child + Send + Sync>>,
    output: Option<Receiver<io::Result<Vec<u8>>>>,
    chunk: Cursor<Vec<u8>>,
    input: Option<SyncSender<Vec<u8>>>,
    completion: Receiver<io::Result<usize>>,
    writing: bool,
    exited: Option<(ExitStatus, Instant)>,
    interactive_shell: bool,
}

impl TerminalPty {
    pub fn spawn(command: CommandBuilder, viewport: Viewport) -> Result<Self> {
        let interactive_shell = interactive_shell(&command);
        let pair = native_pty_system().openpty(corvid_vt::shell::pty_size(viewport, 0, 0))?;
        let reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let output = output_thread(reader)?;
        let child = pair.slave.spawn_command(command)?;
        let (input, completion) = match input_thread(writer) {
            Ok(pipes) => pipes,
            Err(error) => {
                let mut child = child;
                let _ = child.kill();
                return Err(error.into());
            }
        };
        Ok(Self {
            master: Some(pair.master),
            child: Some(child),
            output: Some(output),
            chunk: Cursor::default(),
            input: Some(input),
            completion,
            writing: false,
            exited: None,
            interactive_shell,
        })
    }

    pub fn resize(
        &self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        let Some(master) = &self.master else {
            return Err(io::Error::from(ErrorKind::BrokenPipe).into());
        };
        master.resize(corvid_vt::shell::pty_size(
            viewport,
            cell_width_px,
            cell_height_px,
        ))
    }

    pub(in crate::terminal) fn foreground_shell(&self, _marked_prompt: bool) -> bool {
        // Some prompts emit OSC 133;B without a matching execution marker.
        // A child may already own the console even if the last marker was a prompt.
        self.interactive_shell
            && self
                .process_key()
                .is_some_and(crate::process::shell_has_no_child)
    }

    pub(crate) fn process_key(&self) -> Option<ProcessKey> {
        let child = self.child.as_ref()?;
        ProcessKey::read(child.process_id()?, child.as_raw_handle()?)
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.exited.is_none()
            && let Some(child) = self.child.as_mut()
            && let Some(status) = child.try_wait()?
        {
            self.exited = Some((status, Instant::now()));
        }
        // ConPTY can deliver the final VT data after the child handle is signaled.
        Ok(self.exited.as_ref().and_then(|(status, progress)| {
            (self.output.is_none() || progress.elapsed() >= EXIT_DRAIN).then(|| status.clone())
        }))
    }

    pub(crate) fn stop(&mut self) -> Option<ExitStatus> {
        if let Some((status, _)) = &self.exited {
            self.input = None;
            self.output = None;
            self.master = None;
            return Some(status.clone());
        }
        let Some(child_ref) = self.child.as_mut() else {
            self.input = None;
            self.output = None;
            self.master = None;
            return None;
        };
        if let Some(status) = child_ref.try_wait().ok()? {
            self.exited = Some((status.clone(), Instant::now()));
            self.input = None;
            self.output = None;
            self.master = None;
            return Some(status);
        }
        let _ = child_ref.kill();
        // Close ConPTY channels and master handle before waiting so the child
        // unblocks from any console I/O promptly.
        self.input = None;
        self.output = None;
        self.master = None;
        let deadline = Instant::now() + STOP_KILL_WAIT;
        while Instant::now() < deadline {
            if let Some(status) = child_ref.try_wait().ok()? {
                self.exited = Some((status.clone(), Instant::now()));
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(stuck) = self.child.take() {
            detach_reaper(stuck);
        }
        None
    }

    pub(crate) fn complete_write(&mut self) -> io::Result<Option<usize>> {
        if self.writing {
            let result = self
                .completion
                .recv_timeout(FENCE_TIMEOUT)
                .map_err(|error| io::Error::new(ErrorKind::WouldBlock, error))?;
            self.writing = false;
            let count = result?;
            if count == 0 {
                return Err(ErrorKind::WriteZero.into());
            }
            return Ok(Some(count));
        }
        Ok(None)
    }
}

impl Read for TerminalPty {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.chunk.position() == self.chunk.get_ref().len() as u64 {
            let Some(output) = &self.output else {
                return Ok(0);
            };
            match output.try_recv() {
                Ok(result) => self.chunk = Cursor::new(result?),
                Err(TryRecvError::Empty) => return Err(ErrorKind::WouldBlock.into()),
                Err(TryRecvError::Disconnected) => {
                    self.output = None;
                    return Ok(0);
                }
            }
        }
        let count = self.chunk.read(buffer)?;
        if count > 0
            && let Some((_, progress)) = &mut self.exited
        {
            *progress = Instant::now();
        }
        Ok(count)
    }
}

impl Write for TerminalPty {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.writing {
            return match self.completion.try_recv() {
                Ok(result) => {
                    self.writing = false;
                    result
                }
                Err(TryRecvError::Empty) => Err(ErrorKind::WouldBlock.into()),
                Err(TryRecvError::Disconnected) => Err(ErrorKind::BrokenPipe.into()),
            };
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let input = self.input.as_ref().ok_or(ErrorKind::BrokenPipe)?;
        input
            .try_send(bytes[..bytes.len().min(CHUNK)].to_vec())
            .map_err(|_| ErrorKind::BrokenPipe)?;
        self.writing = true;
        // The worker acknowledges progress only after the pipe accepted the bytes.
        Err(ErrorKind::WouldBlock.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.complete_write().map(|_| ())
    }
}

impl Drop for TerminalPty {
    fn drop(&mut self) {
        self.stop();
    }
}

fn detach_reaper(mut child: Box<dyn Child + Send + Sync>) {
    let pid = child.process_id();
    eprintln!(
        "corvid-daemon: ConPTY child pid={pid:?} did not exit within {:?}; detaching reaper",
        STOP_KILL_WAIT
    );
    if DETACHED_REAPERS
        .try_update(Ordering::AcqRel, Ordering::Relaxed, |count| {
            (count < MAX_DETACHED_REAPERS).then_some(count + 1)
        })
        .is_err()
    {
        return;
    }
    if std::thread::Builder::new()
        .name("corvid-pty-reap".into())
        .spawn(move || {
            let _ = child.wait();
            DETACHED_REAPERS.fetch_sub(1, Ordering::Release);
        })
        .is_err()
    {
        DETACHED_REAPERS.fetch_sub(1, Ordering::Release);
    }
}

fn interactive_shell(command: &CommandBuilder) -> bool {
    let argv = command.get_argv();
    let Some(name) = argv
        .first()
        .and_then(|arg| std::path::Path::new(arg).file_stem())
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    if name.eq_ignore_ascii_case("cmd") {
        return argv[1..].iter().all(|arg| {
            matches!(
                arg.to_string_lossy().to_ascii_lowercase().as_str(),
                "/d" | "/q"
            )
        });
    }
    (name.eq_ignore_ascii_case("powershell") || name.eq_ignore_ascii_case("pwsh"))
        && argv[1..].iter().all(|arg| {
            matches!(
                arg.to_string_lossy().to_ascii_lowercase().as_str(),
                "-nologo" | "-noprofile" | "-noexit" | "-login" | "-interactive"
            )
        })
}

fn output_thread(
    mut reader: impl Read + Send + 'static,
) -> io::Result<Receiver<io::Result<Vec<u8>>>> {
    let (sender, output) = sync_channel(OUTPUT_CHUNKS);
    std::thread::Builder::new()
        .name("corvid-conpty-read".into())
        .spawn(move || {
            let mut bytes = [0; CHUNK];
            let mut connected = true;
            loop {
                match reader.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(count) if connected => {
                        connected = sender.send(Ok(bytes[..count].to_vec())).is_ok();
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == ErrorKind::BrokenPipe => break,
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            }
        })?;
    Ok(output)
}

type InputPipe = (SyncSender<Vec<u8>>, Receiver<io::Result<usize>>);

fn input_thread(mut writer: impl Write + Send + 'static) -> io::Result<InputPipe> {
    let (input, requests) = sync_channel::<Vec<u8>>(1);
    let (reply, completion) = sync_channel(1);
    std::thread::Builder::new()
        .name("corvid-conpty-write".into())
        .spawn(move || {
            while let Ok(bytes) = requests.recv() {
                let result = writer.write(&bytes);
                if reply.send(result).is_err() {
                    break;
                }
            }
        })?;
    Ok((input, completion))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_shell_filters_shell_names_and_arguments() {
        assert!(interactive_shell(&CommandBuilder::new("cmd.exe")));
        let mut cmd_dq = CommandBuilder::new("cmd");
        cmd_dq.args(["/D", "/q"]);
        assert!(interactive_shell(&cmd_dq));

        let mut cmd_c = CommandBuilder::new("cmd.exe");
        cmd_c.args(["/C", "echo", "hi"]);
        assert!(!interactive_shell(&cmd_c));

        let mut ps_ok = CommandBuilder::new("powershell.exe");
        ps_ok.args(["-NoLogo", "-NoProfile", "-NoExit", "-Login", "-Interactive"]);
        assert!(interactive_shell(&ps_ok));

        let mut pwsh_bad = CommandBuilder::new("pwsh.exe");
        pwsh_bad.args(["-NoLogo", "-Command", "hi"]);
        assert!(!interactive_shell(&pwsh_bad));

        assert!(!interactive_shell(&CommandBuilder::new("ping.exe")));
        assert!(!interactive_shell(&CommandBuilder::new_default_prog()));
    }

    fn write_all_pty(pty: &mut TerminalPty, payload: &[u8]) {
        let mut offset = 0;
        let write_deadline = Instant::now() + Duration::from_secs(5);
        while offset < payload.len() && Instant::now() < write_deadline {
            match pty.write(&payload[offset..]) {
                Ok(n) => offset += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if let Ok(Some(n)) = pty.complete_write() {
                        offset += n;
                    }
                }
                Err(e) => panic!("write error: {e}"),
            }
        }
        let _ = pty.complete_write();
    }

    fn answer_conpty_queries(pty: &mut TerminalPty, buf: &mut Vec<u8>) {
        let mut answered = false;
        if buf.windows(4).any(|w| w == b"\x1b[6n") {
            write_all_pty(pty, b"\x1b[1;1R");
            answered = true;
        }
        if buf.windows(3).any(|w| w == b"\x1b[c") || buf.windows(4).any(|w| w == b"\x1b[0c") {
            write_all_pty(pty, b"\x1b[?61;4c");
            answered = true;
        }
        if answered {
            let keep = buf.len().min(3);
            let drain_len = buf.len() - keep;
            buf.drain(..drain_len);
        }
    }

    #[test]
    fn terminal_pty_foreground_shell_transitions_and_exit_drain_retains_final_output() {
        let viewport = Viewport::new(80, 24).unwrap();
        let mut cmd = CommandBuilder::new("cmd.exe");
        cmd.args(["/D"]);
        let mut pty = TerminalPty::spawn(cmd, viewport).expect("spawn interactive cmd");
        assert!(pty.interactive_shell);

        let mut buf = [0u8; 4096];
        let mut seen = Vec::new();
        let mut query_buf = Vec::new();
        let fg_deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < fg_deadline
            && (!pty.foreground_shell(false) || !seen.windows(1).any(|w| w == b">"))
        {
            match pty.read(&mut buf) {
                Ok(0) => {}
                Ok(n) => {
                    seen.extend_from_slice(&buf[..n]);
                    query_buf.extend_from_slice(&buf[..n]);
                    answer_conpty_queries(&mut pty, &mut query_buf);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("read error: {e}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            pty.foreground_shell(false),
            "expected foreground shell; key={:?}, exit={:?}, seen={:?}",
            pty.process_key(),
            pty.try_wait(),
            String::from_utf8_lossy(&seen)
        );

        write_all_pty(&mut pty, b"ping -n 30 127.0.0.1 >nul\r\n");
        let child_deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < child_deadline && pty.foreground_shell(false) {
            if let Ok(n @ 1..) = pty.read(&mut buf) {
                query_buf.extend_from_slice(&buf[..n]);
                answer_conpty_queries(&mut pty, &mut query_buf);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !pty.foreground_shell(false),
            "expected child process to occupy foreground"
        );
        pty.stop();

        let mut drain_cmd = CommandBuilder::new("cmd.exe");
        drain_cmd.args(["/D", "/C", "echo", "FINAL_DRAIN_MARKER_909"]);
        let mut drain_pty = TerminalPty::spawn(drain_cmd, viewport).expect("spawn echo cmd");
        let mut output = Vec::new();
        let mut drain_query_buf = Vec::new();
        let mut buf = [0u8; 4096];
        let drain_deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            match drain_pty.read(&mut buf) {
                Ok(0) => {}
                Ok(n) => {
                    output.extend_from_slice(&buf[..n]);
                    drain_query_buf.extend_from_slice(&buf[..n]);
                    answer_conpty_queries(&mut drain_pty, &mut drain_query_buf);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("read error: {e}"),
            }
            if let Some(status) = drain_pty.try_wait().expect("try_wait") {
                break status;
            }
            assert!(
                Instant::now() < drain_deadline,
                "timed out waiting for exit"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success());
        assert!(
            output
                .windows(b"FINAL_DRAIN_MARKER_909".len())
                .any(|w| w == b"FINAL_DRAIN_MARKER_909"),
            "missing final output in {:?}",
            String::from_utf8_lossy(&output)
        );
    }
}
