//! Runaway-compile guard (issue #576).
//!
//! A pipeline creation (`CreateComputePipelineState` and friends) is one
//! blocking call into the NVIDIA driver. The driver's compiler allocates
//! on its own threads, outside every allocator Soprano Launcher owns, and offers no
//! way to cancel the call or to cap its memory. Ending the thread or
//! releasing what the call reads while the driver still uses it is not safe,
//! so this module does **not** try to stop a compile. What Soprano Launcher does own is
//! the decision which program goes into the next one. So the guard:
//!
//! 1. watches the process's private bytes while pipeline creations run
//!    ([`Detector`]); when exactly one creation is in flight and the process
//!    grew by [`Limits::growth_bytes`] or more during it, still growing, the
//!    creation is a runaway and the cause is unambiguous;
//! 2. names the pipeline and its shaders in the log (the report at device
//!    removal says the same only after minutes);
//! 3. if the runaway pipeline holds a shader replacement, records that
//!    replacement in the quarantine file ([`quarantine`]), so that the next
//!    run uses the translation of that program (what a user would do by
//!    moving the `.dxil` away), until the replacement file's bytes change.
//!
//! Several creations at once cannot be told apart from one process counter,
//! so nothing is judged then; the bulk throttle (`pipeline::make`,
//! `wait_for_commit_headroom`) is what bounds concurrency.
//!
//! `SOPRANO_COMPILE_RUNAWAY_GB`: the growth in GiB that makes a runaway (default
//! 8, `0` turns the guard off). `SOPRANO_REPLACEMENT_QUARANTINE=off` ignores the
//! quarantine file at the next start. Deleting the file clears it.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;
/// Default growth that makes a runaway: far above what a valid large shader
/// takes (a few GiB at the most), reached in seconds by the reported one
/// (about 2.5 GiB/s).
const DEFAULT_GROWTH_GIB: u64 = 8;
/// A creation must have run this long before it is judged.
const MIN_RUNNING_MS: u64 = 15_000;
const TICK: Duration = Duration::from_secs(1);

/// Runaways found, and replacements newly quarantined, since the start.
pub(crate) static RUNAWAYS: AtomicU64 = AtomicU64::new(0);
pub(crate) static QUARANTINED: AtomicU64 = AtomicU64::new(0);

/// A replaced program: hash (16 hex digits), stage name, and the replacement
/// file's fingerprint (`shader_replace::fingerprint`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Replaced {
    pub hash: String,
    pub stage: String,
    pub fingerprint: String,
}

/// A pipeline creation in flight.
#[derive(Clone, Debug)]
pub(crate) struct Flight {
    id: u64,
    started_ms: u64,
    pub what: String,
    pub name: String,
    pub replaced: Vec<Replaced>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    /// Process growth that makes a runaway; `0`: never.
    pub growth_bytes: u64,
    pub min_running_ms: u64,
}

impl Limits {
    pub(crate) fn from_env() -> Limits {
        let gib = std::env::var("SOPRANO_COMPILE_RUNAWAY_GB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_GROWTH_GIB);
        Limits { growth_bytes: gib.saturating_mul(GIB), min_running_ms: MIN_RUNNING_MS }
    }
}

/// What the detector found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub id: u64,
    pub growth_bytes: u64,
    pub running_ms: u64,
}

/// Judges one creation at a time from the process's private bytes. Pure: the
/// caller gives it the time, the bytes and the creations in flight.
#[derive(Debug, Default)]
pub(crate) struct Detector {
    sole: Option<Sole>,
    reported: HashSet<u64>,
}

#[derive(Debug)]
struct Sole {
    id: u64,
    base: u64,
    last: u64,
}

impl Detector {
    pub(crate) fn tick(&mut self, limits: Limits, now_ms: u64, private: u64, flights: &[Flight]) -> Option<Verdict> {
        let [flight] = flights else {
            // None or several: a growth cannot be put on one of them.
            self.sole = None;
            return None;
        };
        let sole = match &mut self.sole {
            Some(sole) if sole.id == flight.id => sole,
            slot => slot.insert(Sole { id: flight.id, base: private, last: private }),
        };
        let growing = private > sole.last;
        sole.last = private;
        let growth = private.saturating_sub(sole.base);
        let running = now_ms.saturating_sub(flight.started_ms);
        let found = limits.growth_bytes > 0
            && growing
            && growth >= limits.growth_bytes
            && running >= limits.min_running_ms
            && self.reported.insert(flight.id);
        found.then_some(Verdict { id: flight.id, growth_bytes: growth, running_ms: running })
    }
}

/// The creations in flight. A [`Guard`] lists one until it is dropped, on
/// every path out of the creation (a return, `?`, a panic unwinding).
pub(crate) struct Flights {
    list: Mutex<Vec<Flight>>,
    next: AtomicU64,
}

impl Flights {
    pub(crate) const fn new() -> Flights {
        Flights { list: Mutex::new(Vec::new()), next: AtomicU64::new(1) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Flight>> {
        self.list.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn begin(&self, now_ms: u64, what: &str, name: &str, replaced: Vec<Replaced>) -> Guard<'_> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.lock().push(Flight { id, started_ms: now_ms, what: what.to_owned(), name: name.to_owned(), replaced });
        Guard { flights: self, id }
    }

    pub(crate) fn snapshot(&self) -> Vec<Flight> {
        self.lock().clone()
    }
}

pub(crate) struct Guard<'a> {
    flights: &'a Flights,
    id: u64,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.flights.lock().retain(|f| f.id != self.id);
    }
}

/// The quarantine file: replacements whose pipeline ran away.
pub(crate) mod quarantine {
    use super::*;

    pub(crate) const FILE: &str = "replacement-quarantine-v1.txt";

    /// `(hash, stage)` to the fingerprint it was quarantined at.
    pub(crate) type Entries = std::collections::BTreeMap<(String, String), String>;

    /// Lines of `<hash>.<stage> <fingerprint>`; `#` begins a comment. A line
    /// that is not that is ignored, so a torn or edited file loses only it.
    pub(crate) fn parse(text: &str) -> Entries {
        let mut entries = Entries::new();
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or_default();
            let mut words = line.split_whitespace();
            let (Some(program), Some(fingerprint)) = (words.next(), words.next()) else { continue };
            let Some((hash, stage)) = program.split_once('.') else { continue };
            let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if hex(hash, 16) && hex(fingerprint, 16) && !stage.is_empty() && stage.bytes().all(|b| b.is_ascii_lowercase()) {
                entries.insert((hash.to_owned(), stage.to_owned()), fingerprint.to_owned());
            }
        }
        entries
    }

    pub(crate) fn render(entries: &Entries) -> String {
        let mut text = String::from(
            "# Shader replacements whose pipeline ran away in the driver's compiler (issue #576).\n\
             # The translation is used for them while the replacement file is the one named here.\n\
             # Delete this file, or set SOPRANO_REPLACEMENT_QUARANTINE=off, to use them again.\n",
        );
        for ((hash, stage), fingerprint) in entries {
            text.push_str(&format!("{hash}.{stage} {fingerprint}\n"));
        }
        text
    }

    pub(crate) fn read(dir: &Path) -> Entries {
        std::fs::read_to_string(dir.join(FILE)).map(|t| parse(&t)).unwrap_or_default()
    }

    /// Whether the replacement `hash`.`stage` with `fingerprint` is
    /// quarantined: a replacement file changed since (a fixed one shipped) is not.
    pub(crate) fn holds(entries: &Entries, hash: &str, stage: &str, fingerprint: &str) -> bool {
        entries.get(&(hash.to_owned(), stage.to_owned())).is_some_and(|f| f == fingerprint)
    }

    /// Adds `replaced` to the file in `dir`: written whole under a temporary
    /// name and renamed over it, so the file is always a whole one. The
    /// entries newly added.
    pub(crate) fn record(dir: &Path, replaced: &[Replaced]) -> std::io::Result<usize> {
        let mut entries = read(dir);
        let before = entries.clone();
        for r in replaced {
            entries.insert((r.hash.clone(), r.stage.clone()), r.fingerprint.clone());
        }
        let added = entries.iter().filter(|(k, v)| before.get(*k) != Some(*v)).count();
        if added == 0 {
            return Ok(0);
        }
        std::fs::create_dir_all(dir)?;
        let path = dir.join(FILE);
        let tmp = dir.join(format!("replacement-quarantine-v1.{}.tmp", std::process::id()));
        let written = std::fs::File::create(&tmp)
            .and_then(|mut f| {
                f.write_all(render(&entries).as_bytes())?;
                f.sync_data()
            })
            .and_then(|()| std::fs::rename(&tmp, &path));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written.map(|()| added)
    }

    /// Whether the quarantine is applied at the start.
    pub(crate) fn enabled() -> bool {
        !std::env::var("SOPRANO_REPLACEMENT_QUARANTINE").is_ok_and(|v| v.trim().eq_ignore_ascii_case("off"))
    }
}

/// What the watchdog does with a verdict: says it, and quarantines the
/// replacements the creation held. `dir`: the pipeline cache's folder, if any.
pub(crate) fn act(verdict: &Verdict, flight: &Flight, dir: Option<&Path>) -> usize {
    RUNAWAYS.fetch_add(1, Ordering::Relaxed);
    let shaders: Vec<String> = flight.replaced.iter().map(|r| format!("{} {}", r.stage, r.hash)).collect();
    tracing::error!(
        pipeline = %flight.name,
        what = flight.what,
        replaced = %shaders.join(", "),
        growth_mb = verdict.growth_bytes >> 20,
        running_s = verdict.running_ms / 1000,
        "pipeline creation is running away in the driver's compiler: the process grew by this much while it \
         was the only creation running. It cannot be cancelled safely"
    );
    if flight.replaced.is_empty() {
        tracing::error!("the program has no shader replacement; there is nothing to fall back to");
        return 0;
    }
    let Some(dir) = dir else {
        tracing::warn!("no cache folder: the replacement is not quarantined for the next run");
        return 0;
    };
    match quarantine::record(dir, &flight.replaced) {
        Ok(added) => {
            QUARANTINED.fetch_add(added as u64, Ordering::Relaxed);
            tracing::error!(
                file = %dir.join(quarantine::FILE).display(),
                "shader replacement quarantined: the next run uses the translation of {}",
                shaders.join(", ")
            );
            added
        }
        Err(e) => {
            tracing::warn!(error = %e, "shader replacement could not be quarantined");
            0
        }
    }
}

/// The creations of this process.
pub(crate) static FLIGHTS: Flights = Flights::new();

fn started() -> Instant {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *START.get_or_init(Instant::now)
}

pub(crate) fn now_ms() -> u64 {
    started().elapsed().as_millis() as u64
}

/// Lists a creation until the guard is dropped, and starts the watchdog the
/// first time. Cheap: a lock and a push.
pub(crate) fn begin(what: &str, name: &str, replaced: Vec<Replaced>) -> Guard<'static> {
    static WATCHDOG: Once = Once::new();
    WATCHDOG.call_once(|| {
        let spawned = std::thread::Builder::new().name("soprano-compile-guard".into()).spawn(watch);
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "compile guard: the watchdog thread did not start");
        }
    });
    FLIGHTS.begin(now_ms(), what, name, replaced)
}

fn watch() {
    let limits = Limits::from_env();
    if limits.growth_bytes == 0 {
        tracing::info!("compile guard: off (SOPRANO_COMPILE_RUNAWAY_GB=0)");
        return;
    }
    let mut detector = Detector::default();
    loop {
        std::thread::sleep(TICK);
        let flights = FLIGHTS.snapshot();
        if flights.is_empty() {
            detector.tick(limits, now_ms(), 0, &flights);
            continue;
        }
        let Some(private) = private_bytes() else { continue };
        if let Some(verdict) = detector.tick(limits, now_ms(), private, &flights)
            && let Some(flight) = flights.iter().find(|f| f.id == verdict.id)
        {
            act(&verdict, flight, crate::pipeline::cache_dir().map(PathBuf::as_path));
        }
    }
}

/// The process's committed private bytes.
fn private_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0;
    ok.then_some(c.PagefileUsage as u64)
}

#[cfg(test)]
mod tests {
    //! Simulated: no driver, no GPU. The process's memory and the creations
    //! are given by the tests; real NVIDIA behaviour is not exercised here.
    use super::*;

    const LIMITS: Limits = Limits { growth_bytes: 8 * GIB, min_running_ms: 15_000 };

    fn replaced(n: u8) -> Replaced {
        Replaced { hash: format!("{n:016x}"), stage: "compute".into(), fingerprint: format!("{:016x}", u64::from(n) * 7) }
    }

    fn flights_with(replaced: Vec<Replaced>) -> (Flights, Vec<Flight>) {
        let flights = Flights::new();
        std::mem::forget(flights.begin(0, "make", "name", replaced));
        let snap = flights.snapshot();
        (flights, snap)
    }

    #[test]
    fn a_valid_large_compile_is_not_a_runaway() {
        let (_f, snap) = flights_with(vec![replaced(1)]);
        let mut d = Detector::default();
        for (s, gib) in [(1, 0), (5, 1), (20, 3), (60, 5), (120, 7)] {
            assert_eq!(d.tick(LIMITS, s * 1000, 10 * GIB + gib * GIB, &snap), None);
        }
    }

    #[test]
    fn a_sole_creation_that_keeps_growing_is_found_once() {
        let (_f, snap) = flights_with(vec![replaced(1)]);
        let mut d = Detector::default();
        assert_eq!(d.tick(LIMITS, 1_000, 10 * GIB, &snap), None);
        // 2.5 GiB/s as reported: over the limit by 4 s, but judged only after 15 s.
        assert_eq!(d.tick(LIMITS, 5_000, 20 * GIB, &snap), None, "too soon to judge");
        let v = d.tick(LIMITS, 16_000, 50 * GIB, &snap).expect("runaway");
        assert_eq!((v.id, v.growth_bytes, v.running_ms), (snap[0].id, 40 * GIB, 16_000));
        assert_eq!(d.tick(LIMITS, 17_000, 52 * GIB, &snap), None, "reported once");
    }

    #[test]
    fn growth_that_stopped_is_not_a_runaway() {
        let (_f, snap) = flights_with(vec![]);
        let mut d = Detector::default();
        d.tick(LIMITS, 1_000, 10 * GIB, &snap);
        d.tick(LIMITS, 8_000, 30 * GIB, &snap);
        assert_eq!(d.tick(LIMITS, 20_000, 30 * GIB, &snap), None);
    }

    #[test]
    fn several_creations_are_never_judged() {
        let flights = Flights::new();
        let _a = flights.begin(0, "make", "a", vec![replaced(1)]);
        let _b = flights.begin(0, "make", "b", vec![]);
        let snap = flights.snapshot();
        let mut d = Detector::default();
        assert_eq!(d.tick(LIMITS, 1_000, 10 * GIB, &snap), None);
        assert_eq!(d.tick(LIMITS, 30_000, 100 * GIB, &snap), None);
    }

    #[test]
    fn a_growth_before_the_creation_became_the_only_one_is_not_counted() {
        let flights = Flights::new();
        let a = flights.begin(0, "make", "a", vec![]);
        let _b = flights.begin(0, "make", "b", vec![replaced(2)]);
        let mut d = Detector::default();
        d.tick(LIMITS, 1_000, 10 * GIB, &flights.snapshot());
        drop(a);
        // b is alone from here, with the process already 40 GiB larger.
        assert_eq!(d.tick(LIMITS, 20_000, 50 * GIB, &flights.snapshot()), None);
        assert_eq!(d.tick(LIMITS, 21_000, 51 * GIB, &flights.snapshot()), None);
    }

    #[test]
    fn a_limit_of_zero_turns_the_guard_off() {
        let (_f, snap) = flights_with(vec![replaced(1)]);
        let off = Limits { growth_bytes: 0, ..LIMITS };
        let mut d = Detector::default();
        d.tick(off, 1_000, GIB, &snap);
        assert_eq!(d.tick(off, 60_000, 500 * GIB, &snap), None);
    }

    #[test]
    fn a_guard_is_listed_until_dropped_on_every_path() {
        fn creation(flights: &Flights, how: u8) -> Result<(), &'static str> {
            let _g = flights.begin(0, "make", "x", vec![]);
            assert_eq!(flights.snapshot().len(), 1);
            match how {
                0 => Ok(()),
                1 => Err("the host refused the pipeline"),
                _ => panic!("unwinding"),
            }
        }
        let flights = Flights::new();
        let _ = creation(&flights, 0);
        assert!(flights.snapshot().is_empty(), "normal return");
        let _ = creation(&flights, 1);
        assert!(flights.snapshot().is_empty(), "failure recovery");
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| creation(&flights, 2)));
        assert!(unwound.is_err());
        assert!(flights.snapshot().is_empty(), "unwinding");
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nonce = std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_nanos();
        let dir = std::env::temp_dir().join(format!("soprano-guard-{tag}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_quarantine_round_trips_and_reads_safely() {
        let mut e = quarantine::Entries::new();
        e.insert(("191ecaed66eea3b1".into(), "compute".into()), "374dc4c0e42a1f3b".into());
        e.insert(("0123456789abcdef".into(), "pixel".into()), "fedcba9876543210".into());
        assert_eq!(quarantine::parse(&quarantine::render(&e)), e);
        let messy = "# c\n191ecaed66eea3b1.compute 374dc4c0e42a1f3b # why\nnot a line\n191ECAED66EEA3B1.compute 374dc4c0e42a1f3b\n\
                     191ecaed66eea3b1.compute short\n191ecaed66eea3b1 374dc4c0e42a1f3b\n0123456789abcdef.pixel fedcba98765";
        let got = quarantine::parse(messy);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(quarantine::holds(&got, "191ecaed66eea3b1", "compute", "374dc4c0e42a1f3b"));
    }

    #[test]
    fn a_fixed_replacement_is_not_quarantined() {
        let mut e = quarantine::Entries::new();
        e.insert(("191ecaed66eea3b1".into(), "compute".into()), "374dc4c0e42a1f3b".into());
        assert!(!quarantine::holds(&e, "191ecaed66eea3b1", "compute", "ffffffffffffffff"));
        assert!(!quarantine::holds(&e, "191ecaed66eea3b1", "pixel", "374dc4c0e42a1f3b"));
    }

    #[test]
    fn recording_merges_dedups_and_leaves_no_temporary_file() {
        let dir = temp_dir("record");
        assert_eq!(quarantine::record(&dir, &[replaced(1)]).unwrap(), 1);
        assert_eq!(quarantine::record(&dir, &[replaced(1)]).unwrap(), 0, "the same entry is no change");
        assert_eq!(quarantine::record(&dir, &[replaced(2), replaced(1)]).unwrap(), 1);
        assert_eq!(quarantine::read(&dir).len(), 2);
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, [std::ffi::OsString::from(quarantine::FILE)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_runaway_replacement_is_quarantined_and_an_unreplaced_one_is_not() {
        let dir = temp_dir("act");
        let (_f, snap) = flights_with(vec![replaced(3)]);
        let v = Verdict { id: snap[0].id, growth_bytes: 40 * GIB, running_ms: 20_000 };
        assert_eq!(act(&v, &snap[0], Some(&dir)), 1);
        let held = quarantine::read(&dir);
        let r = replaced(3);
        assert!(quarantine::holds(&held, &r.hash, &r.stage, &r.fingerprint));

        let none = temp_dir("act-none");
        let (_g, plain) = flights_with(vec![]);
        assert_eq!(act(&v, &plain[0], Some(&none)), 0);
        assert_eq!(act(&v, &snap[0], None), 0, "no cache folder: nothing written");
        assert!(quarantine::read(&none).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&none);
    }
}
