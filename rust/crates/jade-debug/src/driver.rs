//! The LLDB driver: a wrapper around an interactive `lldb`. It started as a
//! port of the `LldbDriver` class in `src/main/debug-driver.ts`.
//!
//! One tokio task per session (the "actor") owns the lldb process and all
//! protocol state, so there are no locks:
//!
//!   - [`LldbDriver`] is the handle. `launch` starts lldb, does the handshake,
//!     starts the program, and then gives the [`Session`] to the actor.
//!   - Each control method sends a [`Request`] to the actor and waits for the
//!     answer. Thus only one lldb command runs at a time.
//!   - The actor reads the text of lldb and of the program at all times.
//!     [`Framer`] splits it into replies and asynchronous text, and finds each
//!     stop and each exit in both of them.

use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::time::{sleep_until, timeout, Instant};

use crate::buffer::{classify, dump_flags, is_variable_path, Dump, Kind};
use crate::parse::{
    breakpoint_ids, error_text, parse_backtrace, parse_variables, result_integers, selected_frame,
    stop_reason,
};
use crate::pty::Pty;
use crate::stream::{Framer, Utf8Stream, MARKER, PROMPT};
use crate::types::{Breakpoint, BufferData, DebugEvent, LaunchSpec, LocalVariable};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
/// The start of lldb with the symbols of the program. More than one debugger
/// can do this at the same time.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);
/// The start of the program. The password dialog of macOS can be open.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(600);
/// How long lldb can take to quit before it gets a SIGKILL.
const KILL_FALLBACK: Duration = Duration::from_secs(1);

/// The largest number of frames in a `Stopped` event. A stack overflow has
/// many thousands of them.
const MAX_FRAMES: u32 = 256;

/// The sizes of a memory page: Apple silicon, and Intel.
const PAGE_SIZES: [u64; 2] = [16 * 1024, 4 * 1024];

const BUFFER_KINDS: &str =
    "Use a pointer, an array, a std::vector, a std::array, or a Metal buffer.";
const NO_SESSION: &str = "No program runs in the debugger.";

static LAUNCHED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^Process \d+ launched").unwrap());

/// A control operation for the actor. The actor answers after the operation is
/// complete.
enum Request {
    SetBreakpoint(Breakpoint, oneshot::Sender<()>),
    RemoveBreakpoint(Breakpoint, oneshot::Sender<()>),
    /// `continue`, `next`, `step`, or `finish`.
    Resume(&'static str, oneshot::Sender<()>),
    Pause(oneshot::Sender<()>),
    SelectFrame(u32, oneshot::Sender<Vec<LocalVariable>>),
    GetVarChildren(String, oneshot::Sender<Vec<LocalVariable>>),
    ReadBuffer {
        expr: String,
        max_bytes: usize,
        reply: oneshot::Sender<Result<BufferData, String>>,
    },
}

/// Handle to the actor task of a live lldb session.
struct SessionHandle {
    requests: mpsc::Sender<Request>,
    stop: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

/// The LLDB driver. It has at most one live session, and a new `launch` stops
/// the session before it. Events reach the UI through the receiver that
/// [`LldbDriver::new`] returns.
pub struct LldbDriver {
    program: String,
    command_timeout: Duration,
    launch_timeout: Duration,
    events: mpsc::UnboundedSender<DebugEvent>,
    session: Option<SessionHandle>,
}

impl LldbDriver {
    /// Create a driver and its event stream. The receiver gives the
    /// [`DebugEvent`]s of all sessions of this driver.
    pub fn new() -> (Self, mpsc::UnboundedReceiver<DebugEvent>) {
        Self::with_program("lldb")
    }

    /// A driver that starts a different program as lldb. For tests.
    #[doc(hidden)]
    pub fn with_program(program: impl Into<String>) -> (Self, mpsc::UnboundedReceiver<DebugEvent>) {
        let (events, events_rx) = mpsc::unbounded_channel();
        let driver = LldbDriver {
            program: program.into(),
            command_timeout: COMMAND_TIMEOUT,
            launch_timeout: LAUNCH_TIMEOUT,
            events,
            session: None,
        };
        (driver, events_rx)
    }

    /// Change the time limits of a command and of the start. For tests.
    #[doc(hidden)]
    pub fn set_timeouts(&mut self, command: Duration, launch: Duration) {
        self.command_timeout = command;
        self.launch_timeout = launch;
    }

    /// Start (or restart) a debug session with no arguments and no terminal.
    /// See [`LldbDriver::launch`].
    pub async fn start(
        &mut self,
        executable: &str,
        cwd: &str,
        breakpoints: &[Breakpoint],
        env_vars: &[(String, String)],
    ) -> std::io::Result<()> {
        self.launch(&LaunchSpec {
            program: executable.to_string(),
            cwd: cwd.to_string(),
            env: env_vars.to_vec(),
            breakpoints: breakpoints.to_vec(),
            ..LaunchSpec::default()
        })
        .await
    }

    /// Start (or restart) a debug session. A session that is live stops first.
    ///
    /// The result is `Ok` after the program started, also when it stopped or
    /// exited already. `Err` has the text of lldb. A launch that fails, or that
    /// the caller cancels, gives no `Exited` event.
    pub async fn launch(&mut self, spec: &LaunchSpec) -> std::io::Result<()> {
        self.stop().await;

        let mut session = self.open_session(spec)?;
        session.handshake(spec).await?;
        session.start_program(spec, self.launch_timeout).await?;

        let (requests, requests_rx) = mpsc::channel(16);
        let stop = session.stop_signal.clone();
        let task = tokio::spawn(session.run(requests_rx));
        self.session = Some(SessionHandle {
            requests,
            stop,
            task,
        });
        Ok(())
    }

    /// Start the lldb process. The program does not run yet.
    fn open_session(&self, spec: &LaunchSpec) -> std::io::Result<Session> {
        // lldb puts its errors on stderr. One pipe keeps them in the replies.
        let (reader, writer) = std::io::pipe()?;
        let mut command = Command::new(&self.program);
        command
            .arg("--")
            .arg(&spec.program)
            .current_dir(if spec.cwd.is_empty() { "." } else { &spec.cwd })
            .stdin(Stdio::piped())
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("cannot start `{}` in `{}`: {error}", self.program, spec.cwd),
            )
        })?;
        // `command` has the write end of the pipe. While it is open, the driver
        // cannot see that lldb closed the pipe.
        drop(command);

        let pty = match spec.tty {
            Some(_) => None,
            None => Some(Pty::open()?),
        };
        Ok(Session {
            stdin: child.stdin.take().expect("stdin is a pipe"),
            stdout: pipe::Receiver::from_owned_fd(reader.into())?,
            child,
            pty,
            outgoing: Vec::new(),
            chunk: vec![0; 64 * 1024],
            decoder: Utf8Stream::default(),
            framer: Framer::default(),
            events: self.events.clone(),
            stop_signal: Arc::new(Notify::new()),
            command_timeout: self.command_timeout,
            interrupted: false,
            stopping: false,
            closed: false,
            exit_sent: false,
        })
    }

    /// Stop the session: `process kill` and `quit`, then SIGKILL after 1 s.
    /// No-op when no session is live.
    pub async fn stop(&mut self) {
        if let Some(handle) = self.session.take() {
            handle.stop.notify_one();
            let _ = handle.task.await;
        }
    }

    /// Add a breakpoint during a session.
    pub async fn set_breakpoint(&self, file: &str, line: u32) {
        self.ask(|reply| Request::SetBreakpoint(Breakpoint::new(file, line), reply))
            .await;
    }

    /// Remove a breakpoint during a session.
    pub async fn remove_breakpoint(&self, file: &str, line: u32) {
        self.ask(|reply| Request::RemoveBreakpoint(Breakpoint::new(file, line), reply))
            .await;
    }

    /// `continue`.
    pub async fn continue_(&self) {
        self.ask(|reply| Request::Resume("continue", reply)).await;
    }

    /// `next`: step over.
    pub async fn step_over(&self) {
        self.ask(|reply| Request::Resume("next", reply)).await;
    }

    /// `step`: step into.
    pub async fn step_into(&self) {
        self.ask(|reply| Request::Resume("step", reply)).await;
    }

    /// `finish`: step out.
    pub async fn step_out(&self) {
        self.ask(|reply| Request::Resume("finish", reply)).await;
    }

    /// Stop the program where it is. The `Stopped` event has the reason
    /// `paused`. No-op when the program does not run.
    pub async fn pause(&self) {
        self.ask(Request::Pause).await;
    }

    /// Select a frame of the last `Stopped` event and return its locals. The
    /// other methods then use this frame.
    pub async fn select_frame(&self, index: u32) -> Vec<LocalVariable> {
        self.ask(|reply| Request::SelectFrame(index, reply))
            .await
            .unwrap_or_default()
    }

    /// Fetch one level of members behind a pointer or an expression path.
    pub async fn get_var_children(&self, expr: &str) -> Vec<LocalVariable> {
        self.ask(|reply| Request::GetVarChildren(expr.to_string(), reply))
            .await
            .unwrap_or_default()
    }

    /// Read the raw content of the buffer or the matrix that `expr` names in
    /// the selected frame. `expr` is a pointer, an array, a `std::vector`, a
    /// `std::array`, or a Metal buffer.
    ///
    /// The size of a heap block can be larger than the size that the program
    /// asked for, because `malloc` rounds it up.
    pub async fn read_buffer(&self, expr: &str, max_bytes: usize) -> Result<BufferData, String> {
        self.ask(|reply| Request::ReadBuffer {
            expr: expr.to_string(),
            max_bytes,
            reply,
        })
        .await
        .unwrap_or_else(|| Err(NO_SESSION.to_string()))
    }

    /// Send a request to the actor and wait for the answer. `None` without a
    /// live session, and when the session ends before the answer.
    async fn ask<T>(&self, make: impl FnOnce(oneshot::Sender<T>) -> Request) -> Option<T> {
        let handle = self.session.as_ref()?;
        let (reply, answer) = oneshot::channel();
        handle.requests.send(make(reply)).await.ok()?;
        answer.await.ok()
    }
}

/// The text of a reply. It is not complete after a timeout, and when lldb died.
struct Reply {
    text: String,
    complete: bool,
}

/// A buffer in the memory of the program.
struct Located {
    address: u64,
    total_bytes: Option<u64>,
    elem_type: Option<String>,
    extents: Vec<u64>,
}

/// All state of one lldb process.
struct Session {
    child: Child,
    stdin: ChildStdin,
    /// stdout and stderr of lldb.
    stdout: pipe::Receiver,
    /// The terminal of the program, when the caller gave none.
    pty: Option<Pty>,
    /// Commands that lldb did not take yet.
    outgoing: Vec<u8>,
    chunk: Vec<u8>,
    decoder: Utf8Stream,
    framer: Framer,
    events: mpsc::UnboundedSender<DebugEvent>,
    stop_signal: Arc<Notify>,
    command_timeout: Duration,
    /// The driver sent an interrupt, and the program did not stop yet.
    interrupted: bool,
    /// The driver wants to end the session.
    stopping: bool,
    /// lldb is dead.
    closed: bool,
    exit_sent: bool,
}

impl Session {
    // ── Start ──

    /// Configure lldb, the arguments, the environment, and the breakpoints.
    async fn handshake(&mut self, spec: &LaunchSpec) -> std::io::Result<()> {
        let values = spec.args.iter();
        let values = values.chain(spec.env.iter().flat_map(|(name, value)| [name, value]));
        if values
            .into_iter()
            .any(|text| text.contains(['\n', '\r', '\0']))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "an argument or an environment variable has a line break",
            ));
        }

        let mut commands = vec![
            format!("settings set prompt \"{PROMPT}\""),
            "settings set auto-confirm true".to_string(),
            "settings set use-color false".to_string(),
            "settings set stop-line-count-before 0".to_string(),
            "settings set stop-line-count-after 0".to_string(),
            "settings set stop-disassembly-display never".to_string(),
        ];
        // The arguments are not in the command line of lldb: lldb evaluates a
        // backtick there.
        if !spec.args.is_empty() {
            let args: Vec<String> = spec.args.iter().map(|arg| quote(arg)).collect();
            commands.push(format!(
                "settings set -- target.run-args {}",
                args.join(" ")
            ));
        }
        if !spec.env.is_empty() {
            let env: Vec<String> = spec
                .env
                .iter()
                .map(|(name, value)| quote(&format!("{name}={value}")))
                .collect();
            commands.push(format!("settings set target.env-vars {}", env.join(" ")));
        }
        commands.extend(spec.breakpoints.iter().map(set_breakpoint_command));

        let reply = self.send(&commands, HANDSHAKE_TIMEOUT, false).await;
        if !reply.complete {
            return Err(start_error(&reply.text, "lldb did not become ready"));
        }
        if !reply.text.contains("Current executable set to") && error_text(&reply.text).is_some() {
            return Err(start_error(&reply.text, ""));
        }
        Ok(())
    }

    async fn start_program(&mut self, spec: &LaunchSpec, limit: Duration) -> std::io::Result<()> {
        let device = match (&spec.tty, &self.pty) {
            (Some(path), _) => path.as_str(),
            (None, Some(pty)) => pty.path(),
            (None, None) => unreachable!("a session has a terminal"),
        };
        let device = quote(device);
        let command = format!("process launch -i {device} -o {device} -e {device}");
        let reply = self.send(&[command], limit, true).await;

        let started = LAUNCHED_RE.is_match(&reply.text)
            || self.framer.has_stop()
            || self.framer.exit.is_some();
        if started {
            return Ok(());
        }
        if !reply.complete {
            return Err(start_error(&reply.text, "lldb did not start the program"));
        }
        match error_text(&reply.text) {
            Some(_) => Err(start_error(&reply.text, "")),
            None => Ok(()),
        }
    }

    // ── The actor ──

    async fn run(mut self, mut requests: mpsc::Receiver<Request>) {
        let stop_signal = self.stop_signal.clone();
        while !self.ended() {
            if let Some(reason) = self.framer.take_stop() {
                self.report_stop(reason).await;
                continue;
            }
            tokio::select! {
                _ = stop_signal.notified() => self.stopping = true,
                request = requests.recv() => match request {
                    Some(request) => self.handle(request).await,
                    None => self.stopping = true, // The driver is gone.
                },
                _ = self.pump() => {}
            }
        }
        // The callers that wait must not wait for the end of lldb.
        drop(requests);
        self.finish().await;
    }

    fn ended(&self) -> bool {
        self.stopping || self.closed || self.framer.exit.is_some()
    }

    async fn handle(&mut self, request: Request) {
        match request {
            Request::SetBreakpoint(breakpoint, reply) => {
                self.command(&set_breakpoint_command(&breakpoint)).await;
                let _ = reply.send(());
            }
            Request::RemoveBreakpoint(breakpoint, reply) => {
                let list = self.command("breakpoint list").await.text;
                let ids = breakpoint_ids(&list, &breakpoint.file, breakpoint.line);
                if !ids.is_empty() {
                    let ids: Vec<String> = ids.iter().map(u32::to_string).collect();
                    self.command(&format!("breakpoint delete {}", ids.join(" ")))
                        .await;
                }
                let _ = reply.send(());
            }
            Request::Resume(command, reply) => {
                self.resume(command).await;
                let _ = reply.send(());
            }
            Request::Pause(reply) => {
                self.pause().await;
                let _ = reply.send(());
            }
            Request::SelectFrame(index, reply) => {
                let selected = self.command(&format!("frame select {index}")).await;
                let locals = match error_text(&selected.text) {
                    None if selected.complete => self.locals().await,
                    _ => Vec::new(),
                };
                let _ = reply.send(locals);
            }
            Request::GetVarChildren(expr, reply) => {
                let _ = reply.send(self.var_children(&expr).await);
            }
            Request::ReadBuffer {
                expr,
                max_bytes,
                reply,
            } => {
                let _ = reply.send(self.read_buffer(&expr, max_bytes).await);
            }
        }
    }

    async fn resume(&mut self, command: &str) {
        self.interrupted = false;
        let was_running = self.framer.running;
        let reply = self
            .send(&[command.to_string()], self.command_timeout, true)
            .await;
        if reply.complete && error_text(&reply.text).is_some() {
            self.framer.resume_failed(was_running);
        }
    }

    async fn pause(&mut self) {
        if !self.framer.running {
            return;
        }
        self.interrupted = true;
        let reply = self.command("process interrupt").await;
        if error_text(&reply.text).is_some() && !self.framer.has_stop() {
            self.interrupted = false;
        }
    }

    /// Read the backtrace and the locals, and emit one `Stopped` event.
    /// `text_reason` is the reason in the asynchronous text of the stop.
    async fn report_stop(&mut self, text_reason: String) {
        let interrupted = std::mem::take(&mut self.interrupted);
        let backtrace = self.command(&format!("bt {MAX_FRAMES}")).await.text;
        let mut reason = backtrace
            .lines()
            .find_map(stop_reason)
            .unwrap_or(text_reason);
        let signals = ["signal SIGSTOP", "signal SIGINT", "signal SIGTRAP"];
        if interrupted && (reason.is_empty() || signals.contains(&reason.as_str())) {
            reason = "paused".to_string();
        } else if reason.is_empty() {
            reason = "stopped".to_string();
        }

        // The first frame with source is the frame that the user sees.
        let frames = parse_backtrace(&backtrace);
        let mut locals = Vec::new();
        let (mut file, mut line) = (String::new(), 0);
        if let Some(first) = frames.first() {
            (file, line) = (first.file.clone(), first.line);
            if selected_frame(&backtrace) != Some(first.index) {
                self.command(&format!("frame select {}", first.index)).await;
            }
            locals = self.locals().await;
        }

        if self.ended() {
            return;
        }
        self.drain_program_output();
        let _ = self.events.send(DebugEvent::Stopped {
            reason,
            file,
            line,
            frames,
            locals,
        });
    }

    /// The locals of the selected frame. `-T` gives the types at each depth, so
    /// pointers stay expandable.
    async fn locals(&mut self) -> Vec<LocalVariable> {
        parse_variables(&self.command("frame variable -T").await.text, None)
    }

    async fn var_children(&mut self, expr: &str) -> Vec<LocalVariable> {
        let expr = one_line(expr);
        // Without a name, lldb prints all locals.
        if expr.is_empty() {
            return Vec::new();
        }
        let reply = self
            .command(&format!("frame variable -T -P 1 -- {expr}"))
            .await;
        let mut roots = parse_variables(&reply.text, Some(&expr));
        if roots.is_empty() {
            return Vec::new();
        }
        roots.swap_remove(0).children.unwrap_or_default()
    }

    // ── Buffers ──

    async fn read_buffer(&mut self, expr: &str, max_bytes: usize) -> Result<BufferData, String> {
        let expr = one_line(expr);
        // Without text, `expression` waits for more lines and takes the marker.
        if expr.is_empty() {
            return Err("The expression is empty.".to_string());
        }
        // lldb reads a global from the file on disk while the program runs.
        // That is not the current value.
        if self.framer.running {
            return Err("The program runs. Pause it before you read a buffer.".to_string());
        }
        let located = self.locate(&expr).await?;
        let bytes = self.read_memory(&located, max_bytes).await?;
        Ok(BufferData {
            address: located.address,
            bytes,
            total_bytes: located.total_bytes,
            elem_type: located.elem_type,
            extents: located.extents,
        })
    }

    async fn locate(&mut self, expr: &str) -> Result<Located, String> {
        // `frame variable` does not start the expression parser, so it is fast.
        // It also gives the correct address of an array.
        if is_variable_path(expr) {
            if let Ok(dump) = self.dump("frame variable", 1, expr).await {
                return self.locate_dump(expr, "frame variable", &dump).await;
            }
        }
        let dump = self.dump("expression", 1, expr).await?;
        self.locate_dump(expr, "expression", &dump).await
    }

    async fn locate_dump(
        &mut self,
        expr: &str,
        command: &str,
        dump: &Dump,
    ) -> Result<Located, String> {
        // The result of `expression` is a copy in lldb, so its address is not
        // an address in the program.
        let in_program = |address: Option<u64>| address.filter(|_| command != "expression");
        // For example `<variable not available>` in an optimized program.
        if dump.root.value.starts_with('<') {
            return Err(format!("`{expr}` is {}.", dump.root.value));
        }
        match classify(dump) {
            Kind::Pointer { address, elem } => self.pointer(expr, address, elem).await,
            Kind::NamedPointer { address } => {
                // `&(p)[0]` has the element type without the type name.
                let element = self.dump("expression", 1, &format!("&({expr})[0]")).await;
                match element.map(|dump| classify(&dump)) {
                    Ok(Kind::Metal { object }) => self.metal_buffer(expr, object).await,
                    Ok(Kind::Pointer { elem, .. }) => self.pointer(expr, address, elem).await,
                    _ => self.pointer(expr, address, None).await,
                }
            }
            Kind::Metal { object } => self.metal_buffer(expr, object).await,
            Kind::Array {
                address,
                elem,
                extents,
                stride,
            } => {
                let address = match in_program(address) {
                    Some(address) => address,
                    None => self.address_of(expr).await?,
                };
                let total_bytes = match (stride, extents.first()) {
                    (Some(stride), Some(count)) => stride.checked_mul(*count),
                    _ => self.size_of(expr).await,
                };
                Ok(Located {
                    address,
                    total_bytes,
                    elem_type: Some(elem),
                    extents,
                })
            }
            Kind::NamedArray {
                address,
                elem,
                inner,
                stride,
            } => {
                let address = match in_program(address) {
                    Some(address) => address,
                    None => self.address_of(expr).await?,
                };
                let total_bytes = self.size_of(expr).await;
                // Without a second element there is only one.
                let count = match (total_bytes, stride) {
                    (Some(total), Some(stride)) => total.checked_div(stride).unwrap_or(1),
                    _ => 1,
                };
                Ok(Located {
                    address,
                    total_bytes,
                    elem_type: Some(elem),
                    extents: std::iter::once(count).chain(inner).collect(),
                })
            }
            Kind::Vector { begin, end, elem } => vector(expr, begin, end, elem),
            Kind::HiddenVector { elem } => self.hidden_vector(expr, command, elem).await,
            Kind::Other => Err(format!(
                "`{expr}` has the type `{}`. {BUFFER_KINDS}",
                dump.root.type_
            )),
        }
    }

    async fn pointer(
        &mut self,
        expr: &str,
        address: u64,
        elem_type: Option<String>,
    ) -> Result<Located, String> {
        if address == 0 {
            return Err(format!("`{expr}` is a null pointer."));
        }
        // The size is 0 when the address is not the start of a heap block. The
        // other threads stay stopped: one of them can have the lock of the heap.
        let size = self
            .integers(&format!(
                "expression -a false -t 1000000 -- \
                 (unsigned long long)malloc_size((const void *){address:#x})"
            ))
            .await
            .ok()
            .and_then(|numbers| numbers.first().copied());
        Ok(Located {
            address,
            total_bytes: size.filter(|size| *size > 0),
            elem_type,
            extents: Vec::new(),
        })
    }

    /// A vector that does not have its data members at the first level.
    async fn hidden_vector(
        &mut self,
        expr: &str,
        command: &str,
        elem: Option<String>,
    ) -> Result<Located, String> {
        // Before LLVM 15, the members are in the base class `__vector_base`.
        if let Ok(dump) = self.dump(command, 3, expr).await {
            if let Kind::Vector { begin, end, elem } = classify(&dump) {
                return vector(expr, begin, end, elem);
            }
        }
        // A layout that this driver does not know: call the functions.
        let numbers = self
            .integers(&format!(
                "expression -- unsigned long long jade_v[3] = {{\
                 (unsigned long long)({expr}).data(), (unsigned long long)({expr}).size(), \
                 (unsigned long long)sizeof(*({expr}).data())}}; jade_v"
            ))
            .await?;
        let [address, count, size] = numbers[..] else {
            return Err(format!("lldb cannot read the vector `{expr}`."));
        };
        let total = count.saturating_mul(size);
        vector(expr, address, address.saturating_add(total), elem)
    }

    async fn metal_buffer(&mut self, expr: &str, object: u64) -> Result<Located, String> {
        if object == 0 {
            return Err(format!("`{expr}` is a null pointer."));
        }
        let numbers = self
            .integers(&format!(
                "expression -l objc++ -- unsigned long long jade_v[2] = {{\
                 (unsigned long long)[(id){object:#x} contents], \
                 (unsigned long long)[(id){object:#x} length]}}; jade_v"
            ))
            .await?;
        let [address, length] = numbers[..] else {
            return Err(format!("lldb cannot read the Metal buffer `{expr}`."));
        };
        if address == 0 {
            return Err(format!(
                "The Metal buffer `{expr}` has private storage, so the CPU cannot read it."
            ));
        }
        Ok(Located {
            address,
            total_bytes: Some(length),
            elem_type: None,
            extents: Vec::new(),
        })
    }

    async fn address_of(&mut self, expr: &str) -> Result<u64, String> {
        let dump = self
            .dump("expression", 1, &format!("&({expr})"))
            .await
            .map_err(|error| format!("lldb has no address for `{expr}`: {error}"))?;
        match classify(&dump) {
            Kind::Pointer { address, .. } | Kind::NamedPointer { address } => Ok(address),
            _ => Err(format!("lldb has no address for `{expr}`.")),
        }
    }

    async fn size_of(&mut self, expr: &str) -> Option<u64> {
        let numbers = self
            .integers(&format!("expression -- (unsigned long long)sizeof({expr})"))
            .await;
        numbers.ok()?.first().copied()
    }

    /// The type, the value, and the members of an expression.
    async fn dump(&mut self, command: &str, depth: u32, expr: &str) -> Result<Dump, String> {
        let text = self
            .query(&format!("{command} {} -- {expr}", dump_flags(depth)))
            .await?;
        Dump::parse(&text).ok_or_else(|| {
            error_text(&text).unwrap_or_else(|| format!("lldb gave no value for `{expr}`."))
        })
    }

    async fn integers(&mut self, command: &str) -> Result<Vec<u64>, String> {
        let text = self.query(command).await?;
        match result_integers(&text) {
            numbers if !numbers.is_empty() => Ok(numbers),
            _ => Err(error_text(&text).unwrap_or_else(|| "lldb gave no value.".to_string())),
        }
    }

    async fn read_memory(
        &mut self,
        located: &Located,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        let limit = max_bytes as u64;
        let wanted = located.total_bytes.map_or(limit, |total| total.min(limit));
        if wanted == 0 {
            return Ok(Vec::new());
        }
        let mut sizes = vec![wanted];
        if located.total_bytes.is_none() {
            // The pages after the first one can be unmapped.
            let to_page_end = PAGE_SIZES.map(|page| page - located.address % page);
            sizes.extend(to_page_end.into_iter().filter(|size| *size < wanted));
        }
        let mut result = Err(String::new());
        for size in sizes {
            let bytes = self.dump_memory(located.address, size).await;
            if bytes.is_ok() {
                return bytes;
            }
            // The first error is about the size that the caller wants.
            result = result.or_else(|first: String| match first.is_empty() {
                true => bytes,
                false => Err(first),
            });
        }
        result
    }

    /// Read `size` bytes. The result is shorter when the memory after them is
    /// not mapped.
    async fn dump_memory(&mut self, address: u64, size: u64) -> Result<Vec<u8>, String> {
        let file = DumpFile::new();
        let path = quote(&file.0.to_string_lossy());
        let text = self
            .query(&format!(
                "memory read --force --binary --outfile {path} --count {size} -- {address:#x}"
            ))
            .await?;
        match std::fs::read(&file.0) {
            Ok(bytes) if !bytes.is_empty() => Ok(bytes),
            _ => Err(error_text(&text)
                .unwrap_or_else(|| format!("lldb cannot read the memory at {address:#x}."))),
        }
    }

    // ── Commands ──

    async fn command(&mut self, command: &str) -> Reply {
        self.send(&[command.to_string()], self.command_timeout, false)
            .await
    }

    /// A command that needs its full reply.
    async fn query(&mut self, command: &str) -> Result<String, String> {
        let reply = self.command(command).await;
        if reply.complete {
            Ok(reply.text)
        } else if self.ended() {
            Err(NO_SESSION.to_string())
        } else {
            Err("lldb gave no reply in time.".to_string())
        }
    }

    /// Send commands with one marker after them, and wait for the marker. After
    /// a timeout the reply has the text so far, and the framer drops the text
    /// that arrives late.
    async fn send(&mut self, commands: &[String], limit: Duration, resumes: bool) -> Reply {
        if self.ended() {
            return Reply {
                text: String::new(),
                complete: false,
            };
        }
        let number = self.framer.begin(resumes);
        for command in commands {
            // A line break in the text of a user must not start a new command.
            self.outgoing.extend(one_line(command).bytes());
            self.outgoing.push(b'\n');
        }
        self.outgoing
            .extend(format!("{MARKER}{number}\n").into_bytes());

        let stop_signal = self.stop_signal.clone();
        let deadline = Instant::now() + limit;
        while !self.framer.done() && !self.closed && !self.stopping {
            tokio::select! {
                _ = self.pump() => {}
                _ = stop_signal.notified() => self.stopping = true,
                _ = sleep_until(deadline) => break,
            }
        }
        Reply {
            complete: self.framer.done(),
            text: self.framer.take_reply(),
        }
    }

    /// Do one step of the I/O: send a part of the commands, or read the next
    /// text of lldb or of the program. The future is safe to cancel.
    async fn pump(&mut self) {
        if self.closed {
            return;
        }
        let pty = self.pty.as_mut();
        let program = async {
            match pty {
                Some(pty) => pty.read().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            sent = self.stdin.write(&self.outgoing), if !self.outgoing.is_empty() => match sent {
                Ok(count) => drop(self.outgoing.drain(..count)),
                // lldb closed its stdin, so it is about to end.
                Err(_) => self.outgoing.clear(),
            },
            read = self.stdout.read(&mut self.chunk) => match read {
                Ok(count) if count > 0 => self.on_lldb_text(count),
                _ => self.on_lldb_closed(),
            },
            text = program => match text {
                Ok(text) => self.output(text),
                Err(_) => self.pty = None,
            },
            _ = self.child.wait() => {
                // A child of lldb can keep the pipe open, so do not wait for
                // the end of the pipe.
                while let Ok(count @ 1..) = self.stdout.try_read(&mut self.chunk) {
                    self.on_lldb_text(count);
                }
                self.on_lldb_closed();
            }
        }
    }

    fn on_lldb_text(&mut self, count: usize) {
        let text = self.decoder.push(&self.chunk[..count]);
        let output = self.framer.feed(&text);
        self.output(output);
    }

    fn on_lldb_closed(&mut self) {
        let tail = self.decoder.finish();
        let output = self.framer.feed(&tail) + &self.framer.finish();
        self.output(output);
        self.closed = true;
    }

    fn output(&mut self, text: String) {
        if !text.is_empty() {
            let _ = self.events.send(DebugEvent::Output(text));
        }
    }

    /// Emit the text that the program wrote before a stop or an exit, so the
    /// events are in the correct order.
    fn drain_program_output(&mut self) {
        if let Some(text) = self.pty.as_mut().map(Pty::drain) {
            self.output(text);
        }
    }

    // ── End ──

    /// End lldb and emit `Exited`.
    async fn finish(mut self) {
        match self.framer.exit {
            Some(code) => self.emit_exit(code),
            None => self.outgoing.extend(b"process kill\n"),
        }
        self.outgoing.extend(b"quit\n");
        let _ = timeout(KILL_FALLBACK, async {
            while !self.closed {
                self.pump().await;
            }
        })
        .await;
        if !self.closed {
            let _ = self.child.start_kill();
        }
        let status = match timeout(KILL_FALLBACK, self.child.wait()).await {
            Ok(Ok(status)) => status.code(),
            _ => {
                let _ = self.child.start_kill();
                None
            }
        };
        self.emit_exit(self.framer.exit.or(status).unwrap_or(-1));
    }

    fn emit_exit(&mut self, code: i32) {
        if !self.exit_sent {
            self.exit_sent = true;
            if let Some(text) = self.pty.as_mut().map(Pty::finish) {
                self.output(text);
            }
            let _ = self.events.send(DebugEvent::Exited(code));
        }
    }
}

/// A unique temporary file for one memory dump. The drop removes it.
struct DumpFile(std::path::PathBuf);

impl DumpFile {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("jade-buffer-{}-{number}.bin", std::process::id());
        DumpFile(std::env::temp_dir().join(name))
    }
}

impl Drop for DumpFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn vector(expr: &str, begin: u64, end: u64, elem: Option<String>) -> Result<Located, String> {
    let Some(total) = end.checked_sub(begin) else {
        return Err(format!("The vector `{expr}` is not initialized."));
    };
    Ok(Located {
        address: begin,
        total_bytes: Some(total),
        elem_type: elem,
        extents: Vec::new(),
    })
}

fn set_breakpoint_command(breakpoint: &Breakpoint) -> String {
    format!(
        "breakpoint set --file {} --line {}",
        quote(&breakpoint.file),
        breakpoint.line
    )
}

/// Put a text in quotes for the command line of lldb.
fn quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for c in text.chars() {
        // lldb evaluates the text between two backticks, also in quotes.
        if matches!(c, '"' | '\\' | '`') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

/// Replace the line breaks of a text with spaces.
fn one_line(text: &str) -> String {
    text.replace(['\n', '\r', '\0'], " ").trim().to_string()
}

/// The error of a launch: the text of lldb from its first `error:`.
fn start_error(text: &str, fallback: &str) -> std::io::Error {
    let message = match text.split_once("error: ") {
        Some((_, message)) => message.trim(),
        None => fallback,
    };
    std::io::Error::other(message.to_string())
}

#[cfg(test)]
#[path = "driver_tests.rs"]
mod tests;
