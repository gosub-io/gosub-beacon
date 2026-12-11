//! The processes this browser runs, as a tree: the Processes tab.
//!
//! Read from `/proc` rather than asked of the engine, because the engine knows its renderers
//! but not everything else under the broker -- the fork server, decoders, a storage service
//! -- and `/proc` knows all of them. The engine fills in what `/proc` cannot say: which site
//! a renderer serves and how many tabs share it. Every engine child names itself in its
//! command line (`gosub: network process`), which is what the rows are labelled from.
//!
//! Linux only. Elsewhere the engine runs in this one process, and the tree is that.

/// What the engine says about one running renderer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RendererInfo {
    pub pid: u32,
    /// Scheme plus registrable domain: `https://example.com`.
    pub site: String,
    pub tabs: usize,
}

/// One row of the tree.
#[derive(Clone, Debug, PartialEq)]
pub struct Process {
    pub pid: u32,
    /// How far below this browser's own process: 0 for it, 1 for its children.
    pub depth: usize,
    pub name: String,
    /// What it is for, where that is known: a renderer's site and tabs.
    pub detail: String,
    pub rss_kb: Option<u64>,
    pub uptime_s: Option<u64>,
    /// CPU use over the last window of at least a second, in percent of one core, as `top`
    /// counts it: a process busy on two cores reads 200. `None` until the window it was first
    /// read in closes, and again after the panel was hidden for more than three seconds.
    pub cpu_percent: Option<f64>,
}

/// One process as `/proc` lists it, before the tree is put together.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    pid: u32,
    ppid: u32,
    name: String,
    rss_kb: Option<u64>,
    /// Seconds since boot at which it started.
    started_s: Option<u64>,
    cpu_percent: Option<f64>,
}

/// What `/proc/<pid>/stat` says about one process, in clock ticks.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stat {
    ppid: u32,
    /// Since boot. With the pid, it tells a process from a later one that got its pid.
    started: u64,
    /// User plus system time, all threads.
    cpu: u64,
}

/// Fields 4, 14, 15 and 22 of `/proc/<pid>/stat`.
///
/// The command name in field 2 is in parentheses and may itself hold spaces and
/// parentheses, so the fields are counted from the last `)`.
#[cfg(target_os = "linux")]
fn parse_stat(stat: &str) -> Option<Stat> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let field = |n: usize| -> Option<u64> { fields.get(n - 3)?.parse().ok() };
    // `rest` starts at field 3 (state).
    Some(Stat {
        ppid: field(4)?.try_into().ok()?,
        started: field(22)?,
        cpu: field(14)?.checked_add(field(15)?)?,
    })
}

/// Each process's CPU ticks, by (pid, start).
#[cfg(target_os = "linux")]
type Ticks = std::collections::HashMap<(u32, u64), u64>;

/// Where a window starts: when, and each process's ticks then.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Baseline {
    at: std::time::Instant,
    /// `at` on the clock `/proc` gives start times on: ticks since boot.
    boot_ticks: Option<u64>,
    ticks: Ticks,
}

/// CPU use per process, from the ticks `/proc` counts. Kept between refreshes of the panel,
/// because a figure is a difference between two readings.
#[derive(Debug, Default)]
pub struct CpuMeter {
    #[cfg(target_os = "linux")]
    baseline: Option<Baseline>,
    /// The figures of the last full window.
    #[cfg(target_os = "linux")]
    last: std::collections::HashMap<(u32, u64), f64>,
    /// Those figures added up. Kept apart from the rows: a process that started since has a
    /// row but no figure yet, and the total stands between windows just as the figures do.
    #[cfg(target_os = "linux")]
    last_total: Option<f64>,
}

#[cfg(not(target_os = "linux"))]
impl CpuMeter {
    pub fn total(&self) -> Option<f64> {
        None
    }
}

#[cfg(target_os = "linux")]
impl CpuMeter {
    /// The shortest window a figure is taken over. The panel refreshes four times a second,
    /// and a quarter second holds 25 ticks at the usual 100 per second: the figure would move
    /// in steps of 4 %.
    const WINDOW: std::time::Duration = std::time::Duration::from_secs(1);
    /// The longest. The panel is only read while it shows; a window that spans the time it
    /// was hidden would show an average over minutes as the last second. A shorter hide only
    /// makes the next window longer, up to this.
    const STALE: std::time::Duration = std::time::Duration::from_secs(3);

    /// Takes the readings `(pid, start, ticks)` made at `now`, which is `boot_ticks` after
    /// boot; `boot_ticks` is taken before the readings are. A window closes once it is
    /// [`Self::WINDOW`] long; until then the figures of the last one stand.
    fn update(&mut self, readings: &[(u32, u64, u64)], now: std::time::Instant, boot_ticks: Option<u64>, ticks_per_second: u64) {
        let next = || Baseline {
            at: now,
            boot_ticks,
            ticks: readings.iter().map(|&(pid, started, ticks)| ((pid, started), ticks)).collect(),
        };
        let Some(before) = &self.baseline else {
            self.baseline = Some(next());
            return;
        };
        let elapsed = now.saturating_duration_since(before.at);
        if elapsed < Self::WINDOW {
            return;
        }
        if elapsed > Self::STALE {
            self.last.clear();
            self.last_total = None;
            self.baseline = Some(next());
            return;
        }
        let ticks_per_core = ticks_per_second.max(1) as f64 * elapsed.as_secs_f64();
        self.last = readings
            .iter()
            .filter_map(|&(pid, started, ticks)| {
                let then = match before.ticks.get(&(pid, started)) {
                    Some(then) => *then,
                    // Started inside the window, so every tick it has was spent in it. One
                    // that started before and is missing from the baseline was not ours then
                    // (a process can be reparented): its ticks are not this window's.
                    None if before.boot_ticks.is_some_and(|at| started >= at) => 0,
                    None => return None,
                };
                Some(((pid, started), ticks.saturating_sub(then) as f64 * 100.0 / ticks_per_core))
            })
            .collect();
        // No figure at all (nothing read) is no total, rather than 0.
        self.last_total = (!self.last.is_empty()).then(|| self.last.values().sum());
        self.baseline = Some(next());
    }

    fn percent(&self, pid: u32, started: u64) -> Option<f64> {
        self.last.get(&(pid, started)).copied()
    }

    /// The CPU use of every process over the last full window, in percent of one core. `None`
    /// before the first window closes and after the panel was hidden for more than three
    /// seconds.
    pub fn total(&self) -> Option<f64> {
        self.last_total
    }
}

/// A row's label: the title an engine child gave itself, or the program name.
#[cfg(target_os = "linux")]
fn name_from(cmdline: &[u8], comm: &str) -> String {
    let first = cmdline.split(|b| *b == 0).next().unwrap_or_default();
    let first = String::from_utf8_lossy(first);
    if let Some(title) = first.strip_prefix("gosub: ") {
        return title.to_string();
    }
    match first.rsplit('/').next().filter(|name| !name.is_empty()) {
        Some(program) => program.to_string(),
        None => comm.trim().to_string(),
    }
}

/// `entries` as a tree under `root`, depth first, children in pid order.
#[cfg(target_os = "linux")]
fn order(entries: &[Entry], root: u32) -> Vec<(usize, &Entry)> {
    fn walk<'a>(entries: &'a [Entry], pid: u32, depth: usize, out: &mut Vec<(usize, &'a Entry)>) {
        let Some(entry) = entries.iter().find(|e| e.pid == pid) else {
            return;
        };
        out.push((depth, entry));
        let mut children: Vec<u32> = entries.iter().filter(|e| e.ppid == pid && e.pid != pid).map(|e| e.pid).collect();
        children.sort_unstable();
        for child in children {
            walk(entries, child, depth + 1, out);
        }
    }
    let mut out = Vec::new();
    walk(entries, root, 0, &mut out);
    out
}

#[cfg(target_os = "linux")]
fn tree_from(entries: &[Entry], root: u32, renderers: &[RendererInfo], tier: Option<&str>, now_s: Option<u64>) -> Vec<Process> {
    order(entries, root)
        .into_iter()
        .map(|(depth, entry)| {
            let detail = match renderers.iter().find(|r| r.pid == entry.pid) {
                Some(r) => {
                    let tabs = if r.tabs == 1 {
                        "1 tab".to_string()
                    } else {
                        format!("{} tabs", r.tabs)
                    };
                    match tier {
                        Some(tier) => format!("{} · {tabs} · {tier}", r.site),
                        None => format!("{} · {tabs}", r.site),
                    }
                }
                None if depth == 0 => "this browser".to_string(),
                None => String::new(),
            };
            Process {
                pid: entry.pid,
                depth,
                name: if depth == 0 { "Beacon".to_string() } else { entry.name.clone() },
                detail,
                rss_kb: entry.rss_kb,
                uptime_s: now_s.zip(entry.started_s).map(|(now, started)| now.saturating_sub(started)),
                cpu_percent: entry.cpu_percent,
            }
        })
        .collect()
}

/// This browser's process and everything under it.
///
/// `tier` is the renderers' confinement, as [`tier_label`] words it. `cpu` is kept by the
/// caller from one call to the next.
#[cfg(target_os = "linux")]
pub fn tree(renderers: &[RendererInfo], tier: Option<&str>, cpu: &mut CpuMeter) -> Vec<Process> {
    // What `/proc` counts start times in: the kernel's USER_HZ, as `sysconf(_SC_CLK_TCK)`
    // reports it.
    let ticks_per_second = rustix::param::clock_ticks_per_second().max(1);

    let read = |pid: u32, file: &str| std::fs::read(format!("/proc/{pid}/{file}")).ok();

    // Before the readings: a process that starts after this is missing from them.
    let uptime_s: Option<f64> = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|uptime| uptime.split_whitespace().next().and_then(|s| s.parse().ok()));

    // Every process's parent first, which is one small read each; the rest is read only for
    // the ones that turn out to be ours. The panel refreshes four times a second.
    let mut parents: Vec<(u32, Stat)> = Vec::new();
    for dir in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = dir.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        // Gone between the listing and the read: a process that exited is not a row.
        let Some(stat) = read(pid, "stat") else { continue };
        if let Some(stat) = parse_stat(&String::from_utf8_lossy(&stat)) {
            parents.push((pid, stat));
        }
    }
    let root = std::process::id();
    let mut ours = vec![root];
    let mut index = 0;
    while index < ours.len() {
        let parent = ours[index];
        ours.extend(
            parents
                .iter()
                .filter(|(pid, stat)| stat.ppid == parent && *pid != parent)
                .map(|(pid, _)| *pid),
        );
        index += 1;
    }

    parents.retain(|(pid, _)| ours.contains(pid));
    let readings: Vec<(u32, u64, u64)> = parents.iter().map(|(pid, stat)| (*pid, stat.started, stat.cpu)).collect();
    let boot_ticks = uptime_s.map(|s| (s * ticks_per_second as f64) as u64);
    cpu.update(&readings, std::time::Instant::now(), boot_ticks, ticks_per_second);

    let entries: Vec<Entry> = parents
        .iter()
        .map(|&(pid, stat)| {
            let comm = read(pid, "comm")
                .map(|c| String::from_utf8_lossy(&c).to_string())
                .unwrap_or_default();
            let rss_kb = read(pid, "status").and_then(|status| {
                String::from_utf8_lossy(&status)
                    .lines()
                    .find(|line| line.starts_with("VmRSS:"))
                    .and_then(|line| line.split_whitespace().nth(1))
                    .and_then(|kb| kb.parse().ok())
            });
            Entry {
                pid,
                ppid: stat.ppid,
                name: name_from(&read(pid, "cmdline").unwrap_or_default(), &comm),
                rss_kb,
                started_s: Some(stat.started / ticks_per_second),
                cpu_percent: cpu.percent(pid, stat.started),
            }
        })
        .collect();
    tree_from(&entries, root, renderers, tier, uptime_s.map(|s| s as u64))
}

#[cfg(not(target_os = "linux"))]
pub fn tree(_renderers: &[RendererInfo], _tier: Option<&str>, _cpu: &mut CpuMeter) -> Vec<Process> {
    vec![Process {
        pid: std::process::id(),
        depth: 0,
        name: "Beacon".to_string(),
        detail: "this browser".to_string(),
        rss_kb: None,
        uptime_s: None,
        cpu_percent: None,
    }]
}

/// How confined the renderers are, in a few words.
#[cfg(target_os = "linux")]
pub fn tier_label(tier: &gosub_engine::fork_server::protocol::ConfinementTier) -> String {
    use gosub_engine::fork_server::protocol::ConfinementTier;
    match tier {
        ConfinementTier::Full => "fully sandboxed".to_string(),
        ConfinementTier::FontPathsReadable => "sandboxed, fonts readable".to_string(),
        ConfinementTier::Unsupported(reason) => format!("not sandboxed: {reason}"),
    }
}

/// Seconds as `3h 12m`, `4m 05s` or `12s`.
pub fn format_uptime(seconds: u64) -> String {
    match seconds {
        s if s >= 3600 => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
        s if s >= 60 => format!("{}m {:02}s", s / 60, s % 60),
        s => format!("{s}s"),
    }
}

/// A CPU figure as `12 %`. At 100 ticks a second over about a second, one tick is about one
/// percent: a decimal would be noise.
pub fn format_cpu(percent: f64) -> String {
    format!("{percent:.0} %")
}

// What is tested here is reading `/proc`.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn entry(pid: u32, ppid: u32, name: &str) -> Entry {
        Entry {
            pid,
            ppid,
            name: name.to_string(),
            rss_kb: Some(1000),
            started_s: Some(10),
            cpu_percent: None,
        }
    }

    #[test]
    fn stat_fields_are_counted_from_the_last_parenthesis() {
        // A command name with a space and a parenthesis of its own.
        let stat = "4242 (Web (Content) x) S 17 4242 4242 0 -1 4194304 1 0 0 0 120 30 0 0 20 0 1 0 98765 1 2";
        assert_eq!(
            parse_stat(stat),
            Some(Stat {
                ppid: 17,
                started: 98765,
                cpu: 150
            })
        );
        assert_eq!(parse_stat("garbage"), None);
    }

    /// The meter's view `ms` after `start`, on a clock that read 800 ticks (100 a second) at
    /// `start`.
    fn take(meter: &mut CpuMeter, start: std::time::Instant, ms: u64, readings: &[(u32, u64, u64)]) {
        meter.update(readings, start + std::time::Duration::from_millis(ms), Some(800 + ms / 10), 100);
    }

    #[test]
    fn cpu_is_the_tick_difference_over_a_second_in_percent_of_one_core() {
        let start = std::time::Instant::now();
        let mut meter = CpuMeter::default();
        take(&mut meter, start, 0, &[(10, 5, 1000), (11, 5, 0)]);
        // No window has closed yet: no figure, rather than a made-up 0.
        assert_eq!(meter.percent(10, 5), None);

        take(&mut meter, start, 2000, &[(10, 5, 1050), (11, 5, 400)]);
        assert_eq!(meter.percent(10, 5), Some(25.0));
        // Busy on two cores.
        assert_eq!(meter.percent(11, 5), Some(200.0));
    }

    #[test]
    fn a_figure_stands_until_the_next_window_closes() {
        let start = std::time::Instant::now();
        let mut meter = CpuMeter::default();
        take(&mut meter, start, 0, &[(10, 5, 0)]);
        take(&mut meter, start, 1000, &[(10, 5, 100)]);
        assert_eq!(meter.percent(10, 5), Some(100.0));

        // A quarter second later, the next panel refresh: too short a window to count.
        take(&mut meter, start, 1250, &[(10, 5, 100)]);
        assert_eq!(meter.percent(10, 5), Some(100.0));

        take(&mut meter, start, 2000, &[(10, 5, 100)]);
        assert_eq!(meter.percent(10, 5), Some(0.0));
    }

    #[test]
    fn a_window_over_the_time_the_panel_was_hidden_gives_no_figure() {
        let start = std::time::Instant::now();
        let mut meter = CpuMeter::default();
        take(&mut meter, start, 0, &[(10, 5, 0)]);
        take(&mut meter, start, 1000, &[(10, 5, 100)]);
        assert_eq!(meter.percent(10, 5), Some(100.0));

        // Hidden for a minute, busy all along, then idle once shown again.
        take(&mut meter, start, 61_000, &[(10, 5, 6100)]);
        assert_eq!(meter.percent(10, 5), None);
        take(&mut meter, start, 62_000, &[(10, 5, 6100)]);
        assert_eq!(meter.percent(10, 5), Some(0.0));
    }

    #[test]
    fn a_process_started_inside_the_window_counts_from_zero() {
        let start = std::time::Instant::now();
        let mut meter = CpuMeter::default();
        take(&mut meter, start, 0, &[(10, 5, 0)]);
        // An image decoder that started half a second in and used 30 ticks.
        take(&mut meter, start, 1000, &[(10, 5, 10), (20, 850, 30)]);
        assert_eq!(meter.percent(20, 850), Some(30.0));
        // So every row has a figure after the first window.
        assert_eq!(meter.percent(10, 5), Some(10.0));
    }

    #[test]
    fn a_process_that_started_before_the_window_but_was_not_in_it_gets_no_figure() {
        let start = std::time::Instant::now();
        let mut meter = CpuMeter::default();
        take(&mut meter, start, 0, &[(10, 5, 0)]);
        // Reparented into the tree: its 5000 ticks were mostly spent before the window.
        take(&mut meter, start, 1000, &[(10, 5, 0), (30, 500, 5000)]);
        assert_eq!(meter.percent(30, 500), None);
        take(&mut meter, start, 2000, &[(10, 5, 0), (30, 500, 5040)]);
        assert_eq!(meter.percent(30, 500), Some(40.0));
    }

    #[test]
    fn a_process_seen_once_and_gone_leaves_nothing_behind() {
        let start = std::time::Instant::now();
        let mut meter = CpuMeter::default();
        take(&mut meter, start, 0, &[(10, 5, 0)]);
        take(&mut meter, start, 1000, &[(10, 5, 0), (20, 850, 30)]);
        take(&mut meter, start, 2000, &[(10, 5, 0)]);
        assert_eq!(meter.percent(20, 850), None);
    }

    #[test]
    fn a_reused_pid_is_not_counted_against_the_process_before_it() {
        let start = std::time::Instant::now();
        let mut meter = CpuMeter::default();
        take(&mut meter, start, 0, &[(10, 5, 5000), (12, 5, 0)]);
        // Pid 10 exited and a new process got it; pid 12 exited.
        take(&mut meter, start, 1000, &[(10, 900, 20)]);
        // Its own 20 ticks, not 20 less 5000.
        assert_eq!(meter.percent(10, 900), Some(20.0));
        assert_eq!(meter.percent(10, 5), None);
        assert_eq!(meter.percent(12, 5), None);

        take(&mut meter, start, 2000, &[(10, 900, 70)]);
        assert_eq!(meter.percent(10, 900), Some(50.0));
    }

    #[test]
    fn the_cpu_total_is_the_last_window_and_stands_while_processes_start() {
        let start = std::time::Instant::now();
        let mut meter = CpuMeter::default();
        take(&mut meter, start, 0, &[(10, 5, 0), (11, 5, 0)]);
        assert_eq!(meter.total(), None);
        take(&mut meter, start, 1000, &[(10, 5, 40), (11, 5, 25)]);
        assert_eq!(meter.total(), Some(65.0));

        // A decoder starts on the next refresh: it has a row but no figure yet.
        take(&mut meter, start, 1250, &[(10, 5, 50), (11, 5, 25), (20, 920, 5)]);
        assert_eq!(meter.percent(20, 920), None);
        assert_eq!(meter.total(), Some(65.0));

        take(&mut meter, start, 2000, &[(10, 5, 60), (11, 5, 25), (20, 920, 30)]);
        assert_eq!(meter.total(), Some(50.0));

        // A window with nothing read in it: no total, rather than 0.
        let mut empty = CpuMeter::default();
        take(&mut empty, start, 0, &[]);
        take(&mut empty, start, 1000, &[]);
        assert_eq!(empty.total(), None);

        // Hidden: no total, as no figure.
        take(&mut meter, start, 60_000, &[(10, 5, 60), (11, 5, 25)]);
        assert_eq!(meter.total(), None);
    }

    #[test]
    fn cpu_figures_read_short() {
        assert_eq!(format_cpu(0.0), "0 %");
        assert_eq!(format_cpu(12.345), "12 %");
        assert_eq!(format_cpu(200.0), "200 %");
    }

    #[test]
    fn an_engine_child_is_named_by_its_title() {
        assert_eq!(name_from(b"gosub: network process\0\0", "gosub-net"), "network process");
        assert_eq!(name_from(b"/usr/bin/beacon\0--isolated\0", "beacon"), "beacon");
        assert_eq!(name_from(b"", "kworker\n"), "kworker");
    }

    #[test]
    fn the_tree_is_depth_first_and_skips_strangers() {
        let busy = Entry {
            cpu_percent: Some(12.5),
            ..entry(200, 103, "renderer-abc123")
        };
        let entries = [
            entry(1, 0, "init"),
            entry(100, 1, "beacon"),
            entry(103, 100, "renderer fork server"),
            entry(101, 100, "network process"),
            busy,
            entry(300, 1, "someone else"),
        ];
        let renderers = [RendererInfo {
            pid: 200,
            site: "https://a.test".to_string(),
            tabs: 2,
        }];
        let tree = tree_from(&entries, 100, &renderers, Some("fully sandboxed"), Some(70));
        let rows: Vec<_> = tree.iter().map(|p| (p.depth, p.name.as_str(), p.detail.as_str())).collect();
        assert_eq!(
            rows,
            [
                (0, "Beacon", "this browser"),
                (1, "network process", ""),
                (1, "renderer fork server", ""),
                (2, "renderer-abc123", "https://a.test · 2 tabs · fully sandboxed"),
            ]
        );
        assert_eq!(tree[0].uptime_s, Some(60));
        assert_eq!(tree[3].cpu_percent, Some(12.5));
    }

    #[test]
    fn uptimes_read_short() {
        assert_eq!(format_uptime(12), "12s");
        assert_eq!(format_uptime(245), "4m 05s");
        assert_eq!(format_uptime(3600 * 3 + 720), "3h 12m");
    }

    #[test]
    fn the_live_tree_starts_at_this_process() {
        let mut cpu = CpuMeter::default();
        let tree = tree(&[], None, &mut cpu);
        assert_eq!(tree.first().map(|p| p.pid), Some(std::process::id()));
        assert!(tree[0].rss_kb.is_some());
        assert_eq!(tree[0].cpu_percent, None);
    }

    #[test]
    fn the_live_tree_gives_this_process_a_cpu_figure_after_a_second() {
        let mut cpu = CpuMeter::default();
        tree(&[], None, &mut cpu);
        // Busy, so the figure has ticks to count.
        let start = std::time::Instant::now();
        while start.elapsed() < CpuMeter::WINDOW {
            std::hint::black_box((0..1000u64).sum::<u64>());
        }
        let tree = tree(&[], None, &mut cpu);
        assert!(tree[0].cpu_percent.is_some_and(|percent| percent > 0.0));
    }
}
