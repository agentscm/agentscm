//! `client mcp` from the managed install is a thin shim (#951). It keeps the agent's stdio
//! session and runs the installed binary as its server (`client mcp --direct`). When an update
//! replaces the installed binary, it waits until no call is in flight, starts the new binary,
//! replays the agent's `initialize`, and goes on: the session never restarts and no call drops.
//! Each session keeps its own server process, so nothing is shared between sessions.
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::client_mcp::{LinkStamp, read_link_stamp};

/// Set on the server: its value names this agent session for clients without hooks, the same
/// across servers, and it tells the server the shim reloads it, so it asks for no restart.
pub(crate) const SHIM_ENV: &str = "AGENTSCM_MCP_SHIM";
const CHECK: Duration = Duration::from_secs(2);
/// A server that exits sooner than this after starting cannot stay up: stop, do not loop.
const SETTLE: Duration = Duration::from_secs(5);
const RESTARTED: &str = "AgentSCM's MCP server stopped while this call ran, so it may not have finished. Check its effect before you call again.";

enum Event {
    Host(Vec<u8>),
    HostClosed,
    Server(u64, Vec<u8>),
    ServerClosed(u64),
}

/// The installed binary to run, when this process is the managed install. Otherwise (a
/// development build, tests, a package manager's copy) `client mcp` serves in-process.
pub(crate) fn target() -> Option<PathBuf> {
    let home = crate::client_update::home_dir()?;
    let exe = std::env::current_exe().ok()?;
    crate::client_update::is_managed_install_exe(&home, &exe)
        .then(|| crate::quickstart::binary::bin_dir(&home).join(crate::quickstart::binary::LINK))
}

struct Server {
    generation: u64,
    child: Child,
    /// Taken when the agent has closed its input, so the server finishes and exits.
    stdin: Option<ChildStdin>,
    started: Instant,
    stamp: Option<LinkStamp>,
}

impl Server {
    fn start(target: &Path, token: &str, generation: u64, events: &Sender<Event>) -> Option<Self> {
        let stamp = read_link_stamp(target);
        let mut command = Command::new(target);
        command
            // The agent's own arguments (global flags, `--root`), then the server flag.
            .args(std::env::args_os().skip(1))
            .arg("--direct")
            .env(SHIM_ENV, token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        // CREATE_NO_WINDOW: a shim started without a console must not flash one per reload.
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
        let mut child = command.spawn().ok()?;
        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let events = events.clone();
        std::thread::spawn(move || {
            for line in lines(stdout) {
                if events.send(Event::Server(generation, line)).is_err() {
                    return;
                }
            }
            let _ = events.send(Event::ServerClosed(generation));
        });
        Some(Self {
            generation,
            child,
            stdin: Some(stdin),
            started: Instant::now(),
            stamp,
        })
    }

    /// Close its input, so it finishes and exits, and reap it off this thread.
    fn retire(self) {
        let Self {
            stdin, mut child, ..
        } = self;
        drop(stdin);
        std::thread::spawn(move || child.wait());
    }
}

fn lines(read: impl std::io::Read) -> impl Iterator<Item = Vec<u8>> {
    let mut read = BufReader::new(read);
    std::iter::from_fn(move || {
        let mut line = Vec::new();
        match read.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line),
        }
    })
}

/// What the shim tracks of the agent's session, apart from the processes.
#[derive(Default)]
pub(crate) struct Session {
    initialize: Option<Vec<u8>>,
    initialized: Option<Vec<u8>>,
    /// The agent's requests the server has not answered, by JSON id.
    in_flight: HashMap<String, Value>,
    /// The id of the replayed `initialize`, whose reply the agent already had.
    replaying: Option<String>,
    /// Agent lines that arrive during a replay, sent once it is answered.
    held: Vec<Vec<u8>>,
}

/// Where lines go after the session has seen them.
#[derive(Debug, PartialEq)]
pub(crate) enum Route {
    Server(Vec<Vec<u8>>),
    Agent(Vec<Vec<u8>>),
    Nowhere,
}

impl Session {
    pub(crate) fn agent_line(&mut self, line: Vec<u8>) -> Route {
        let message: Value = serde_json::from_slice(&line).unwrap_or_default();
        match message["method"].as_str() {
            Some("initialize") => self.initialize = Some(line.clone()),
            Some("notifications/initialized") => self.initialized = Some(line.clone()),
            _ => {}
        }
        if message.get("method").is_some()
            && let Some(id) = message.get("id")
        {
            self.in_flight.insert(id.to_string(), id.clone());
        }
        if self.replaying.is_some() {
            // The saved copy goes to the new server once it answers the replay.
            if message["method"] != "notifications/initialized" {
                self.held.push(line);
            }
            return Route::Nowhere;
        }
        Route::Server(vec![line])
    }

    pub(crate) fn replaying(&self) -> bool {
        self.replaying.is_some()
    }

    /// The new server died before answering the replay: the old one takes the held lines.
    pub(crate) fn abandon(&mut self) -> Route {
        self.replaying = None;
        Route::Server(std::mem::take(&mut self.held))
    }

    pub(crate) fn server_line(&mut self, line: Vec<u8>) -> Route {
        let message: Value = serde_json::from_slice(&line).unwrap_or_default();
        if message.get("method").is_none()
            && let Some(id) = message.get("id").map(Value::to_string)
        {
            if self.replaying.as_ref() == Some(&id) {
                self.replaying = None;
                let mut send: Vec<_> = self.initialized.iter().cloned().collect();
                send.append(&mut self.held);
                return Route::Server(send);
            }
            self.in_flight.remove(&id);
        }
        Route::Agent(vec![line])
    }

    /// A new server takes over: replay `initialize` first, when the agent sent one.
    pub(crate) fn restart(&mut self) -> Route {
        let Some(initialize) = self.initialize.clone() else {
            return Route::Nowhere;
        };
        let message: Value = serde_json::from_slice(&initialize).unwrap_or_default();
        self.replaying = message.get("id").map(Value::to_string);
        Route::Server(vec![initialize])
    }

    /// The server stopped unexpectedly: answer what it held, since it may have run.
    pub(crate) fn lost(&mut self) -> Route {
        self.replaying = None;
        self.held.clear();
        let errors: Vec<_> = self
            .in_flight
            .drain()
            .map(|(_, id)| {
                let error =
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":RESTARTED}});
                let mut line = serde_json::to_vec(&error).unwrap_or_default();
                line.push(b'\n');
                line
            })
            .collect();
        Route::Agent(errors)
    }

    pub(crate) fn idle(&self) -> bool {
        self.in_flight.is_empty() && self.replaying.is_none()
    }
}

/// Serve the agent through installed servers. `None` when the first server cannot start, before
/// any input is read, so the caller serves in-process instead.
pub(crate) fn run(target: &Path) -> Option<agentscm::Result<()>> {
    let mut random = [0_u8; 4];
    if getrandom::fill(&mut random).is_err() {
        random = std::process::id().to_be_bytes();
    }
    let token = format!("{:08x}", u32::from_be_bytes(random));
    let (events, receive) = mpsc::channel();
    let mut server = Server::start(target, &token, 0, &events)?;
    let agent = events.clone();
    std::thread::spawn(move || {
        for line in lines(std::io::stdin()) {
            if agent.send(Event::Host(line)).is_err() {
                return;
            }
        }
        let _ = agent.send(Event::HostClosed);
    });
    let mut session = Session::default();
    let mut stdout = std::io::stdout();
    let mut checked = Instant::now();
    // The server being replaced, kept until the new one answers the replayed `initialize`.
    let mut previous: Option<Server> = None;
    let mut closing = false;
    let result = loop {
        let route = match receive.recv_timeout(CHECK) {
            Ok(Event::Host(line)) => session.agent_line(line),
            Ok(Event::HostClosed) => {
                closing = true;
                Route::Nowhere
            }
            Err(RecvTimeoutError::Disconnected) => break Ok(()),
            Ok(Event::Server(generation, line)) if generation == server.generation => {
                let route = session.server_line(line);
                if !session.replaying()
                    && let Some(old) = previous.take()
                {
                    old.retire();
                }
                route
            }
            Ok(Event::ServerClosed(generation)) if generation == server.generation => {
                if let Some(old) = previous.take() {
                    // A new binary that cannot serve (a broken release) leaves the session on
                    // the old server, which does not retry that install.
                    let stamp = server.stamp.clone();
                    std::mem::replace(&mut server, old).retire();
                    server.stamp = stamp;
                    session.abandon()
                } else {
                    deliver(session.lost(), &mut server.stdin, &mut stdout);
                    if closing {
                        break Ok(());
                    }
                    if server.started.elapsed() < SETTLE {
                        break Err(agentscm::Error::Invalid(
                            "the AgentSCM MCP server exited as it started".into(),
                        ));
                    }
                    let Some(next) = Server::start(target, &token, server.generation + 1, &events)
                    else {
                        break Err(agentscm::Error::Invalid(
                            "the AgentSCM MCP server could not restart".into(),
                        ));
                    };
                    std::mem::replace(&mut server, next).retire();
                    session.restart()
                }
            }
            // An earlier server's leftovers, or a quiet moment.
            Ok(Event::Server(..) | Event::ServerClosed(_)) | Err(RecvTimeoutError::Timeout) => {
                Route::Nowhere
            }
        };
        deliver(route, &mut server.stdin, &mut stdout);
        if closing {
            // Once nothing is held, close the server's input: it answers what it has, then
            // exits, and its `ServerClosed` ends the shim.
            if !session.replaying() {
                drop(server.stdin.take());
            }
            continue;
        }
        // Between calls, move to a newly installed binary; if it cannot start, keep this one.
        if checked.elapsed() >= CHECK && session.idle() {
            checked = Instant::now();
            if read_link_stamp(target) != server.stamp
                && let Some(next) = Server::start(target, &token, server.generation + 1, &events)
            {
                previous = Some(std::mem::replace(&mut server, next));
                deliver(session.restart(), &mut server.stdin, &mut stdout);
                if !session.replaying()
                    && let Some(old) = previous.take()
                {
                    old.retire();
                }
            }
        }
    };
    if let Some(old) = previous {
        old.retire();
    }
    server.retire();
    Some(result)
}

/// A write to a server that has exited fails here and shows up as its `ServerClosed`.
fn deliver(route: Route, server: &mut Option<ChildStdin>, agent: &mut impl Write) {
    let (lines, out): (_, &mut dyn Write) = match (route, server) {
        (Route::Server(lines), Some(server)) => (lines, server),
        (Route::Agent(lines), _) => (lines, agent),
        (Route::Server(_) | Route::Nowhere, _) => return,
    };
    for line in lines {
        let _ = out.write_all(&line);
    }
    let _ = out.flush();
}

#[cfg(test)]
#[path = "client_mcp_shim_test.rs"]
mod tests;
