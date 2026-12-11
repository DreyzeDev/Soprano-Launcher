//! `soprano bench-report`: one way to read the numbers a run's log already
//! holds, so two runs are compared by the same arithmetic.
//!
//! The runtime logs, at info level, a line of the times between the title's
//! presents every few seconds (`host.rs`, `Meter::intervals_line`), the
//! pipeline worker counts, how long the title was held for pipelines, the
//! warm manifest's size, compile-guard events and device removals. This
//! command reads those lines from a log file and prints a summary.
//!
//! What it cannot do, and says so in its output: the runtime logs the
//! percentiles of each window, not the frames, so percentiles of several
//! windows cannot be merged exactly. The report shows the frame-weighted
//! mean of the windows' medians and the worst window's 99th percentile and
//! longest frame, not an overall 1% low. For that, use the F9 panel
//! (`SOPRANO_PERF_OVERLAY`) or capture frame times with an external tool.
//! The intervals are the title's own presents: frames a frame generator
//! adds are not among them.

use std::fmt;

use anyhow::{Context, Result, bail};

/// What kind of measurement the log is of. Required, so that a number is
/// never shown without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Kind {
    /// A constructed workload, not the title.
    Synthetic,
    /// The runtime on its own (translation, pipelines), without the title playing.
    RuntimeOnly,
    /// The title played on the real runtime.
    Game,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Synthetic => "synthetic",
            Kind::RuntimeOnly => "runtime-only",
            Kind::Game => "real game",
        }
    }
}

/// One `times between presents` line: all in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    pub frames: u64,
    pub shortest: f64,
    pub median: f64,
    pub p95: f64,
    pub p99: f64,
    pub longest: f64,
    pub step_median: f64,
    pub step_p95: f64,
    pub step_largest: f64,
}

#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub windows: Vec<Window>,
    pub workers: Option<(u64, u64)>,
    pub render_phases_ms: Option<u64>,
    pub render_phases_queued: Option<u64>,
    pub hold_released_made: Option<u64>,
    pub manifest_entries: Option<u64>,
    pub runaways: usize,
    pub quarantined: usize,
    pub device_removals: usize,
    /// Wall-clock times (ms since the epoch) from the log's own timestamps:
    /// the first line, the warm manifest's load, the hold's release and the
    /// first present window. A log without timestamps has none.
    /// Per report window (5 s): ms per frame the submitting thread waited for the card in settles.
    pub settle_waits_ms: Vec<f64>,
    /// The last `host pipelines: all made` line: totals since the start.
    pub drained: Option<Drained>,
    pub started_ms: Option<i64>,
    pub manifest_loaded_ms: Option<i64>,
    pub hold_released_ms: Option<i64>,
    pub first_present_ms: Option<i64>,
}

/// What the runtime says when its pipeline workers run out of work (`pipeline/make.rs` `say_drained`): counts and
/// seconds summed over the workers since the start, so more than the wall time when workers ran together.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Drained {
    pub made: u64,
    pub loaded: u64,
    pub manifest_skipped: u64,
    pub translating_s: u64,
    pub waiting_for_translations_s: u64,
    pub workers_making_s: u64,
    pub workers_waiting_s: u64,
}

fn drained(line: &str) -> Option<Drained> {
    line.contains("host pipelines: all made").then_some(())?;
    Some(Drained {
        made: field(line, "made")?,
        loaded: field(line, "loaded")?,
        manifest_skipped: field(line, "manifest_skipped")?,
        translating_s: field(line, "translating_s")?,
        waiting_for_translations_s: field(line, "waiting_for_translations_s")?,
        workers_making_s: field(line, "workers_making_s")?,
        workers_waiting_s: field(line, "workers_waiting_s")?,
    })
}

/// Milliseconds since the epoch of the `YYYY-MM-DDTHH:MM:SS[.fraction]Z`
/// timestamp that begins a `tracing` line, if it has one.
pub fn timestamp_ms(line: &str) -> Option<i64> {
    let token = line.split_whitespace().next()?.strip_suffix('Z')?;
    let (date, time) = token.split_once('T')?;
    let mut d = date.split('-').map(str::parse::<i64>);
    let (year, month, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
    let mut t = clock.split(':').map(str::parse::<i64>);
    let (h, m, sec) = (t.next()?.ok()?, t.next()?.ok()?, t.next()?.ok()?);
    if t.next().is_some() || !(0..24).contains(&h) || !(0..60).contains(&m) || !(0..61).contains(&sec) {
        return None;
    }
    let millis: i64 = format!("{fraction:0<3}")[..3].parse().ok()?;
    // Days from 1970-01-01 (Howard Hinnant's civil-date algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + h) * 60 + m) * 60_000 + sec * 1000 + millis)
}

/// Drops ANSI colour escapes, which the log's writer adds on a terminal.
pub fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The unsigned number after `key=` in a `tracing` line.
fn field(line: &str, key: &str) -> Option<u64> {
    let at = line.find(&format!("{key}="))? + key.len() + 1;
    let digits: String = line[at..].chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The ms per frame the submitting thread waited for the card, from the runtime's `settles:` line
/// (`soprano_gpu::settles_message`). Not-finite figures (a report over no frames) are refused.
fn settle_wait(line: &str) -> Option<f64> {
    let rest = line.split_once("settles: per frame the submitting thread waited ")?.1;
    let ms: f64 = rest.split_whitespace().next()?.parse().ok()?;
    ms.is_finite().then_some(ms)
}

fn window(line: &str) -> Option<Window> {
    let rest = line.split_once("times between presents over ")?.1;
    let (frames, rest) = rest.split_once(" frames")?;
    let frames: u64 = frames.trim().parse().ok()?;
    let numbers: Vec<f64> = rest
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .filter_map(|t| t.parse::<f64>().ok())
        .collect();
    let [shortest, median, p95, p99, longest, step_median, step_p95, step_largest] = numbers[..] else {
        return None;
    };
    Some(Window { frames, shortest, median, p95, p99, longest, step_median, step_p95, step_largest })
}

pub fn summarize(text: &str) -> Summary {
    let mut s = Summary::default();
    for raw in text.lines() {
        let line = strip_ansi(raw);
        let at = timestamp_ms(&line);
        if s.started_ms.is_none() {
            s.started_ms = at;
        }
        if let Some(w) = window(&line) {
            s.windows.push(w);
            s.first_present_ms = s.first_present_ms.or(at);
        } else if let Some(d) = drained(&line) {
            s.drained = Some(d);
        } else if let Some(ms) = settle_wait(&line) {
            s.settle_waits_ms.push(ms);
        } else if line.contains("host pipeline workers: started") {
            s.workers = field(&line, "workers").zip(field(&line, "while_held"));
        } else if line.contains("the title's render phases are built") {
            s.render_phases_ms = field(&line, "ms");
            s.render_phases_queued = field(&line, "queued_at_its_start");
        } else if line.contains("every queued one is made") {
            s.hold_released_made = field(&line, "made");
            s.hold_released_ms = at;
        } else if line.contains("pipeline warm manifest: loaded") {
            s.manifest_entries = field(&line, "entries");
            s.manifest_loaded_ms = at;
        } else if line.contains("pipeline creation is running away") {
            s.runaways += 1;
        } else if line.contains("shader replacement quarantined: the next run") {
            s.quarantined += 1;
        } else if line.contains("device removed") || line.contains("device removal") {
            s.device_removals += 1;
        }
    }
    s
}

impl Summary {
    pub fn frames(&self) -> u64 {
        self.windows.iter().map(|w| w.frames).sum()
    }

    /// The frame-weighted mean of the windows' median present interval, ms.
    pub fn typical_interval_ms(&self) -> Option<f64> {
        let frames = self.frames();
        (frames > 0).then(|| self.windows.iter().map(|w| w.median * w.frames as f64).sum::<f64>() / frames as f64)
    }

    /// Mean and largest of the report windows' per-frame settle waits, ms. A window is five
    /// seconds, so the mean is of windows, not weighted by frames.
    pub fn settle_wait_ms(&self) -> Option<(f64, f64)> {
        let w = &self.settle_waits_ms;
        (!w.is_empty()).then(|| (w.iter().sum::<f64>() / w.len() as f64, w.iter().copied().fold(0.0, f64::max)))
    }

    pub fn worst_p99_ms(&self) -> Option<f64> {
        self.windows.iter().map(|w| w.p99).max_by(f64::total_cmp)
    }

    pub fn longest_ms(&self) -> Option<f64> {
        self.windows.iter().map(|w| w.longest).max_by(f64::total_cmp)
    }

    /// Windows whose 99th percentile is over twice their median: this
    /// report's own rough measure of a stutter, not a runtime metric.
    pub fn uneven_windows(&self) -> usize {
        self.windows.iter().filter(|w| w.p99 > 2.0 * w.median).count()
    }
}

pub struct Report<'a> {
    pub kind: Kind,
    pub summary: &'a Summary,
}

impl fmt::Display for Report<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.summary;
        writeln!(f, "measurement kind: {}", self.kind.label())?;
        match s.typical_interval_ms() {
            Some(ms) => {
                writeln!(f, "title presents, from {} windows over {} frames:", s.windows.len(), s.frames())?;
                writeln!(f, "  typical interval  {ms:.2} ms ({:.1} fps of the title's own frames)", 1000.0 / ms)?;
                writeln!(f, "  worst window p99  {:.1} ms", s.worst_p99_ms().unwrap_or(0.0))?;
                writeln!(f, "  longest interval  {:.1} ms", s.longest_ms().unwrap_or(0.0))?;
                writeln!(
                    f,
                    "  uneven windows    {} of {} (p99 over twice the median)",
                    s.uneven_windows(),
                    s.windows.len()
                )?;
                writeln!(f, "  no overall 1% / 0.1% low: the log holds per-window percentiles, which cannot be merged")?;
            }
            None => writeln!(f, "title presents: none in this log (info level, 'times between presents' lines)")?,
        }
        if let Some((mean, worst)) = s.settle_wait_ms() {
            writeln!(
                f,
                "submitting thread waiting for the card in settles: {mean:.2} ms per frame (mean of {} windows), worst window {worst:.2} ms per frame; CPU time spent waiting, not a GPU-idle figure",
                s.settle_waits_ms.len()
            )?;
        }
        match s.workers {
            Some((w, h)) => writeln!(f, "pipeline workers: {w} steady, {h} while held")?,
            None => writeln!(f, "pipeline workers: not in this log")?,
        }
        match s.manifest_entries {
            Some(n) => writeln!(f, "warm manifest: {n} entries loaded")?,
            None => writeln!(f, "warm manifest: none loaded (a cold start, or the manifest was off or rejected)")?,
        }
        if let Some(d) = s.drained {
            writeln!(
                f,
                "pipelines at the last drain: {} made, {} loaded from blobs, {} skipped by the manifest",
                d.made, d.loaded, d.manifest_skipped
            )?;
            writeln!(
                f,
                "  worker seconds (summed over workers, not wall time): making {} (translation {} of them, plus the host's description and driver compile), waiting for work {}, waiting on another thread's translation {}",
                d.workers_making_s, d.translating_s, d.workers_waiting_s, d.waiting_for_translations_s
            )?;
        }
        if let Some(ms) = s.render_phases_ms {
            writeln!(
                f,
                "render phases built: title held {ms} ms with {} pipelines queued",
                s.render_phases_queued.unwrap_or(0)
            )?;
        }
        if let Some(n) = s.hold_released_made {
            writeln!(f, "hold released after {n} pipelines made")?;
        }
        let since_start = |t: Option<i64>| Some((t? - s.started_ms?) as f64 / 1000.0);
        if let Some(sec) = since_start(s.manifest_loaded_ms) {
            writeln!(f, "start to warm manifest loaded: {sec:.1} s (log timestamps)")?;
        }
        if let Some(sec) = since_start(s.hold_released_ms) {
            writeln!(f, "start to hold released: {sec:.1} s (log timestamps; the title's input waits for this)")?;
        }
        if let Some(sec) = since_start(s.first_present_ms) {
            writeln!(f, "start to first present window: {sec:.1} s (log timestamps)")?;
        }
        writeln!(
            f,
            "events: {} device removals, {} runaway compiles, {} replacements quarantined",
            s.device_removals, s.runaways, s.quarantined
        )?;
        writeln!(f, "frame generation: not separated here; these are the title's own presents")
    }
}

pub fn run(log: &std::path::Path, kind: Kind) -> Result<()> {
    let bytes = std::fs::read(log).with_context(|| format!("reading {}", log.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let summary = summarize(&text);
    if summary.windows.is_empty() && summary.workers.is_none() && summary.manifest_entries.is_none() {
        bail!("{} has none of the lines this report reads; was the run logged at info level or above?", log.display());
    }
    print!("{}", Report { kind, summary: &summary });
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Synthetic logs, written to the runtime's documented line formats.
    use super::*;

    fn present_line(frames: u64, median: f64, p99: f64, longest: f64) -> String {
        format!(
            "2026-12-12T10:00:00Z  INFO soprano_gpu::host: times between presents over {frames} frames: shortest 9.0 ms, \
             median {median:.1}, 95th percentile {:.1}, 99th {p99:.1}, longest {longest:.1}; change from one to the next: \
             median 0.4 ms, 95th percentile 1.5, largest 6.0",
            median * 1.2
        )
    }

    #[test]
    fn a_present_line_is_read_in_full() {
        let w = window(&present_line(240, 16.7, 21.0, 40.0)).expect("window");
        assert_eq!(w.frames, 240);
        assert_eq!((w.shortest, w.median, w.p99, w.longest), (9.0, 16.7, 21.0, 40.0));
        assert_eq!((w.step_median, w.step_p95, w.step_largest), (0.4, 1.5, 6.0));
    }

    #[test]
    fn colour_escapes_do_not_hide_a_line() {
        let line = format!("\u{1b}[2m2026\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m {}", present_line(10, 20.0, 25.0, 30.0));
        assert_eq!(summarize(&line).windows.len(), 1);
        assert_eq!(strip_ansi("\u{1b}[1;31mred\u{1b}[0m"), "red");
    }

    #[test]
    fn windows_are_weighted_by_their_frames() {
        let log = [present_line(300, 10.0, 12.0, 15.0), present_line(100, 20.0, 50.0, 90.0)].join("\n");
        let s = summarize(&log);
        assert_eq!(s.frames(), 400);
        assert!((s.typical_interval_ms().unwrap() - 12.5).abs() < 1e-9);
        assert_eq!((s.worst_p99_ms(), s.longest_ms()), (Some(50.0), Some(90.0)));
        assert_eq!(s.uneven_windows(), 1, "only the second window's p99 is over twice its median");
    }

    #[test]
    fn pipeline_and_event_lines_are_counted() {
        let log = "INFO soprano_gpu::pipeline::make: host pipeline workers: started workers=8 while_held=8 logical=24 ram_gib=Some(32)\n\
                   INFO soprano_gpu::pipeline::manifest: pipeline warm manifest: loaded, pipelines with a blob on disk are passed over undescribed entries=102113 ms=40\n\
                   INFO soprano_gpu::pipeline::make: pipelines: the title's render phases are built, it was held until every queued pipeline was made queued_at_its_start=23500 ms=61000\n\
                   INFO soprano_gpu::pipeline::make: pipelines: every queued one is made, the title gets its input made=23500 skipped_with_blob=100\n\
                   ERROR soprano_gpu::compile_guard: pipeline creation is running away in the driver's compiler\n\
                   ERROR soprano_gpu::compile_guard: shader replacement quarantined: the next run uses the translation of compute 191ecaed66eea3b1\n\
                   WARN soprano_gpu::shader_replace: shader replacement quarantined: its pipeline ran away in the driver's compiler in an earlier run\n\
                   ERROR soprano_gpu::host: host GPU device removed (0x887A0005)";
        let s = summarize(log);
        assert_eq!(s.workers, Some((8, 8)));
        assert_eq!(s.manifest_entries, Some(102_113));
        assert_eq!((s.render_phases_ms, s.render_phases_queued, s.hold_released_made), (Some(61_000), Some(23_500), Some(23_500)));
        assert_eq!((s.runaways, s.quarantined, s.device_removals), (1, 1, 1), "the start-up notice is not a new quarantine");
    }

    #[test]
    fn timestamps_become_milliseconds_since_the_epoch() {
        assert_eq!(timestamp_ms("1970-01-01T00:00:00Z INFO x"), Some(0));
        assert_eq!(timestamp_ms("1970-01-02T00:00:01.5Z x"), Some(86_401_500));
        assert_eq!(timestamp_ms("2000-03-01T00:00:00.000000Z x"), Some(951_868_800_000), "after a leap day");
        assert_eq!(timestamp_ms("2026-12-11T22:03:22.893526Z"), Some(1_797_026_602_893));
        for bad in ["", "INFO soprano", "2026-13-01T00:00:00Z", "2026-12-11T25:00:00Z", "2026-12-11 22:00:00Z"] {
            assert_eq!(timestamp_ms(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn start_up_and_warm_up_times_come_from_the_logs_timestamps() {
        let log = "2026-12-12T10:00:00.000Z  INFO soprano: soprano build build=\"SOPRANO-BUILD-ID:dev;\"
                   2026-12-12T10:00:02.500Z  INFO soprano_gpu::pipeline::manifest: pipeline warm manifest: loaded, x entries=5 ms=3
                   2026-12-12T10:01:10.000Z  INFO soprano_gpu::pipeline::make: pipelines: every queued one is made, the title gets its input made=9 skipped_with_blob=0
                   2026-12-12T10:01:20.250Z  INFO soprano_gpu::host: times between presents over 60 frames: shortest 9.0 ms, median 16.0, 95th percentile 18.0, 99th 20.0, longest 22.0; change from one to the next: median 0.4 ms, 95th percentile 1.5, largest 6.0";
        let s = summarize(log);
        let text = Report { kind: Kind::RuntimeOnly, summary: &s }.to_string();
        assert!(text.contains("start to warm manifest loaded: 2.5 s"), "{text}");
        assert!(text.contains("start to hold released: 70.0 s"), "{text}");
        assert!(text.contains("start to first present window: 80.2 s"), "{text}");
        let untimed = summarize("INFO x: pipelines: every queued one is made, the title gets its input made=9");
        assert!(!Report { kind: Kind::Game, summary: &untimed }.to_string().contains("start to hold"));
    }

    #[test]
    fn the_runtimes_own_settle_line_is_read() {
        let line = |ms: [f64; 7]| format!("2026-12-12T10:00:05Z  INFO soprano_gpu::host: {}", soprano_gpu::settles_message(&ms));
        let log = [
            line([0.5, 0.25, 0.0, 0.5, 0.0, 0.75, 0.0]),
            line([0.0; 7]),
            line([2.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
        ]
        .join("
");
        let s = summarize(&log);
        assert_eq!(s.settle_waits_ms, vec![2.0, 0.0, 3.0]);
        let (mean, worst) = s.settle_wait_ms().unwrap();
        assert!((mean - 5.0 / 3.0).abs() < 1e-9 && worst == 3.0);
        let text = Report { kind: Kind::Game, summary: &s }.to_string();
        assert!(text.contains("not a GPU-idle figure"), "{text}");
        // A report over no frames prints a non-finite figure: refused, not averaged in.
        assert_eq!(summarize(&line([f64::NAN; 7])).settle_waits_ms, Vec::<f64>::new());
        assert_eq!(settle_wait("INFO other: settles: nothing to see"), None);
    }

    #[test]
    fn the_drain_line_separates_translation_from_making() {
        let log = "INFO soprano_gpu::pipeline::make: host pipelines: all made made=900 loaded=100 made_by_title_threads=3                    not_made_blob_on_disk=50 manifest_skipped=40 lasting_waits_kept=0 resident_gb=3.2 workers_waiting_s=7                    workers_making_s=120 translating_s=30 waiting_for_translations_s=2
                   INFO soprano_gpu::pipeline::make: host pipelines: all made made=2000 loaded=300 made_by_title_threads=5                    not_made_blob_on_disk=90 manifest_skipped=80 lasting_waits_kept=0 resident_gb=3.9 workers_waiting_s=9                    workers_making_s=400 translating_s=95 waiting_for_translations_s=4";
        let s = summarize(log);
        let d = s.drained.expect("the last drain line");
        assert_eq!((d.made, d.loaded, d.manifest_skipped), (2000, 300, 80), "totals are the last line's");
        assert_eq!((d.translating_s, d.workers_making_s, d.workers_waiting_s, d.waiting_for_translations_s), (95, 400, 9, 4));
        let text = Report { kind: Kind::RuntimeOnly, summary: &s }.to_string();
        assert!(text.contains("2000 made, 300 loaded from blobs, 80 skipped by the manifest"), "{text}");
        assert!(text.contains("not wall time"), "{text}");
        assert_eq!(summarize("INFO x: host pipelines: all made made=1").drained, None, "a short line is refused");
    }

    #[test]
    fn a_log_without_the_lines_is_empty_not_wrong() {
        let s = summarize("INFO nothing of interest\nWARN something else");
        assert_eq!(s, Summary::default());
        assert_eq!(s.typical_interval_ms(), None);
        assert_eq!(window("times between presents over 5 frames: shortest 1.0 ms"), None, "a short line is refused");
    }

    #[test]
    fn the_report_names_its_kind_and_its_limits() {
        let s = summarize(&present_line(60, 16.0, 20.0, 25.0));
        let text = Report { kind: Kind::Synthetic, summary: &s }.to_string();
        assert!(text.starts_with("measurement kind: synthetic"), "{text}");
        assert!(text.contains("no overall 1% / 0.1% low"), "{text}");
        assert!(text.contains("title's own presents"), "{text}");
    }
}
