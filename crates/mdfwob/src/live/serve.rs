//! `mdfwob serve`: one IB connection, held for as long as it runs and shared by every `quote`,
//! `stream` and MCP server on this machine.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Args;
use interprocess::local_socket::traits::ListenerExt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::hub::{Batch, Feed, FeedInfo, Hub, Quote};
use super::ipc::{self, Line};
use super::symbol::LiveSymbol;
use crate::config::{Config, IbkrConfig};

/// A daemon asked to wait longer than this answers empty; the reader asks again.
const MAX_WAIT: Duration = Duration::from_secs(60);

#[derive(Debug, Args)]
#[command(
    override_usage = "mdfwob serve [start|stop|status] [CONFIG.toml] [OPTIONS]",
    after_help = "Holds one connection to IB Gateway/TWS and shares it: while it runs, `quote`, `stream` and
`mdfwob mcp --live` go through it, use its market-data lines, and need no connection of their own.

  serve           run in this terminal until Ctrl+C
  serve start     run in the background, logging to ~/.mdfwob/serve-PORT.log
  serve stop      end it, wherever it runs
  serve status    say whether it runs, and what it is streaming

It survives Gateway's daily restart and has no idle timeout. Other processes reach it through a
named pipe (a Unix socket elsewhere) that only your user can open. It writes nothing to the
archive. One runs per Gateway port."
)]
pub(crate) struct ServeArgs {
    /// `start`, `stop` or `status`, and an optional CONFIG.toml, in any order.
    #[arg(value_name = "ITEM", num_args = 0..)]
    items: Vec<String>,
    #[command(flatten)]
    connection: super::commands::ConnectionArgs,
    /// IB API client id. Overrides [ibkr] serve_client_id (default 19).
    #[arg(long)]
    client_id: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Request {
    Status,
    Quote {
        symbols: Vec<String>,
    },
    Subscribe {
        symbol: String,
        feed: Feed,
    },
    Unsubscribe {
        symbol: String,
        feed: Feed,
    },
    Read {
        after: Option<u64>,
        symbols: Vec<String>,
        limit: usize,
        wait_ms: u64,
    },
    Stop,
}

#[derive(Debug, Serialize, Deserialize)]
struct Reply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default)]
    value: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize)]
struct Status {
    version: String,
    pid: u32,
    connected: bool,
    feeds: Vec<FeedInfo>,
}

fn pipe_id(config: &IbkrConfig) -> String {
    format!("serve-{}", config.port)
}

impl ServeArgs {
    pub(crate) fn run(self) -> Result<()> {
        let mut action = None;
        let mut path: Option<PathBuf> = None;
        for item in &self.items {
            match item.as_str() {
                "start" | "stop" | "status" if action.is_none() => action = Some(item.as_str()),
                toml if toml.ends_with(".toml") && path.is_none() => path = Some(toml.into()),
                other => bail!("`{other}` is not a serve token; use start, stop or status"),
            }
        }
        let mut config = match &path {
            Some(path) => Config::read(path)
                .with_context(|| format!("failed to read config {}", path.display()))?,
            None => Config::default(),
        }
        .ibkr;
        self.connection.apply(&mut config);
        if let Some(id) = self.client_id {
            config.serve_client_id = id;
        }
        match action {
            None => run(&config),
            Some("start") => start(&config, path),
            Some("stop") => stop(&config),
            Some(_) => status(&config),
        }
    }
}

fn status(config: &IbkrConfig) -> Result<()> {
    let Some(remote) = Remote::find(config) else {
        println!("not running (port {})", config.port);
        return Ok(());
    };
    let status: Status = remote.ask(&Request::Status)?;
    println!(
        "running: pid {}, mdfwob {}, IB port {} {}",
        status.pid,
        status.version,
        config.port,
        if status.connected {
            "connected"
        } else {
            "NOT connected (retrying)"
        }
    );
    for feed in status.feeds {
        println!("  {} {:?}", feed.symbol, feed.feed);
    }
    Ok(())
}

fn stop(config: &IbkrConfig) -> Result<()> {
    let Some(remote) = Remote::find(config) else {
        println!("not running (port {})", config.port);
        return Ok(());
    };
    // It hangs up as it goes, which may beat the reply.
    let _ = remote.ask::<serde_json::Value>(&Request::Stop);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Remote::find(config).is_some() {
        if Instant::now() > deadline {
            bail!("it was told to stop but still answers");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("stopped");
    Ok(())
}

/// Starts this program again as `serve`, detached from the terminal.
fn start(config: &IbkrConfig, path: Option<PathBuf>) -> Result<()> {
    if Remote::find(config).is_some() {
        bail!("already running (port {}); see `serve status`", config.port);
    }
    let log = ipc::home()?.join(format!("{}.log", pipe_id(config)));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| format!("opening {}", log.display()))?;
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("serve");
    if let Some(path) = path {
        command.arg(std::path::absolute(path)?);
    }
    command
        .args(["--host", &config.host])
        .args(["--port", &config.port.to_string()])
        .args(["--client-id", &config.serve_client_id.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(file);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP: no console, so no Ctrl+C from this one.
        command.creation_flags(0x0800_0000 | 0x0000_0200);
        keep_our_output_to_ourselves();
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().context("starting the background process")?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Remote::find(config).is_none() {
        if let Some(exit) = child.try_wait()? {
            bail!("it exited at once ({exit}); see {}", log.display());
        }
        if Instant::now() > deadline {
            bail!("it does not answer; see {}", log.display());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("started: pid {}, logging to {}", child.id(), log.display());
    Ok(())
}

/// Windows gives a child every inheritable handle, not only the three it is started with. When our
/// output is a pipe, the daemon would hold it open, and whoever reads it would wait for its end
/// for as long as the daemon runs.
#[cfg(windows)]
fn keep_our_output_to_ourselves() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        // SAFETY: a plain call on this process's own standard handles, which outlive it. One that
        // is missing or closed makes the call fail, which changes nothing.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Serves until told to stop. Answers from the start, connected to IB or not.
fn run(config: &IbkrConfig) -> Result<()> {
    if Remote::find(config).is_some() {
        bail!("already running (port {}); see `serve status`", config.port);
    }
    let listener = ipc::listen(&pipe_id(config))?;
    let hub: Arc<OnceLock<Hub>> = Arc::default();
    let address = format!("{}:{}", config.host, config.port);
    let (connecting, client_id) = (hub.clone(), config.serve_client_id);
    tracing::info!(address, client_id, "mdfwob serve is up");
    std::thread::Builder::new()
        .name("ib-connect".into())
        .spawn(move || {
            let mut warned = false;
            loop {
                match Hub::connect(&address, client_id) {
                    Ok(connected) => {
                        tracing::info!(address, "connected to IB");
                        // From here ibapi reconnects by itself.
                        let _ = connecting.set(connected);
                        return;
                    }
                    Err(error) if !warned => {
                        warned = true;
                        tracing::warn!("{error:#}; retrying every 10 s");
                    }
                    Err(_) => {}
                }
                std::thread::sleep(Duration::from_secs(10));
            }
        })?;
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let hub = hub.clone();
        let _ = std::thread::Builder::new()
            .name("reader".into())
            .spawn(move || attend(Line::new(stream), &hub));
    }
    Ok(())
}

/// Answers one process until it hangs up, then lets go of the feeds it held.
fn attend(mut line: Line, hub: &OnceLock<Hub>) {
    let mut held: Vec<(String, Feed)> = Vec::new();
    while let Ok(Some(request)) = line.receive::<Request>() {
        let stop = matches!(request, Request::Stop);
        let reply = match answer(request, hub, &mut held) {
            Ok(value) => Reply { error: None, value },
            Err(error) => Reply {
                error: Some(format!("{error:#}")),
                value: serde_json::Value::Null,
            },
        };
        let sent = line.send(&reply);
        if stop {
            tracing::info!("told to stop");
            std::process::exit(0);
        }
        if sent.is_err() {
            break;
        }
    }
    if let Some(hub) = hub.get() {
        for (symbol, feed) in held {
            hub.unsubscribe(&symbol, feed);
        }
    }
}

fn answer(
    request: Request,
    hub: &OnceLock<Hub>,
    held: &mut Vec<(String, Feed)>,
) -> Result<serde_json::Value> {
    let connected = || {
        hub.get()
            .context("`mdfwob serve` is not connected to IB yet; is Gateway running?")
    };
    Ok(match request {
        Request::Status => serde_json::to_value(Status {
            version: env!("CARGO_PKG_VERSION").into(),
            pid: std::process::id(),
            connected: hub.get().is_some_and(Hub::is_connected),
            feeds: hub.get().map(Hub::feeds).unwrap_or_default(),
        })?,
        Request::Quote { symbols } => {
            let symbols = symbols
                .iter()
                .map(|s| s.parse())
                .collect::<Result<Vec<LiveSymbol>>>()?;
            serde_json::to_value(connected()?.quote(&symbols))?
        }
        Request::Subscribe { symbol, feed } => {
            let symbol: LiveSymbol = symbol.parse()?;
            let key = (symbol.to_string(), feed);
            // Once per process, however often it asks.
            if !held.contains(&key) {
                connected()?.subscribe(&symbol, feed)?;
                held.push(key);
            }
            serde_json::Value::Null
        }
        Request::Unsubscribe { symbol, feed } => {
            let found = held.iter().position(|(s, f)| *s == symbol && *f == feed);
            if let Some(at) = found {
                held.swap_remove(at);
                connected()?.unsubscribe(&symbol, feed);
            }
            found.is_some().into()
        }
        Request::Read {
            after,
            symbols,
            limit,
            wait_ms,
        } => serde_json::to_value(connected()?.read(
            after,
            &symbols,
            limit,
            Duration::from_millis(wait_ms).min(MAX_WAIT),
        ))?,
        Request::Stop => serde_json::Value::Null,
    })
}

/// A running `serve`, seen from another process.
pub struct Remote {
    id: String,
    /// The feeds this process holds are tied to this connection: they end with it.
    holding: Mutex<Line>,
}

impl Remote {
    pub(super) fn find(config: &IbkrConfig) -> Option<Self> {
        let id = pipe_id(config);
        let holding = Mutex::new(Line::connect(&id)?);
        Some(Self { id, holding })
    }

    /// Asks over a connection of its own, so that a long read holds nothing else up.
    fn ask<T: DeserializeOwned>(&self, request: &Request) -> Result<T> {
        let mut line = Line::connect(&self.id).context("`mdfwob serve` stopped")?;
        value(line.ask(request)?)
    }

    fn ask_holding<T: DeserializeOwned>(&self, request: &Request) -> Result<T> {
        let mut line = self
            .holding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        value(line.ask(request)?)
    }

    /// Whether the daemon we hold feeds on is still there.
    pub(super) fn is_alive(&self) -> bool {
        self.ask_holding::<Status>(&Request::Status).is_ok()
    }

    pub(super) fn quote(&self, symbols: &[LiveSymbol]) -> Result<Vec<Quote>> {
        self.ask(&Request::Quote {
            symbols: symbols.iter().map(ToString::to_string).collect(),
        })
    }

    pub(super) fn subscribe(&self, symbol: &LiveSymbol, feed: Feed) -> Result<()> {
        self.ask_holding(&Request::Subscribe {
            symbol: symbol.to_string(),
            feed,
        })
    }

    pub(super) fn unsubscribe(&self, symbol: &LiveSymbol, feed: Feed) -> Result<bool> {
        self.ask_holding(&Request::Unsubscribe {
            symbol: symbol.to_string(),
            feed,
        })
    }

    pub(super) fn feeds(&self) -> Result<Vec<FeedInfo>> {
        Ok(self.ask::<Status>(&Request::Status)?.feeds)
    }

    pub(super) fn read(
        &self,
        after: Option<u64>,
        symbols: &[String],
        limit: usize,
        wait: Duration,
    ) -> Result<Batch> {
        self.ask(&Request::Read {
            after,
            symbols: symbols.to_vec(),
            limit,
            wait_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        })
    }
}

fn value<T: DeserializeOwned>(reply: Reply) -> Result<T> {
    if let Some(error) = reply.error {
        bail!(error);
    }
    Ok(serde_json::from_value(reply.value)?)
}
