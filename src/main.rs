mod http_server;
mod ui;

use std::fs::OpenOptions;
use std::io::{self, BufWriter, IsTerminal};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use clap::{ArgAction, Parser};
use crossterm::ExecutableCommand;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tftp_rs::server::{self, ServerConfig, ServerEvent};
use tokio::sync::{mpsc, watch};

use ui::App;

/// A high-performance TFTP server with a TUI dashboard.
#[derive(Parser, Debug)]
#[command(name = "tftp-rs", version, about)]
struct Cli {
    /// Local IP address to bind. Defaults to every interface. Give an
    /// explicit address to pin replies to one local interface.
    #[arg(long, default_value = "0.0.0.0")]
    bind: IpAddr,

    /// Bind every socket to this network interface, for example eth0. Covers
    /// the HTTP file server too. Linux and macOS only. An unknown interface
    /// aborts startup.
    #[arg(long)]
    interface: Option<String>,

    /// UDP port to listen on.
    #[arg(short, long, default_value_t = 69)]
    port: u16,

    /// Directory to serve / receive files.
    #[arg(short, long, default_value = ".")]
    dir: PathBuf,

    /// Optional file path to write logs to.
    #[arg(short, long)]
    log_file: Option<PathBuf>,

    /// Enable HTTP file server on the specified port. Shares the same directory as TFTP.
    #[arg(long)]
    http_port: Option<u16>,

    /// Local IP address for the HTTP file server. Defaults to --bind. Give
    /// 127.0.0.1, for instance, to serve TFTP to the network while keeping
    /// HTTP on this host.
    #[arg(long, requires = "http_port")]
    http_bind: Option<IpAddr>,

    /// Reply timeout in milliseconds. Lower values speed up transfers in
    /// unstable environments at the cost of more retransmissions.
    #[arg(short, long, default_value_t = 500)]
    timeout: u64,

    /// Largest RFC 2349 timeout, in seconds, a client may ask for. A request
    /// above it is not acknowledged and the transfer keeps --timeout. One no
    /// longer than --timeout is always accepted. 0 = refuse the option.
    #[arg(long, default_value_t = 10)]
    max_timeout: u8,

    /// Maximum block size (blksize) to negotiate with clients. Useful when
    /// accessing clients through a VPN with limited MTU. 0 = OS-detected max,
    /// otherwise at least 8.
    #[arg(long, default_value_t = 0)]
    max_block_size: usize,

    /// Maximum window size (RFC 7440) to negotiate with clients.
    /// Higher values improve throughput on high-latency links.
    /// 1 = classic stop-and-wait (disable windowing).
    #[arg(short = 'w', long, default_value_t = 1)]
    max_window_size: u16,

    /// Allow overwriting existing files on WRQ (upload). When disabled,
    /// uploads for existing files are rejected with an error.
    ///
    /// Takes an explicit value, because the default is already true and a
    /// bare flag could therefore never turn overwriting off. The bare form
    /// still parses, and still means true.
    #[arg(
        long,
        action = ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = true
    )]
    allow_overwrite: bool,

    /// Maximum number of retransmission attempts before giving up.
    #[arg(long, default_value_t = 10)]
    max_retries: u32,

    /// Maximum number of transfers in flight at once. Each one holds a socket
    /// and an open file, so this bounds the descriptors the server can use.
    /// 0 = unlimited.
    #[arg(long, default_value_t = 256)]
    max_concurrent_transfers: usize,

    /// Reject an upload once it passes this many bytes. 0 = unlimited.
    #[arg(long, default_value_t = 0)]
    max_upload_size: u64,

    /// Disable read (RRQ) requests. Only uploads will be accepted. Cannot be
    /// combined with --http-port, which would keep serving the same files.
    #[arg(long)]
    disable_read: bool,

    /// Disable write (WRQ) requests. Only downloads will be accepted.
    #[arg(long)]
    disable_write: bool,

    /// Keep every transfer on the listening port instead of giving each its
    /// own, for clients behind a stateful firewall or NAT. Departs from
    /// RFC 1350. On a host with several addresses, use it with --bind.
    #[arg(long)]
    single_port: bool,

    /// Run without the dashboard: print log lines to stdout, and stop on
    /// SIGTERM or Ctrl+C. Chosen automatically when stdin or stdout is not a
    /// terminal, as under systemd or in a container.
    #[arg(long)]
    headless: bool,
}

/// Refuse an `--http-bind` address the HTTP server could never be reached on.
///
/// `--interface` ties the HTTP socket to that device as well. An address
/// that belongs to another one, such as 127.0.0.1 next to `--interface eth0`,
/// still binds, but connections to it arrive on the other device and are
/// dropped, so the server would look up and answer nothing. A wildcard
/// address is fine: the interface is what narrows it.
fn check_http_bind(interface: Option<&str>, http_bind: Option<IpAddr>) -> Result<()> {
    if let (Some(interface), Some(http_bind)) = (interface, http_bind)
        && !http_bind.is_unspecified()
        && !ui::interface_has_address(interface, http_bind)
    {
        anyhow::bail!(
            "--http-bind {http_bind} is not an address of --interface {interface}, so the HTTP \
             server could never be reached on it; give one of that interface's addresses, or a \
             wildcard such as 0.0.0.0"
        );
    }
    Ok(())
}

/// Where the HTTP file server listens, if the command line turns it on:
/// `--http-bind`, or `--bind` without it.
fn http_addr(cli: &Cli) -> Option<SocketAddr> {
    cli.http_port
        .map(|port| SocketAddr::new(cli.http_bind.unwrap_or(cli.bind), port))
}

/// The server settings the command line asks for.
fn server_config(cli: &Cli) -> ServerConfig {
    ServerConfig {
        timeout_ms: cli.timeout,
        max_timeout_secs: cli.max_timeout,
        max_block_size: cli.max_block_size,
        max_window_size: cli.max_window_size,
        allow_overwrite: cli.allow_overwrite,
        max_retries: cli.max_retries,
        enable_read: !cli.disable_read,
        enable_write: !cli.disable_write,
        max_concurrent_transfers: cli.max_concurrent_transfers,
        max_upload_bytes: cli.max_upload_size,
        single_port: cli.single_port,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let tftp_addr = SocketAddr::new(cli.bind, cli.port);

    // Build server configuration from CLI args. The server would refuse
    // settings no transfer could use, but only once the dashboard has the
    // terminal, where the reason ends up as one log line among others. Done
    // first, so a bad value is reported before a log file is created or a
    // port is bound.
    let server_config = server_config(&cli);
    server_config
        .validate()
        .context("invalid --timeout or --max-block-size")?;

    // Fail before the dashboard takes over the terminal. A server error after
    // that point only reaches the user as a log line in the TUI.
    //
    // The interface is resolved on its own first, so an unknown one is not
    // reported under a "cannot bind" headline that sends the reader looking
    // for a port conflict.
    if let Some(interface) = cli.interface.as_deref() {
        server::validate_interface(interface)?;
    }
    check_http_bind(cli.interface.as_deref(), cli.http_bind)?;
    server::probe_bind(tftp_addr, cli.interface.as_deref())
        .with_context(|| format!("cannot bind TFTP server to {tftp_addr}"))?;

    // The HTTP file server hands out the same directory, and --disable-read
    // only ever reached the TFTP handlers. Asking for both told the operator
    // reads were off while every file stayed downloadable over HTTP, with no
    // hint that the flag had been overtaken. Refusing the combination says so
    // plainly and leaves the choice with whoever wrote the command line.
    if cli.disable_read && cli.http_port.is_some() {
        anyhow::bail!(
            "--http-port serves the same directory over HTTP, which --disable-read forbids; drop one of the two"
        );
    }

    // The HTTP listener is bound here and handed to the task, rather than
    // probed and rebound later, so nothing can take the port in between.
    let http_listener = match http_addr(&cli) {
        Some(http_addr) => Some(
            server::bind_tcp_listener(http_addr, cli.interface.as_deref())
                .with_context(|| format!("cannot bind HTTP server to {http_addr}"))?,
        ),
        None => None,
    };

    let dir = std::fs::canonicalize(&cli.dir)?;

    let log_writer = match cli.log_file {
        Some(ref path) => {
            let file = OpenOptions::new().create(true).append(true).open(path)?;
            Some(BufWriter::new(file))
        }
        None => None,
    };

    // Channel: server -> TUI event loop.
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<ServerEvent>();

    // Shutdown signal: TUI -> server.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Clone shutdown receiver for HTTP server before TFTP server consumes it.
    let http_shutdown_rx = shutdown_rx.clone();

    // Spawn the TFTP server in the background.
    let server_handle = {
        let dir = dir.clone();
        let tx = ev_tx.clone();
        let cfg = server_config.clone();
        let interface = cli.interface.clone();
        tokio::spawn(async move {
            let result = match interface.as_deref() {
                Some(interface) => {
                    server::run_on_interface(
                        tftp_addr,
                        interface,
                        dir,
                        tx.clone(),
                        shutdown_rx,
                        cfg,
                    )
                    .await
                }
                None => server::run(tftp_addr, dir, tx.clone(), shutdown_rx, cfg).await,
            };
            if let Err(e) = result {
                let _ = tx.send(ServerEvent::Log(format!("Server fatal: {e}")));
            }
        })
    };

    // Optionally spawn the HTTP file server on the listener bound above.
    let http_handle = http_listener.map(|http_listener| {
        let dir = dir.clone();
        let tx = ev_tx.clone();
        let interface = cli.interface.clone();
        tokio::spawn(async move {
            if let Err(e) =
                http_server::run(http_listener, interface, dir, tx.clone(), http_shutdown_rx).await
            {
                let _ = tx.send(ServerEvent::Log(format!("HTTP server fatal: {e}")));
            }
        })
    });

    // The dashboard needs a terminal to draw on and one to read keys from.
    // Without one, as under systemd or in a container, raw mode cannot even
    // be turned on, and the only useful thing to do is log.
    let no_terminal = !io::stdin().is_terminal() || !io::stdout().is_terminal();
    let headless = cli.headless || no_terminal;

    // Listen first: once raw mode is on, a signal left to its default action
    // would end the process with the terminal still in raw mode. Without the
    // dashboard there is no terminal to lose, and SIGHUP keeps whatever
    // action it came with: `nohup` sets it to ignored so the server outlives
    // the shell, and a handler here would override that.
    let terminate = listen_for_termination(!headless);

    let mut app = App::new(
        cli.bind,
        cli.interface.clone(),
        cli.port,
        http_addr(&cli),
        dir,
        log_writer,
    );
    app.online = true;

    let result = if headless {
        app.echo_logs();
        app.push_log("Starting tftp-rs...".into());
        if !cli.headless {
            app.push_log("No terminal: running without the dashboard".into());
        }
        run_headless(
            &mut app,
            &mut ev_rx,
            &server_handle,
            http_handle.as_ref(),
            &terminate,
        )
        .await
    } else {
        // ---------- TUI setup ----------
        let terminal_guard = TerminalGuard::take()?;
        let backend = CrosstermBackend::new(io::stdout());
        let mut terminal = Terminal::new(backend)?;
        app.push_log("Starting tftp-rs...".into());
        let result = run_tui(
            &mut terminal,
            &mut app,
            &mut ev_rx,
            &server_handle,
            &terminate,
        )
        .await;
        drop(terminal_guard);
        result
    };

    // ---------- Cleanup ----------
    app.push_log("Shutting down...".into());
    let _ = shutdown_tx.send(true);

    // Give the servers a moment to shut down cleanly. One deadline covers
    // both: graceful HTTP shutdown waits for downloads in progress, and
    // quitting should not wait for a slow client.
    let _ = tokio::time::timeout(Duration::from_millis(200), async {
        let _ = server_handle.await;
        if let Some(http_handle) = http_handle {
            let _ = http_handle.await;
        }
    })
    .await;

    // What the servers logged while stopping still belongs in the log file.
    while let Ok(ev) = ev_rx.try_recv() {
        handle_server_event(&mut app, ev);
    }

    result
}

/// The loop when running without the dashboard: log every server event
/// until asked to stop.
///
/// A server that stops on its own, TFTP or HTTP, ends the process with an
/// error. With no dashboard to show it offline, carrying on would leave a
/// process that looks alive to its service manager while not serving what
/// it was started for; exiting lets the manager notice and restart it.
async fn run_headless(
    app: &mut App,
    ev_rx: &mut mpsc::UnboundedReceiver<ServerEvent>,
    server_handle: &tokio::task::JoinHandle<()>,
    http_handle: Option<&tokio::task::JoinHandle<()>>,
    terminate: &AtomicBool,
) -> Result<()> {
    loop {
        if terminate.load(Ordering::Relaxed) {
            app.push_log("Stop requested by signal".into());
            return Ok(());
        }
        let stopped = if server_handle.is_finished() {
            Some("TFTP")
        } else if http_handle.is_some_and(|h| h.is_finished()) {
            Some("HTTP")
        } else {
            None
        };
        if let Some(which) = stopped {
            // Whatever it logged on the way out says why.
            while let Ok(ev) = ev_rx.try_recv() {
                handle_server_event(app, ev);
            }
            return Err(anyhow!("the {which} server stopped"));
        }
        tokio::select! {
            Some(ev) = ev_rx.recv() => handle_server_event(app, ev),
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

/// Main TUI event loop.
async fn run_tui(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    ev_rx: &mut mpsc::UnboundedReceiver<ServerEvent>,
    server_handle: &tokio::task::JoinHandle<()>,
    terminate: &AtomicBool,
) -> Result<()> {
    loop {
        if terminate.load(Ordering::Relaxed) {
            app.push_log("Stop requested by signal".into());
            return Ok(());
        }

        // Draw.
        terminal.draw(|f| ui::draw(f, app))?;

        // Poll for server events (drain all pending).
        while let Ok(ev) = ev_rx.try_recv() {
            handle_server_event(app, ev);
        }

        // The status badge must not claim ONLINE once the server task is gone.
        if server_handle.is_finished() {
            app.online = false;
        }

        // Periodically refresh interface IPs.
        app.refresh_interfaces_if_needed();

        // Poll for terminal / keyboard events with a short timeout so we
        // keep refreshing the screen.
        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
            && handle_key(app, key.code, key.modifiers) == KeyOutcome::Quit
        {
            return Ok(());
        }
    }
}

/// What a key press means for the dashboard loop.
#[derive(Debug, PartialEq, Eq)]
enum KeyOutcome {
    Continue,
    Quit,
}

/// Apply one key press to the dashboard.
fn handle_key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> KeyOutcome {
    // Raw mode turns Ctrl+C into an ordinary key instead of SIGINT, so it
    // has to be handled here to work as it does everywhere else: quit
    // straight away, dialog or not.
    if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
        return KeyOutcome::Quit;
    }
    if app.show_quit_dialog {
        match code {
            KeyCode::Char('y') | KeyCode::Char('Y') => return KeyOutcome::Quit,
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                app.show_quit_dialog = false;
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Tab => {
                app.quit_selection = !app.quit_selection;
            }
            KeyCode::Enter => {
                if app.quit_selection {
                    return KeyOutcome::Quit;
                }
                app.show_quit_dialog = false;
            }
            _ => {}
        }
    } else {
        match code {
            KeyCode::Char('q') | KeyCode::Esc => {
                app.show_quit_dialog = true;
                app.quit_selection = false;
            }
            KeyCode::Tab => app.cycle_focus(),
            KeyCode::Up => app.scroll_up(),
            KeyCode::Down => app.scroll_down(),
            _ => {}
        }
    }
    KeyOutcome::Continue
}

/// The terminal in raw mode on the alternate screen, put back as it was when
/// this is dropped.
///
/// Dropping covers every way out of `main` once the dashboard has the
/// terminal: an early return on an error as much as the normal exit.
/// Without it, a failure after raw mode is on leaves the shell unusable
/// until the user types `reset` blind.
struct TerminalGuard;

/// Whether the dashboard has the terminal, so there is something to restore.
/// Writing the escape sequences anyway would put them into the log a
/// service manager collects from a headless run.
static TERMINAL_IN_USE: AtomicBool = AtomicBool::new(false);

impl TerminalGuard {
    fn take() -> Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        TERMINAL_IN_USE.store(true, Ordering::SeqCst);
        // From here on, the guard puts back whatever was changed.
        let guard = Self;
        io::stdout().execute(EnterAlternateScreen)?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Leave raw mode and the alternate screen, if the dashboard has them. Safe
/// to call more than once, and from any thread.
fn restore_terminal() {
    if TERMINAL_IN_USE.swap(false, Ordering::SeqCst) {
        let _ = disable_raw_mode();
        let _ = io::stdout().execute(LeaveAlternateScreen);
    }
}

/// Restore the terminal before a panic in the dashboard is reported.
///
/// The panic message is printed before the stack unwinds, so dropping
/// [`TerminalGuard`] would come too late: the message would go to the
/// alternate screen and vanish with it, and the shell would be left in raw
/// mode by a panic that aborts.
///
/// Only a panic on this thread, the one the dashboard runs on, does it. The
/// servers run on the runtime's worker threads, and a panic in a transfer is
/// caught there and reported as a failed transfer while the dashboard keeps
/// running. Restoring the terminal for one of those would drop the running
/// dashboard out of raw mode.
fn install_panic_hook() {
    let dashboard = std::thread::current().id();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == dashboard {
            restore_terminal();
        }
        previous(info);
    }));
}

/// A flag that is set once the process is asked to stop from outside the
/// dashboard: SIGTERM, SIGHUP or SIGINT on Unix, and Ctrl+C, Ctrl+Break or
/// closing the console window on Windows.
///
/// Left to their default action, these end the process on the spot, with
/// the terminal still in raw mode and the servers stopped mid-transfer. With
/// the flag, the dashboard loop sees it within one poll and shuts down the
/// same way as when the user quits.
///
/// The handlers are in place by the time this returns, so there is no
/// window in which one of these signals still ends the process outright.
///
/// Once installed they stay for the life of the process, so a second signal
/// is the way out when the first one is not acted on, say because the
/// dashboard is stuck writing to a stalled terminal: it puts the terminal
/// back and exits on the spot.
///
/// `hangup` says whether SIGHUP is among them. Only the dashboard needs it:
/// without one, SIGHUP is left as the process found it.
fn listen_for_termination(hangup: bool) -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    let set = Arc::clone(&flag);
    tokio::spawn(termination_signals(hangup, move || {
        if set.swap(true, Ordering::Relaxed) {
            restore_terminal();
            eprintln!("tftp-rs: stopped by a second signal before shutting down cleanly");
            std::process::exit(1);
        }
    }));
    flag
}

/// Start listening for the signals [`listen_for_termination`] covers, and
/// return a future that calls `on_signal` each time one arrives. A signal
/// that cannot be listened for keeps its default action.
#[cfg(unix)]
fn termination_signals(
    hangup: bool,
    mut on_signal: impl FnMut() + Send + 'static,
) -> impl Future<Output = ()> + Send + 'static {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate()).ok();
    let mut hangup = if hangup {
        signal(SignalKind::hangup()).ok()
    } else {
        None
    };
    let mut interrupt = signal(SignalKind::interrupt()).ok();
    async move {
        loop {
            tokio::select! {
                Some(()) = async { terminate.as_mut()?.recv().await } => {}
                Some(()) = async { hangup.as_mut()?.recv().await } => {}
                Some(()) = async { interrupt.as_mut()?.recv().await } => {}
                else => std::future::pending().await,
            }
            on_signal();
        }
    }
}

#[cfg(windows)]
fn termination_signals(
    _hangup: bool,
    mut on_signal: impl FnMut() + Send + 'static,
) -> impl Future<Output = ()> + Send + 'static {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};

    let mut interrupt = ctrl_c().ok();
    let mut brk = ctrl_break().ok();
    let mut close = ctrl_close().ok();
    async move {
        loop {
            tokio::select! {
                Some(()) = async { interrupt.as_mut()?.recv().await } => {}
                Some(()) = async { brk.as_mut()?.recv().await } => {}
                Some(()) = async { close.as_mut()?.recv().await } => {}
                else => std::future::pending().await,
            }
            on_signal();
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn termination_signals(
    _hangup: bool,
    _on_signal: impl FnMut() + Send + 'static,
) -> impl Future<Output = ()> + Send + 'static {
    std::future::pending()
}

fn handle_server_event(app: &mut App, ev: ServerEvent) {
    match ev {
        ServerEvent::Log(msg) => app.push_log(msg),
        ServerEvent::TransferStarted(info) => {
            app.push_log(format!(
                "Transfer #{} started: {} {} ({})",
                info.id,
                match info.kind {
                    server::TransferKind::Download => "DL",
                    server::TransferKind::Upload => "UL",
                },
                info.filename,
                info.peer,
            ));
            app.transfers.push(info);
        }
        ServerEvent::TransferProgress {
            id,
            transferred,
            total_bytes,
        } => {
            if let Some(tf) = app.transfers.iter_mut().find(|t| t.id == id) {
                tf.transferred = transferred;
                tf.total_bytes = total_bytes;
            }
        }
        ServerEvent::TransferComplete(id) => {
            app.transfers.retain(|t| t.id != id);
            app.push_log(format!("Transfer #{id} complete"));
        }
        ServerEvent::TransferFailed { id, error } => {
            app.transfers.retain(|t| t.id != id);
            app.push_log(format!("Transfer #{id} failed: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_for(args: &[&str]) -> ServerConfig {
        let mut argv = vec!["tftp-rs"];
        argv.extend_from_slice(args);
        server_config(&Cli::try_parse_from(argv).expect("arguments"))
    }

    #[test]
    fn single_port_is_off_unless_asked_for() {
        assert!(!config_for(&[]).single_port);
        assert!(config_for(&["--single-port"]).single_port);
    }

    fn test_app() -> App {
        App::new(
            "127.0.0.1".parse().unwrap(),
            None,
            69,
            None,
            std::env::temp_dir(),
            None,
        )
    }

    fn press(app: &mut App, code: KeyCode) -> KeyOutcome {
        handle_key(app, code, KeyModifiers::NONE)
    }

    #[test]
    fn ctrl_c_quits_from_anywhere() {
        let mut app = test_app();
        assert_eq!(
            handle_key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL),
            KeyOutcome::Quit
        );
        app.show_quit_dialog = true;
        assert_eq!(
            handle_key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL),
            KeyOutcome::Quit
        );
        // A plain c is just a key.
        app.show_quit_dialog = false;
        assert_eq!(press(&mut app, KeyCode::Char('c')), KeyOutcome::Continue);
    }

    #[test]
    fn q_asks_before_quitting() {
        let mut app = test_app();
        for open in [KeyCode::Char('q'), KeyCode::Esc] {
            assert_eq!(press(&mut app, open), KeyOutcome::Continue);
            assert!(app.show_quit_dialog);
            assert!(!app.quit_selection, "the dialog starts on No");
            assert_eq!(press(&mut app, KeyCode::Char('n')), KeyOutcome::Continue);
            assert!(!app.show_quit_dialog);
        }

        // Enter on No closes the dialog; toggled to Yes, it quits.
        press(&mut app, KeyCode::Char('q'));
        assert_eq!(press(&mut app, KeyCode::Enter), KeyOutcome::Continue);
        assert!(!app.show_quit_dialog);
        press(&mut app, KeyCode::Char('q'));
        press(&mut app, KeyCode::Right);
        assert!(app.quit_selection);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Left);
        assert_eq!(press(&mut app, KeyCode::Enter), KeyOutcome::Quit);

        // y quits straight from the dialog, and only from there.
        let mut app = test_app();
        assert_eq!(press(&mut app, KeyCode::Char('y')), KeyOutcome::Continue);
        press(&mut app, KeyCode::Esc);
        assert_eq!(press(&mut app, KeyCode::Char('Y')), KeyOutcome::Quit);
    }

    #[test]
    fn tab_and_arrows_move_around_the_panels() {
        let mut app = test_app();
        assert_eq!(app.focused_panel, ui::FocusedPanel::Logs);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focused_panel, ui::FocusedPanel::Files);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.files_scroll, 1);
        // While the dialog is open, Tab toggles the choice instead.
        press(&mut app, KeyCode::Char('q'));
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focused_panel, ui::FocusedPanel::Files);
        assert!(app.quit_selection);
    }

    #[test]
    fn server_events_track_transfers_and_reach_the_log() {
        let mut app = test_app();
        let info = server::TransferInfo {
            id: 7,
            peer: "192.0.2.7:4000".parse().unwrap(),
            filename: "fw.bin".into(),
            kind: server::TransferKind::Download,
            total_bytes: 1000,
            transferred: 0,
            started: std::time::Instant::now(),
            size_known: true,
        };
        handle_server_event(&mut app, ServerEvent::TransferStarted(info.clone()));
        assert_eq!(app.transfers.len(), 1);
        assert!(
            app.logs
                .back()
                .unwrap()
                .contains("Transfer #7 started: DL fw.bin (192.0.2.7:4000)")
        );

        handle_server_event(
            &mut app,
            ServerEvent::TransferProgress {
                id: 7,
                transferred: 512,
                total_bytes: 1000,
            },
        );
        assert_eq!(app.transfers[0].transferred, 512);
        // Progress for a transfer that is not shown changes nothing.
        handle_server_event(
            &mut app,
            ServerEvent::TransferProgress {
                id: 99,
                transferred: 1,
                total_bytes: 1,
            },
        );
        assert_eq!(app.transfers[0].transferred, 512);

        handle_server_event(&mut app, ServerEvent::TransferComplete(7));
        assert!(app.transfers.is_empty());
        assert!(app.logs.back().unwrap().contains("Transfer #7 complete"));

        let upload = server::TransferInfo {
            id: 8,
            kind: server::TransferKind::Upload,
            ..info
        };
        handle_server_event(&mut app, ServerEvent::TransferStarted(upload));
        assert!(app.logs.back().unwrap().contains("started: UL"));
        handle_server_event(
            &mut app,
            ServerEvent::TransferFailed {
                id: 8,
                error: "timeout".into(),
            },
        );
        assert!(app.transfers.is_empty());
        assert!(
            app.logs
                .back()
                .unwrap()
                .contains("Transfer #8 failed: timeout")
        );

        handle_server_event(&mut app, ServerEvent::Log("plain line".into()));
        assert!(app.logs.back().unwrap().ends_with("plain line"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_termination_signal_sets_the_stop_flag() {
        let flag = listen_for_termination(true);
        assert!(!flag.load(Ordering::Relaxed));

        // SIGHUP: the one of the three nothing else in a test run sends.
        // The handler is already in place, so this cannot kill the process.
        assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGHUP) }, 0);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !flag.load(Ordering::Relaxed) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the flag was never set"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn cli_for(args: &[&str]) -> Result<Cli, clap::Error> {
        let mut argv = vec!["tftp-rs"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv)
    }

    #[test]
    fn http_listens_on_its_own_address_when_given_one() {
        let shared = cli_for(&["--bind", "192.0.2.1", "--http-port", "8080"]).expect("arguments");
        assert_eq!(http_addr(&shared), Some("192.0.2.1:8080".parse().unwrap()));

        let local =
            cli_for(&["--http-port", "8080", "--http-bind", "127.0.0.1"]).expect("arguments");
        assert_eq!(http_addr(&local), Some("127.0.0.1:8080".parse().unwrap()));

        assert_eq!(http_addr(&cli_for(&[]).expect("arguments")), None);
        assert!(
            cli_for(&["--http-bind", "127.0.0.1"]).is_err(),
            "--http-bind means nothing without --http-port"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_http_address_off_the_interface_is_refused() {
        let loopback = if cfg!(target_os = "macos") {
            "lo0"
        } else {
            "lo"
        };
        let on_it: IpAddr = "127.0.0.1".parse().unwrap();
        let elsewhere: IpAddr = "192.0.2.1".parse().unwrap();
        let wildcard: IpAddr = "0.0.0.0".parse().unwrap();

        assert!(check_http_bind(Some(loopback), Some(on_it)).is_ok());
        assert!(check_http_bind(Some(loopback), Some(wildcard)).is_ok());
        let error =
            check_http_bind(Some(loopback), Some(elsewhere)).expect_err("off the interface");
        assert!(error.to_string().contains("192.0.2.1"), "{error}");

        // Nothing to check without both.
        assert!(check_http_bind(None, Some(elsewhere)).is_ok());
        assert!(check_http_bind(Some(loopback), None).is_ok());
    }

    #[test]
    fn the_timeout_cap_defaults_to_ten_seconds() {
        assert_eq!(config_for(&[]).max_timeout_secs, 10);
        assert_eq!(config_for(&["--max-timeout", "0"]).max_timeout_secs, 0);
        assert_eq!(config_for(&["--max-timeout", "255"]).max_timeout_secs, 255);
    }

    #[test]
    fn a_zero_timeout_is_refused() {
        assert!(config_for(&["--timeout", "0"]).validate().is_err());
        assert!(config_for(&["--timeout", "1"]).validate().is_ok());
    }

    #[test]
    fn a_block_size_below_eight_is_refused() {
        for size in ["1", "4", "7"] {
            assert!(config_for(&["--max-block-size", size]).validate().is_err());
        }
        for size in ["0", "8", "1428"] {
            assert!(config_for(&["--max-block-size", size]).validate().is_ok());
        }
    }
}
