mod http_server;
mod ui;

use std::fs::OpenOptions;
use std::io::{self, BufWriter};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{ArgAction, Parser};
use crossterm::ExecutableCommand;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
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
    let http_listener = match cli.http_port {
        Some(http_port) => {
            let http_addr = SocketAddr::new(cli.bind, http_port);
            Some(
                server::bind_tcp_listener(http_addr, cli.interface.as_deref())
                    .with_context(|| format!("cannot bind HTTP server to {http_addr}"))?,
            )
        }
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

    // ---------- TUI setup ----------
    enable_raw_mode()?;
    io::stdout().execute(EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(
        cli.bind,
        cli.interface.clone(),
        cli.port,
        cli.http_port,
        dir,
        log_writer,
    );
    app.online = true;
    app.push_log("Starting tftp-rs...".into());

    let result = run_tui(&mut terminal, &mut app, &mut ev_rx, &server_handle).await;

    // Log shutdown before cleanup.
    app.push_log("Shutting down...".into());

    // ---------- Cleanup ----------
    let _ = shutdown_tx.send(true);
    disable_raw_mode()?;
    io::stdout().execute(LeaveAlternateScreen)?;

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

/// Main TUI event loop.
async fn run_tui(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    ev_rx: &mut mpsc::UnboundedReceiver<ServerEvent>,
    server_handle: &tokio::task::JoinHandle<()>,
) -> Result<()> {
    loop {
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
        {
            if app.show_quit_dialog {
                match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => return Ok(()),
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                        app.show_quit_dialog = false;
                    }
                    KeyCode::Left | KeyCode::Right | KeyCode::Tab => {
                        app.quit_selection = !app.quit_selection;
                    }
                    KeyCode::Enter => {
                        if app.quit_selection {
                            return Ok(());
                        } else {
                            app.show_quit_dialog = false;
                        }
                    }
                    _ => {}
                }
            } else {
                match key.code {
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
        }
    }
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
