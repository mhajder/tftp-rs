use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Gauge, List, ListItem, Paragraph};

use tftp_rs::server::{TransferInfo, TransferKind, single_line};

/// How many log lines the dashboard keeps in memory.
const MAX_LOG_LINES: usize = 2_000;

/// How often the shared-files tree is rebuilt.
const TREE_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// How often to refresh the interface IP list.
const IP_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// Which panel currently has keyboard focus for scrolling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusedPanel {
    Files,
    Transfers,
    Logs,
}

/// Top-level application state shared between the event loop and the renderer.
pub struct App {
    pub bind: IpAddr,
    pub interface: Option<String>,
    pub port: u16,
    /// Where the HTTP file server listens, if it is on.
    pub http_addr: Option<SocketAddr>,
    pub dir: PathBuf,
    pub online: bool,
    pub logs: VecDeque<String>,
    pub transfers: Vec<TransferInfo>,
    pub log_scroll: u16,
    pub files_scroll: u16,
    pub transfers_scroll: u16,
    pub focused_panel: FocusedPanel,
    pub show_quit_dialog: bool,
    /// true = "Yes" selected, false = "No" selected.
    pub quit_selection: bool,
    pub interface_ips: Vec<String>,
    file_tree: Vec<TreeEntry>,
    /// Whether a walk has finished yet, so an empty `file_tree` can be told
    /// apart from one not read yet.
    tree_loaded: bool,
    /// When the last walk of the shared-files tree finished.
    last_tree_refresh: Instant,
    /// The walk in progress, if any. See [`App::refresh_tree_if_needed`].
    tree_walk: Option<std::sync::mpsc::Receiver<Vec<TreeEntry>>>,
    last_ip_refresh: Instant,
    log_writer: Option<BufWriter<File>>,
    /// Also print every log line to stdout. See [`App::echo_logs`].
    echo_logs: bool,
}

impl App {
    pub fn new(
        bind: IpAddr,
        interface: Option<String>,
        port: u16,
        http_addr: Option<SocketAddr>,
        dir: PathBuf,
        log_writer: Option<BufWriter<File>>,
    ) -> Self {
        // Only a wildcard bind reaches more than one address, so that is the
        // only case where enumerating the host's addresses tells the truth.
        // Even then, --interface narrows it to that interface's addresses.
        let interface_ips = if bind.is_unspecified() {
            get_interface_ips(bind, interface.as_deref())
        } else {
            Vec::new()
        };
        Self {
            bind,
            interface,
            port,
            http_addr,
            dir,
            online: false,
            logs: VecDeque::new(),
            transfers: Vec::new(),
            log_scroll: 0,
            files_scroll: 0,
            transfers_scroll: 0,
            focused_panel: FocusedPanel::Logs,
            show_quit_dialog: false,
            quit_selection: false,
            interface_ips,
            // Empty until the first walk, which the first frame starts.
            file_tree: Vec::new(),
            tree_loaded: false,
            // Far enough back that the first frame starts a walk.
            last_tree_refresh: Instant::now() - TREE_REFRESH_INTERVAL,
            tree_walk: None,
            last_ip_refresh: Instant::now(),
            log_writer,
            echo_logs: false,
        }
    }

    /// Rebuild the shared-files tree if it has gone stale.
    ///
    /// The walk reads every directory under the served root and stats every
    /// entry. Doing that per frame means ten full traversals a second, of a
    /// tree anyone with write access can grow.
    ///
    /// It runs on a thread of its own, and this only collects the result. On
    /// a slow or network-mounted directory a walk can take seconds, and run
    /// here it would freeze the dashboard for that long: no redraws, no keys,
    /// no log lines. Only one walk runs at a time, and the interval counts
    /// from when the last one finished, so a slow directory is not walked
    /// back to back.
    fn refresh_tree_if_needed(&mut self) {
        if let Some(walk) = &self.tree_walk {
            match walk.try_recv() {
                Ok(tree) => {
                    self.file_tree = tree;
                    self.tree_loaded = true;
                    self.last_tree_refresh = Instant::now();
                    self.tree_walk = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                // The walk panicked. Keep the old tree and try again later.
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.last_tree_refresh = Instant::now();
                    self.tree_walk = None;
                }
            }
        }
        if self.last_tree_refresh.elapsed() >= TREE_REFRESH_INTERVAL {
            let (tx, rx) = std::sync::mpsc::channel();
            let dir = self.dir.clone();
            let spawned = std::thread::Builder::new()
                .name("tree-walk".into())
                .spawn(move || {
                    let _ = tx.send(build_tree(&dir));
                });
            match spawned {
                Ok(_) => self.tree_walk = Some(rx),
                // No thread to be had right now: try again next interval.
                Err(_) => self.last_tree_refresh = Instant::now(),
            }
        }
    }

    pub fn refresh_interfaces_if_needed(&mut self) {
        if self.bind.is_unspecified() && self.last_ip_refresh.elapsed() >= IP_REFRESH_INTERVAL {
            self.interface_ips = get_interface_ips(self.bind, self.interface.as_deref());
            self.last_ip_refresh = Instant::now();
        }
    }

    /// Print every log line to stdout as well, for running without the
    /// dashboard, where stdout is the log a service manager collects.
    pub fn echo_logs(&mut self) {
        self.echo_logs = true;
    }

    pub fn push_log(&mut self, msg: String) {
        // Not ZonedDateTime::now(), which panics on a clock outside the years
        // jiff can represent: a bad clock should give a wrong stamp, not take
        // the server down.
        let now = jiff::Timestamp::try_from(std::time::SystemTime::now())
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
            .to_zoned_datetime(jiff::tz::TimeZone::system());
        // The last place a log line can still be made of more than one line.
        // Messages from the server arrive escaped already, but the dashboard
        // also builds its own out of a transfer's filename, which is whatever
        // the client asked for.
        let msg = single_line(&msg);

        // What is kept, in the log file or by whatever collects stdout, gets
        // the full date and offset: it is read later, maybe days later and
        // somewhere else. The dashboard is read now, so the time of day does.
        if self.log_writer.is_some() || self.echo_logs {
            let line = format!("{} {msg}", log_timestamp(&now));
            if let Some(ref mut w) = self.log_writer {
                let _ = writeln!(w, "{line}");
                let _ = w.flush();
            }
            // Not println!, which panics once whatever reads stdout has gone.
            if self.echo_logs {
                let mut out = std::io::stdout().lock();
                let _ = writeln!(out, "{line}");
                let _ = out.flush();
            }
        }

        self.logs
            .push_back(format!("{} {msg}", screen_timestamp(&now)));
        // One line per request, and a served directory is reachable by anyone
        // who can open a socket, so the buffer has to have an end. The file
        // written by --log-file keeps the full history.
        while self.logs.len() > MAX_LOG_LINES {
            self.logs.pop_front();
        }

        // Auto-scroll to bottom. The count is clamped rather than cast: at
        // 65536 lines a u16 wraps and the pane jumps back to the oldest entry
        // and stops following.
        let visible = 10;
        let total = u16::try_from(self.logs.len()).unwrap_or(u16::MAX);
        self.log_scroll = total.saturating_sub(visible);
    }

    pub fn scroll_up(&mut self) {
        match self.focused_panel {
            FocusedPanel::Files => {
                self.files_scroll = self.files_scroll.saturating_sub(1);
            }
            FocusedPanel::Transfers => {
                self.transfers_scroll = self.transfers_scroll.saturating_sub(1);
            }
            FocusedPanel::Logs => {
                self.log_scroll = self.log_scroll.saturating_sub(1);
            }
        }
    }

    pub fn scroll_down(&mut self) {
        match self.focused_panel {
            FocusedPanel::Files => {
                self.files_scroll = self.files_scroll.saturating_add(1);
            }
            FocusedPanel::Transfers => {
                self.transfers_scroll = self.transfers_scroll.saturating_add(1);
            }
            FocusedPanel::Logs => {
                let max = u16::try_from(self.logs.len())
                    .unwrap_or(u16::MAX)
                    .saturating_sub(1);
                if self.log_scroll < max {
                    self.log_scroll += 1;
                }
            }
        }
    }

    pub fn cycle_focus(&mut self) {
        self.focused_panel = match self.focused_panel {
            FocusedPanel::Files => FocusedPanel::Transfers,
            FocusedPanel::Transfers => FocusedPanel::Logs,
            FocusedPanel::Logs => FocusedPanel::Files,
        };
    }
}

// ---------------------------------------------------------------------------
// Timestamp helper
// ---------------------------------------------------------------------------

/// The time of day for a line on the dashboard, in local time: `[09:30:00]`.
fn screen_timestamp(at: &jiff::ZonedDateTime) -> String {
    at.strftime("[%H:%M:%S]").to_string()
}

/// The moment for a line that is kept: RFC 3339 with the UTC offset, so it
/// reads the same wherever and whenever the log is opened. One moment comes
/// out as `2025-07-04T09:30:00+02:00` in Berlin, `2025-07-04T07:30:00+00:00`
/// in UTC and `2025-07-04T03:30:00-04:00` in New York.
fn log_timestamp(at: &jiff::ZonedDateTime) -> String {
    at.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

// ---------------------------------------------------------------------------
// Interface IP helper
// ---------------------------------------------------------------------------

/// Addresses a wildcard-bound server actually answers on.
///
/// With `--interface` the socket option limits traffic to that interface, so
/// only its addresses qualify. Loopback is filtered out only when no
/// interface was named: asking for `lo0` and being told "none" would be
/// worse than useless.
///
/// An IPv4 wildcard answers on IPv4 addresses only. An IPv6 wildcard answers
/// on IPv6 addresses, and on IPv4 ones too on the usual dual-stack host, so
/// both are listed for it.
fn get_interface_ips(bind: IpAddr, interface: Option<&str>) -> Vec<String> {
    let mut ips: Vec<String> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|iface| match interface {
            Some(name) => interface_matches(&iface.name, name),
            None => !iface.is_loopback(),
        })
        .filter(|iface| bind.is_ipv6() || iface.addr.ip().is_ipv4())
        .map(|iface| iface.addr.ip().to_string())
        .collect();
    ips.sort();
    ips.dedup();
    ips
}

/// Whether `ip` is one of the addresses of the network interface `name`,
/// alias labels included (see [`interface_matches`]).
pub fn interface_has_address(name: &str, ip: IpAddr) -> bool {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .iter()
        .any(|iface| interface_matches(&iface.name, name) && iface.addr.ip() == ip)
}

/// Whether an address reported under `label` belongs to the device `wanted`.
///
/// Linux reports ifconfig-style secondary addresses under an alias label
/// such as `eth0:1`, while `SO_BINDTODEVICE("eth0")` serves them all. An
/// exact comparison would hide those addresses from the header, or empty it
/// entirely when every address on the device is aliased.
fn interface_matches(label: &str, wanted: &str) -> bool {
    label == wanted || label.split_once(':').is_some_and(|(dev, _)| dev == wanted)
}

// ---------------------------------------------------------------------------
// Tree structures for shared files
// ---------------------------------------------------------------------------

struct TreeEntry {
    name: String,
    depth: usize,
    is_dir: bool,
    is_last: bool,
    size: Option<u64>,
    /// Whether each ancestor at depth 0..depth is the last child of its parent.
    ancestors_are_last: Vec<bool>,
}

/// How deep the shared-files tree is walked.
///
/// TFTP uploads create the directories in their path, so the depth of the
/// served tree is chosen by whoever can write to it, and this walk recurses
/// on the thread that draws the interface.
const MAX_TREE_DEPTH: usize = 16;

/// How many entries the tree will collect before it stops, across the whole
/// tree.
///
/// Only a screenful is ever shown, and the alternative is walking an
/// arbitrarily large directory on every frame.
const MAX_TREE_ENTRIES: usize = 5_000;

fn build_tree(dir: &Path) -> Vec<TreeEntry> {
    let mut entries = Vec::new();
    walk_tree(dir, 0, &[], &mut entries);
    entries
}

/// Append the tree under `dir` to `entries`, depth first, until it holds
/// [`MAX_TREE_ENTRIES`].
///
/// The limit applies to `entries` as a whole. Checked against each
/// directory's own entries instead, every subdirectory would get a budget of
/// its own, and a tree of a few thousand directories holding a few thousand
/// entries each would be walked in full twice a second.
fn walk_tree(dir: &Path, depth: usize, ancestors_are_last: &[bool], entries: &mut Vec<TreeEntry>) {
    let remaining = MAX_TREE_ENTRIES.saturating_sub(entries.len());
    if depth >= MAX_TREE_DEPTH || remaining == 0 {
        return;
    }

    // Reading more than can still be shown would only be thrown away, and a
    // single directory can hold any number of uploads. A directory that is
    // cut short shows an arbitrary selection, still sorted.
    let mut children: Vec<_> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.filter_map(|e| e.ok()).take(remaining).collect(),
        Err(_) => return,
    };

    sort_dirs_first(&mut children);

    let count = children.len();
    for (i, entry) in children.into_iter().enumerate() {
        if entries.len() >= MAX_TREE_ENTRIES {
            break;
        }
        let is_last = i + 1 == count;
        let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
        let name = entry.file_name().to_string_lossy().to_string();
        let size = if is_dir {
            None
        } else {
            entry.metadata().ok().map(|m| m.len())
        };

        entries.push(TreeEntry {
            name: name.clone(),
            depth,
            is_dir,
            is_last,
            size,
            ancestors_are_last: ancestors_are_last.to_vec(),
        });

        if is_dir {
            let mut child_ancestors = ancestors_are_last.to_vec();
            child_ancestors.push(is_last);
            walk_tree(&dir.join(&name), depth + 1, &child_ancestors, entries);
        }
    }
}

fn format_tree_entry(entry: &TreeEntry) -> Line<'static> {
    let mut prefix = String::new();

    // Build indentation from ancestor information.
    for &ancestor_is_last in &entry.ancestors_are_last {
        if ancestor_is_last {
            prefix.push_str("    ");
        } else {
            prefix.push_str(" \u{2502}  "); // │
        }
    }

    // Add the branch connector.
    if entry.depth > 0 || !entry.ancestors_are_last.is_empty() {
        if entry.is_last {
            prefix.push_str(" \u{2514}\u{2500}\u{2500} "); // └──
        } else {
            prefix.push_str(" \u{251c}\u{2500}\u{2500} "); // ├──
        }
    }

    if entry.is_dir {
        Line::from(vec![
            Span::styled(format!(" {prefix}"), Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{}/", single_line(&entry.name)),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ])
    } else {
        let size_str = entry
            .size
            .map(|s| format!("  ({})", human_bytes(s)))
            .unwrap_or_default();
        Line::from(vec![
            Span::styled(format!(" {prefix}"), Style::default().fg(Color::DarkGray)),
            Span::raw(single_line(&entry.name)),
            Span::styled(size_str, Style::default().fg(Color::DarkGray)),
        ])
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

pub fn draw(f: &mut Frame, app: &mut App) {
    // Overall vertical layout: Header | Middle | Logs
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),  // header
            Constraint::Min(10),    // middle (shared files + active transfers)
            Constraint::Length(12), // logs
        ])
        .split(f.area());

    draw_header(f, app, chunks[0]);
    draw_middle(f, app, chunks[1]);
    draw_logs(f, app, chunks[2]);

    if app.show_quit_dialog {
        draw_quit_dialog(f, app.quit_selection);
    }
}

// ---------------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------------

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let status = if app.online { "ONLINE" } else { "OFFLINE" };
    let status_style = if app.online {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    };

    // A wildcard bind really is reachable on every address, so list them. An
    // explicit --bind is reachable on exactly one, and listing the rest would
    // advertise addresses the server never answers on.
    let (bind_label, bind_value) = if app.bind.is_unspecified() {
        let ips = if app.interface_ips.is_empty() {
            "none".to_string()
        } else {
            app.interface_ips.join(", ")
        };
        ("Interfaces: ", ips)
    } else {
        ("Bind: ", app.bind.to_string())
    };

    let mut spans = vec![
        Span::styled(" Status: ", Style::default().fg(Color::DarkGray)),
        Span::styled(status, status_style),
        Span::raw("  |  "),
        Span::styled(bind_label, Style::default().fg(Color::DarkGray)),
        Span::styled(bind_value, Style::default().fg(Color::Cyan)),
    ];

    if let Some(ref interface) = app.interface {
        spans.push(Span::raw("  |  "));
        spans.push(Span::styled(
            "Interface: ",
            Style::default().fg(Color::DarkGray),
        ));
        spans.push(Span::styled(
            interface.clone(),
            Style::default().fg(Color::Cyan),
        ));
    }

    spans.push(Span::raw("  |  "));
    spans.push(Span::styled("Port: ", Style::default().fg(Color::DarkGray)));
    spans.push(Span::styled(
        format!("{}", app.port),
        Style::default().fg(Color::Cyan),
    ));

    if let Some(http) = app.http_addr {
        spans.push(Span::raw("  |  "));
        spans.push(Span::styled("HTTP: ", Style::default().fg(Color::DarkGray)));
        // The port alone when HTTP shares the TFTP address, the full address
        // when --http-bind put it somewhere else.
        let value = if http.ip() == app.bind {
            http.port().to_string()
        } else {
            http.to_string()
        };
        spans.push(Span::styled(value, Style::default().fg(Color::Cyan)));
    }

    spans.push(Span::raw("  |  "));
    spans.push(Span::styled(
        "Directory: ",
        Style::default().fg(Color::DarkGray),
    ));
    spans.push(Span::styled(
        app.dir.display().to_string(),
        Style::default().fg(Color::Cyan),
    ));

    let line = Line::from(spans);

    let block = Block::default().borders(Borders::ALL).title(" tftp-rs ");
    let para = Paragraph::new(line).block(block);
    f.render_widget(para, area);
}

// ---------------------------------------------------------------------------
// Middle: Shared Files (left) + Active Transfers (right)
// ---------------------------------------------------------------------------

fn draw_middle(f: &mut Frame, app: &mut App, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(area);

    draw_shared_files(f, app, cols[0]);
    draw_transfers(f, app, cols[1]);
}

fn draw_shared_files(f: &mut Frame, app: &mut App, area: Rect) {
    app.refresh_tree_if_needed();
    let tree = &app.file_tree;
    let items: Vec<ListItem> = if !app.tree_loaded {
        vec![ListItem::new(" (reading directory...)")]
    } else if tree.is_empty() {
        vec![ListItem::new(" (empty directory)")]
    } else {
        tree.iter()
            .map(|e| ListItem::new(format_tree_entry(e)))
            .collect()
    };

    let focused = app.focused_panel == FocusedPanel::Files;
    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
    };
    let title = if focused {
        " Shared Files (focused) "
    } else {
        " Shared Files "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(border_style);

    let inner_height = area.height.saturating_sub(2) as usize;
    let max_scroll = items.len().saturating_sub(inner_height) as u16;
    app.files_scroll = app.files_scroll.min(max_scroll);

    let visible: Vec<ListItem> = items
        .into_iter()
        .skip(app.files_scroll as usize)
        .take(inner_height)
        .collect();

    let list = List::new(visible)
        .block(block)
        .style(Style::default().fg(Color::White));
    f.render_widget(list, area);
}

fn draw_transfers(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focused_panel == FocusedPanel::Transfers;
    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
    };
    let title = if focused {
        " Active Transfers (focused) "
    } else {
        " Active Transfers "
    };

    if app.transfers.is_empty() {
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(border_style);
        let para = Paragraph::new(" No active transfers")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        f.render_widget(para, area);
        return;
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(border_style);
    let inner = block.inner(area);
    f.render_widget(block, area);

    let inner_height = inner.height as usize;
    // Each transfer uses 2 rows (info + gauge).
    let rows_per_transfer = 2usize;
    let visible_count = inner_height / rows_per_transfer;
    let max_scroll = app.transfers.len().saturating_sub(visible_count) as u16;
    app.transfers_scroll = app.transfers_scroll.min(max_scroll);

    let visible_transfers: Vec<&TransferInfo> = app
        .transfers
        .iter()
        .skip(app.transfers_scroll as usize)
        .take(visible_count)
        .collect();

    // Build constraints for visible transfers only.
    let constraints: Vec<Constraint> = visible_transfers
        .iter()
        .flat_map(|_| [Constraint::Length(1), Constraint::Length(1)])
        .chain(std::iter::once(Constraint::Min(0)))
        .collect();

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    for (i, tf) in visible_transfers.iter().enumerate() {
        let idx = i * 2;
        if idx + 1 >= rows.len() {
            break;
        }

        let kind_str = match tf.kind {
            TransferKind::Download => "DL",
            TransferKind::Upload => "UL",
        };
        let kind_color = match tf.kind {
            TransferKind::Download => Color::Cyan,
            TransferKind::Upload => Color::Yellow,
        };

        let elapsed = tf.started.elapsed().as_secs_f64().max(0.001);
        let speed = tf.transferred as f64 / elapsed;
        let speed_str = format!("{}/s", human_bytes(speed as u64));

        let info_line = Line::from(vec![
            Span::styled(
                format!(" [{kind_str}] "),
                Style::default().fg(kind_color).add_modifier(Modifier::BOLD),
            ),
            // Escaped the same way as in the log. ratatui would drop the
            // control characters anyway, but silently, so a name shown here
            // would not match the one in the log.
            Span::raw(format!("{} ", single_line(&tf.filename))),
            Span::styled(
                format!("({}) ", tf.peer),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(speed_str, Style::default().fg(Color::Green)),
        ]);
        f.render_widget(Paragraph::new(info_line), rows[idx]);

        // Progress gauge: a ratio when the size is known, otherwise just the
        // byte count.
        if tf.size_known {
            let ratio = if tf.total_bytes > 0 {
                (tf.transferred as f64 / tf.total_bytes as f64).min(1.0)
            } else {
                0.0
            };
            let label = format!(
                "{} / {}  ({:.0}%)",
                human_bytes(tf.transferred),
                human_bytes(tf.total_bytes),
                ratio * 100.0,
            );
            let gauge = Gauge::default()
                .gauge_style(Style::default().fg(kind_color).bg(Color::DarkGray))
                .label(label)
                .ratio(ratio);
            f.render_widget(gauge, rows[idx + 1]);
        } else {
            // Total unknown: an upload without tsize, or a download from a
            // handler that gave no size. Show transferred bytes only.
            let verb = match tf.kind {
                TransferKind::Download => "downloaded",
                TransferKind::Upload => "uploaded",
            };
            let label = format!("{} {verb}", human_bytes(tf.transferred));
            let gauge = Gauge::default()
                .gauge_style(Style::default().fg(kind_color).bg(Color::DarkGray))
                .label(label)
                .ratio(0.0);
            f.render_widget(gauge, rows[idx + 1]);
        }
    }
}

// ---------------------------------------------------------------------------
// Logs
// ---------------------------------------------------------------------------

fn draw_logs(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focused_panel == FocusedPanel::Logs;
    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
    };
    let title = if focused {
        " Logs (focused, Up/Down to scroll) "
    } else {
        " Logs (Tab to focus, Up/Down to scroll) "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(border_style);
    let inner_height = area.height.saturating_sub(2) as usize;
    let max_scroll = u16::try_from(app.logs.len())
        .unwrap_or(u16::MAX)
        .saturating_sub(inner_height as u16);
    app.log_scroll = app.log_scroll.min(max_scroll);

    let start = app.log_scroll as usize;
    let visible: Vec<ListItem> = app
        .logs
        .iter()
        .skip(start)
        .take(inner_height)
        .map(|l| ListItem::new(format!(" {l}")))
        .collect();

    let list = List::new(visible)
        .block(block)
        .style(Style::default().fg(Color::White));
    f.render_widget(list, area);
}

// ---------------------------------------------------------------------------
// Quit confirmation dialog
// ---------------------------------------------------------------------------

fn centered_rect(percent_x: u16, height: u16, area: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length((area.height.saturating_sub(height)) / 2),
            Constraint::Length(height),
            Constraint::Min(0),
        ])
        .split(area);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

fn draw_quit_dialog(f: &mut Frame, selected_yes: bool) {
    let area = centered_rect(40, 5, f.area());
    f.render_widget(Clear, area);

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Quit ")
        .border_style(Style::default().fg(Color::Yellow));

    let yes_style = if selected_yes {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Green)
    };

    let no_style = if !selected_yes {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Red)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Red)
    };

    let text = Paragraph::new(Line::from(vec![
        Span::raw(" Are you sure?  "),
        Span::styled(" Yes ", yes_style),
        Span::raw("  "),
        Span::styled(" No ", no_style),
    ]))
    .block(block)
    .centered();

    f.render_widget(text, area);
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Sort directory entries directories first, then by name ignoring case.
///
/// Each entry's key is worked out once. A comparator would look up both file
/// types and lowercase both names on every comparison, and the dashboard sorts
/// up to [`MAX_TREE_ENTRIES`] entries twice a second.
pub(crate) fn sort_dirs_first(entries: &mut [std::fs::DirEntry]) {
    entries.sort_by_cached_key(|entry| {
        let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
        (!is_dir, entry.file_name().to_string_lossy().to_lowercase())
    });
}

pub(crate) fn human_bytes(b: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    if b >= GB {
        format!("{:.1} GB", b as f64 / GB as f64)
    } else if b >= MB {
        format!("{:.1} MB", b as f64 / MB as f64)
    } else if b >= KB {
        format!("{:.1} KB", b as f64 / KB as f64)
    } else {
        format!("{b} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_match_accepts_the_device_and_its_aliases() {
        assert!(interface_matches("eth0", "eth0"));
        assert!(interface_matches("eth0:1", "eth0"));
    }

    fn app_for(dir: &Path) -> App {
        App::new(
            "127.0.0.1".parse().expect("address"),
            None,
            69,
            None,
            dir.to_path_buf(),
            None,
        )
    }

    /// Draw the whole dashboard into an in-memory terminal and return what
    /// it shows, one line per row.
    fn render(app: &mut App, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal.draw(|f| draw(f, app)).expect("draw");
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn transfer(
        id: u64,
        name: &str,
        kind: TransferKind,
        total: Option<u64>,
        done: u64,
    ) -> TransferInfo {
        TransferInfo {
            id,
            peer: "192.0.2.7:4000".parse().expect("address"),
            filename: name.to_string(),
            kind,
            total_bytes: total.unwrap_or(0),
            transferred: done,
            started: Instant::now(),
            size_known: total.is_some(),
        }
    }

    /// Run tree walks until the first one has finished.
    fn wait_for_tree(app: &mut App) {
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while !app.tree_loaded {
            assert!(Instant::now() < deadline, "the walk never finished");
            app.refresh_tree_if_needed();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn the_dashboard_shows_status_transfers_and_logs() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let mut app = app_for(dir.path());
        app.online = true;
        app.http_addr = Some("127.0.0.1:8080".parse().unwrap());
        app.transfers = vec![
            transfer(1, "fw.bin", TransferKind::Download, Some(1000), 500),
            transfer(2, "upload.cfg", TransferKind::Upload, None, 2048),
            transfer(3, "generated.txt", TransferKind::Download, None, 10),
        ];
        app.push_log("hello from the log".into());

        let screen = render(&mut app, 140, 40);
        for expected in [
            "ONLINE",
            "Port: 69",
            "HTTP: 8080",
            "[DL] fw.bin",
            "[UL] upload.cfg",
            "50%",
            "2.0 KB uploaded",
            "10 B downloaded",
            "hello from the log",
            "(reading directory...)",
        ] {
            assert!(
                screen.contains(expected),
                "missing {expected:?} in\n{screen}"
            );
        }

        app.online = false;
        app.transfers.clear();
        // HTTP on an address of its own is shown in full.
        app.http_addr = Some("0.0.0.0:8080".parse().unwrap());
        wait_for_tree(&mut app);
        let screen = render(&mut app, 140, 40);
        for expected in [
            "OFFLINE",
            "HTTP: 0.0.0.0:8080",
            "No active transfers",
            "(empty directory)",
        ] {
            assert!(
                screen.contains(expected),
                "missing {expected:?} in\n{screen}"
            );
        }
    }

    #[test]
    fn control_characters_in_names_are_shown_escaped() {
        let dir = tempfile::tempdir().expect("temporary directory");
        // Windows does not allow control characters in file names.
        let on_disk = cfg!(unix).then_some("disk\u{1b}[2Jname");
        if let Some(name) = on_disk {
            std::fs::write(dir.path().join(name), b"x").expect("test file");
        }
        let mut app = app_for(dir.path());
        let requested = "evil\u{1b}[31mred\nnext";
        app.transfers = vec![transfer(1, requested, TransferKind::Download, Some(10), 0)];
        wait_for_tree(&mut app);

        // ratatui drops control characters from its buffer on its own, so
        // checking that no escape reached the screen would pass either way.
        // What shows the escaping happened is the escaped text being there.
        let screen = render(&mut app, 140, 40);
        assert!(screen.contains(&single_line(requested)), "{screen}");
        if let Some(name) = on_disk {
            assert!(screen.contains(&single_line(name)), "{screen}");
        }
    }

    #[test]
    fn the_quit_dialog_shows_its_choice() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let mut app = app_for(dir.path());
        app.show_quit_dialog = true;
        let screen = render(&mut app, 100, 30);
        for expected in ["Quit", "Are you sure?", "Yes", "No"] {
            assert!(
                screen.contains(expected),
                "missing {expected:?} in\n{screen}"
            );
        }
        // The choice is shown only by colour, so look at the cells.
        let highlighted = |app: &mut App| {
            let backend = ratatui::backend::TestBackend::new(100, 30);
            let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
            terminal.draw(|f| draw(f, app)).expect("draw");
            let buffer = terminal.backend().buffer().clone();
            let row =
                |y: u16| -> Vec<&str> { (0..100_u16).map(|x| buffer[(x, y)].symbol()).collect() };
            let at = |cells: &[&str], word: &str| {
                let word: Vec<String> = word.chars().map(String::from).collect();
                cells.windows(word.len()).position(|w| w == word.as_slice())
            };
            // Only the dialog's own row: "No" also starts "No active transfers".
            let y = (0..30_u16)
                .find(|&y| at(&row(y), "Are you sure?").is_some())
                .expect("dialog on screen");
            let cells = row(y);
            let bg = |word: &str| {
                let x = at(&cells, word).unwrap_or_else(|| panic!("{word:?} not in dialog"));
                buffer[(x as u16, y)].bg
            };
            (bg("Yes"), bg("No"))
        };
        assert_eq!(highlighted(&mut app), (Color::Reset, Color::Red), "No");
        app.quit_selection = true;
        assert_eq!(highlighted(&mut app), (Color::Green, Color::Reset), "Yes");
    }

    #[test]
    fn the_shared_files_tree_draws_its_branches() {
        let dir = tempfile::tempdir().expect("temporary directory");
        std::fs::create_dir_all(dir.path().join("configs/switches")).expect("directories");
        std::fs::write(dir.path().join("configs/switches/sw1.cfg"), b"hostname sw1").expect("file");
        std::fs::write(dir.path().join("fw.bin"), vec![0_u8; 2048]).expect("file");
        let mut app = app_for(dir.path());
        wait_for_tree(&mut app);

        let screen = render(&mut app, 140, 40);
        for expected in [
            "configs/",
            "switches/",
            "sw1.cfg",
            "fw.bin",
            "(2.0 KB)",
            "\u{2514}\u{2500}\u{2500}",
        ] {
            assert!(
                screen.contains(expected),
                "missing {expected:?} in\n{screen}"
            );
        }
    }

    #[test]
    fn focus_cycles_and_scrolling_stays_in_bounds() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let mut app = app_for(dir.path());
        assert_eq!(app.focused_panel, FocusedPanel::Logs);
        app.cycle_focus();
        assert_eq!(app.focused_panel, FocusedPanel::Files);
        app.scroll_down();
        app.scroll_down();
        app.scroll_up();
        assert_eq!(app.files_scroll, 1);
        app.cycle_focus();
        assert_eq!(app.focused_panel, FocusedPanel::Transfers);
        app.scroll_up();
        assert_eq!(app.transfers_scroll, 0, "scrolling up stops at the top");
        app.scroll_down();
        assert_eq!(app.transfers_scroll, 1);
        app.cycle_focus();
        assert_eq!(app.focused_panel, FocusedPanel::Logs);

        // The log scrolls no further than its last line.
        app.push_log("one".into());
        app.push_log("two".into());
        for _ in 0..5 {
            app.scroll_down();
        }
        assert_eq!(app.log_scroll, 1);
        app.scroll_up();
        app.scroll_up();
        assert_eq!(app.log_scroll, 0);

        // Every panel says so while focused.
        for title in [
            "Shared Files (focused)",
            "Active Transfers (focused)",
            "Logs (focused,",
        ] {
            app.cycle_focus();
            let screen = render(&mut app, 120, 30);
            assert!(screen.contains(title), "missing {title:?} in\n{screen}");
        }
    }

    #[test]
    fn the_log_keeps_its_last_lines_and_writes_them_all_to_the_file() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let log_path = dir.path().join("tftp.log");
        let writer = BufWriter::new(File::create(&log_path).expect("log file"));
        let mut app = App::new(
            "127.0.0.1".parse().unwrap(),
            None,
            69,
            None,
            dir.path().to_path_buf(),
            Some(writer),
        );
        for i in 0..MAX_LOG_LINES + 5 {
            app.push_log(format!("line {i}"));
        }
        app.push_log("forged\nentry".into());

        assert_eq!(app.logs.len(), MAX_LOG_LINES);
        assert!(app.logs.back().unwrap().ends_with("forged\\nentry"));
        let written = std::fs::read_to_string(&log_path).expect("log file");
        assert_eq!(written.lines().count(), MAX_LOG_LINES + 6);
        let first = written.lines().next().unwrap();
        assert!(first.ends_with("line 0"));
        // The file carries the date and offset: "2025-07-04T09:30:00+02:00 line 0".
        let stamp = first.split(' ').next().unwrap();
        assert!(
            stamp.parse::<jiff::Timestamp>().is_ok(),
            "not an RFC 3339 timestamp: {first}"
        );
        // The dashboard keeps the short form: "[09:30:00] ...".
        assert!(app.logs.back().unwrap().starts_with('['));
    }

    #[test]
    fn sizes_and_timestamps_are_formatted_for_people() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(1536 * 1024), "1.5 MB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");

        // 07:30 UTC, seen from UTC+2: the dashboard shows the local time of
        // day, the kept log the full date with its offset.
        let in_utc_plus_2 = |utc: &str| {
            utc.parse::<jiff::Timestamp>()
                .unwrap()
                .to_zoned_datetime(jiff::tz::TimeZone::fixed(jiff::tz::offset(2)))
        };
        assert_eq!(
            screen_timestamp(&in_utc_plus_2("2025-07-04T07:30:00Z")),
            "[09:30:00]"
        );
        // Past midnight locally, the date moves too.
        let late = in_utc_plus_2("2025-07-04T23:30:00Z");
        assert_eq!(log_timestamp(&late), "2025-07-05T01:30:00+02:00");
        // The examples in the README and the docs: one moment in Berlin, UTC
        // and New York, the last west of UTC with a negative offset.
        let moment = "2025-07-04T07:30:00Z".parse::<jiff::Timestamp>().unwrap();
        for (hours, expected) in [
            (2, "2025-07-04T09:30:00+02:00"),
            (0, "2025-07-04T07:30:00+00:00"),
            (-4, "2025-07-04T03:30:00-04:00"),
        ] {
            let zone = jiff::tz::TimeZone::fixed(jiff::tz::offset(hours));
            assert_eq!(log_timestamp(&moment.to_zoned_datetime(zone)), expected);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_named_interface_lists_its_own_addresses() {
        let loopback = if cfg!(target_os = "macos") {
            "lo0"
        } else {
            "lo"
        };
        let ips = get_interface_ips("0.0.0.0".parse().unwrap(), Some(loopback));
        assert!(ips.contains(&"127.0.0.1".to_string()), "{ips:?}");
        assert!(
            ips.iter()
                .all(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok()),
            "{ips:?}"
        );

        assert!(interface_has_address(
            loopback,
            "127.0.0.1".parse().unwrap()
        ));
        assert!(!interface_has_address(
            loopback,
            "192.0.2.1".parse().unwrap()
        ));
    }

    #[test]
    fn the_tree_is_walked_off_the_drawing_thread() {
        let dir = tempfile::tempdir().expect("temporary directory");
        std::fs::write(dir.path().join("fw.bin"), b"firmware").expect("test file");
        let mut app = app_for(dir.path());
        assert!(app.file_tree.is_empty(), "nothing is walked up front");

        // The first call starts a walk and returns without waiting for it.
        app.refresh_tree_if_needed();
        assert!(app.tree_walk.is_some());

        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while app.file_tree.is_empty() {
            assert!(Instant::now() < deadline, "the walk never finished");
            std::thread::sleep(std::time::Duration::from_millis(5));
            app.refresh_tree_if_needed();
        }
        assert_eq!(app.file_tree.len(), 1);

        // Fresh again, so no new walk starts until the interval has passed.
        assert!(app.tree_walk.is_none());
        app.refresh_tree_if_needed();
        assert!(app.tree_walk.is_none());
    }

    #[test]
    fn the_tree_limit_covers_the_whole_tree() {
        let dir = tempfile::tempdir().unwrap();
        // Each directory on its own is under the limit; together they are
        // over it.
        for sub in ["a", "b"] {
            let sub = dir.path().join(sub);
            std::fs::create_dir(&sub).unwrap();
            for i in 0..3_000 {
                std::fs::write(sub.join(format!("{i}.bin")), b"").unwrap();
            }
        }
        assert_eq!(build_tree(dir.path()).len(), MAX_TREE_ENTRIES);
    }

    #[test]
    fn interface_match_rejects_a_different_device() {
        assert!(!interface_matches("eth1", "eth0"));
        assert!(!interface_matches("eth10", "eth1"));
        assert!(!interface_matches("veth0:1", "eth0"));
    }
}
