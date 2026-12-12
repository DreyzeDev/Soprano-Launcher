//! `soprano probe-shader`: build one compute shader into a pipeline in a
//! child process that a Windows job object limits (commit and time), so a
//! driver compile that runs away (#576) is stopped by the system and only the
//! child dies.
//!
//! The limit applies to the child alone, never to the runtime. Nothing the
//! probe does writes to the shader cache, the replacement folder or the
//! shader file: the child opens the file read-only and the pipeline it builds
//! is dropped with the process.
//!
//! What it covers: compute shaders (DXIL or DXBC), built with the root
//! signature the shader embeds, else an empty one. A graphics pipeline needs
//! the title's state, which is not known out of the title; not covered.
//! `--selftest` builds a tiny DXBC compute shader (compiled in the child by
//! the system's `D3DCompile`) and needs no DXC. A replacement `.dxil` needs
//! the user's own file: no DXC or replacement exists on this machine to
//! test with, so only the limiter and the plain build path are verified.

use std::io::{BufRead, Write};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_ROOT_SIGNATURE_DESC, D3D12_ROOT_SIGNATURE_FLAG_NONE,
    D3D_ROOT_SIGNATURE_VERSION_1, D3D12_SHADER_BYTECODE, D3D12CreateDevice, D3D12SerializeRootSignature,
    ID3D12Device, ID3D12PipelineState, ID3D12RootSignature,
};
use windows::core::PCSTR;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JobObjectExtendedLimitInformation, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::WaitForSingleObject;

/// What a limited child did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It finished and said so; its last line.
    Finished { code: i32, last_line: String },
    /// The job's commit reached its limit (the child was ended, or failed an
    /// allocation); the highest commit seen, in bytes.
    MemoryLimit { peak: u64 },
    /// The time ran out; the job was ended.
    TimedOut,
}

/// The limits of one run.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Commit of the whole job, in bytes.
    pub memory: u64,
    pub time: Duration,
}

struct Job(HANDLE);

impl Drop for Job {
    fn drop(&mut self) {
        // KILL_ON_JOB_CLOSE ends anything left in the job.
        unsafe { CloseHandle(self.0) };
    }
}

fn make_job(memory: u64) -> Result<Job> {
    // SAFETY: plain Win32 calls with owned handles and a zeroed, filled struct.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            bail!("CreateJobObjectW failed: {}", std::io::Error::last_os_error());
        }
        let job = Job(job);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_JOB_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        info.JobMemoryLimit = memory as usize;
        let ok = SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            bail!("SetInformationJobObject failed: {}", std::io::Error::last_os_error());
        }
        Ok(job)
    }
}

fn peak_commit(job: &Job) -> u64 {
    // SAFETY: the struct is filled by the call and sized as it asks.
    unsafe {
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        let ok = QueryInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw mut info).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            std::ptr::null_mut(),
        );
        if ok == 0 { 0 } else { info.PeakJobMemoryUsed as u64 }
    }
}

/// Runs `command` in a job with `limits`. The child is put in the job before
/// it does anything: it waits for a line on its stdin, sent after it is in.
pub fn run_limited(mut command: Command, limits: Limits) -> Result<Outcome> {
    let job = make_job(limits.memory)?;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("starting the child")?;
    // SAFETY: the child's process handle is valid while `child` is.
    let assigned = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) };
    if assigned == 0 {
        let error = std::io::Error::last_os_error();
        let _ = child.kill();
        bail!("AssignProcessToJobObject failed: {error}");
    }
    let mut stdin = child.stdin.take().context("child stdin")?;
    stdin.write_all(b"go\n").context("telling the child to start")?;
    drop(stdin);
    // Output is read on a thread: the child may be stuck, and `read_line` would wait with it.
    let stdout = child.stdout.take().context("child stdout")?;
    let reader = std::thread::spawn(move || {
        let mut last = String::new();
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            if !line.trim().is_empty() {
                last = line;
            }
        }
        last
    });
    let begun = Instant::now();
    let handle = child.as_raw_handle() as HANDLE;
    let timed_out = loop {
        let left = limits.time.saturating_sub(begun.elapsed());
        // SAFETY: valid handle.
        let waited = unsafe { WaitForSingleObject(handle, left.as_millis().min(250) as u32) };
        if waited == WAIT_OBJECT_0 {
            break false;
        }
        if left.is_zero() {
            break true;
        }
    };
    if timed_out {
        // SAFETY: valid job handle; ends every process in it.
        unsafe { TerminateJobObject(job.0, 1) };
        let _ = child.wait();
        let _ = reader.join();
        return Ok(Outcome::TimedOut);
    }
    let status = child.wait().context("waiting for the child")?;
    let last_line = reader.join().unwrap_or_default();
    let peak = peak_commit(&job);
    // A child that was stopped by the commit limit fails an allocation or is
    // ended with it; either way the job's peak sits at the limit.
    let at_limit = peak >= limits.memory - limits.memory / 50;
    if at_limit && !last_line.starts_with("PROBE ok") {
        return Ok(Outcome::MemoryLimit { peak });
    }
    Ok(Outcome::Finished { code: status.code().unwrap_or(-1), last_line })
}

const SELFTEST_HLSL: &str = "groupshared uint g[64];\n[numthreads(64,1,1)] void main(uint i : SV_GroupIndex) { g[i] = i; GroupMemoryBarrierWithGroupSync(); g[(i + 1) & 63] += g[i]; }\n";

fn compile_selftest() -> Result<Vec<u8>> {
    // SAFETY: the source outlives the call; the blobs are copied out.
    unsafe {
        let mut code = None;
        let mut errors = None;
        let result = D3DCompile(
            SELFTEST_HLSL.as_ptr().cast(),
            SELFTEST_HLSL.len(),
            None,
            None,
            None,
            PCSTR(c"main".as_ptr().cast()),
            PCSTR(c"cs_5_1".as_ptr().cast()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        );
        if let Err(e) = result {
            bail!("D3DCompile failed: {e}");
        }
        let code = code.context("no code")?;
        Ok(std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()).to_vec())
    }
}

fn build_pipeline(code: &[u8]) -> Result<Duration> {
    // SAFETY: plain D3D12 calls on objects made here.
    unsafe {
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).context("creating a D3D12 device")?;
        let device = device.context("no device")?;
        let desc = D3D12_ROOT_SIGNATURE_DESC { Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE, ..Default::default() };
        let mut blob = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)
            .context("serializing an empty root signature")?;
        let blob = blob.context("no root signature")?;
        let signature: ID3D12RootSignature = device.CreateRootSignature(
            0,
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()),
        )?;
        let pipeline_desc = |root: Option<&ID3D12RootSignature>| D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(root.cloned()),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        };
        let begun = Instant::now();
        // The shader's own root signature first (a replacement carries one); an empty one if it has none.
        let own = pipeline_desc(None);
        let first: windows::core::Result<ID3D12PipelineState> = device.CreateComputePipelineState(&own);
        if first.is_err() {
            let with = pipeline_desc(Some(&signature));
            let second: ID3D12PipelineState = device.CreateComputePipelineState(&with)?;
            drop(second);
            std::mem::ManuallyDrop::into_inner(with.pRootSignature);
        }
        Ok(begun.elapsed())
    }
}

/// The child's side: waits for the parent to put it in the job, builds, says.
pub fn child(file: Option<&Path>) -> Result<()> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let code = match file {
        Some(file) => std::fs::read(file).with_context(|| format!("reading {}", file.display()))?,
        None => compile_selftest()?,
    };
    match build_pipeline(&code) {
        Ok(took) => {
            println!("PROBE ok bytes={} ms={:.1}", code.len(), took.as_secs_f64() * 1000.0);
            Ok(())
        }
        Err(e) => {
            println!("PROBE failed {e:#}");
            std::process::exit(2);
        }
    }
}

/// The parent's side of `soprano probe-shader`.
pub fn run(file: Option<PathBuf>, memory_gb: f64, time_s: u64) -> Result<()> {
    let limits = Limits { memory: (memory_gb * (1u64 << 30) as f64) as u64, time: Duration::from_secs(time_s) };
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("probe-shader-child");
    if let Some(file) = &file {
        command.arg(file);
    }
    let what = file.as_ref().map_or("self-test (DXBC compute)".to_owned(), |f| f.display().to_string());
    println!("probe: {what}; limit {memory_gb} GiB commit, {time_s} s; the limit applies to the child only");
    match run_limited(command, limits)? {
        Outcome::Finished { code, last_line } => println!("probe: finished, exit {code}: {last_line}"),
        Outcome::MemoryLimit { peak } => println!(
            "probe: STOPPED at the commit limit (peak {:.2} GiB): this shader's build needs more than {memory_gb} GiB",
            peak as f64 / (1u64 << 30) as f64
        ),
        Outcome::TimedOut => println!("probe: STOPPED after {time_s} s: this shader's build did not return in time"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// The child of the limiter tests: this test binary, asked to do `SOPRANO_PROBE_HOG`.
    #[test]
    fn hog_child() {
        let Ok(what) = std::env::var("SOPRANO_PROBE_HOG") else { return };
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).unwrap();
        match what.as_str() {
            "memory" => {
                let mut held: Vec<Vec<u8>> = Vec::new();
                loop {
                    // Touched, so the commit is real.
                    held.push(vec![1u8; 64 << 20]);
                    println!("held {} MiB", held.len() * 64);
                    std::io::stdout().flush().unwrap();
                }
            }
            "sleep" => std::thread::sleep(Duration::from_secs(60)),
            _ => println!("PROBE ok quick"),
        }
    }

    fn hog(what: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["probe::tests::hog_child", "--exact", "--nocapture", "--test-threads=1"]).env("SOPRANO_PROBE_HOG", what);
        command
    }

    #[test]
    fn a_child_that_finishes_is_reported_as_it_is() {
        let out = run_limited(hog("quick"), Limits { memory: 4 * GIB, time: Duration::from_secs(30) }).unwrap();
        match out {
            Outcome::Finished { code: 0, last_line } => assert!(!last_line.is_empty(), "the child said nothing"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_child_that_takes_all_the_memory_it_can_is_stopped_at_the_limit() {
        let limit = GIB / 2;
        let begun = Instant::now();
        let out = run_limited(hog("memory"), Limits { memory: limit, time: Duration::from_secs(60) }).unwrap();
        let took = begun.elapsed();
        match out {
            Outcome::MemoryLimit { peak } => {
                assert!(peak <= limit + (64 << 20), "peak {peak} over the limit {limit}");
                assert!(peak >= limit - limit / 50, "peak {peak} under the limit {limit}");
            }
            other => panic!("{other:?}"),
        }
        assert!(took < Duration::from_secs(30), "took {took:?}");
        println!("memory limit {limit} B: stopped in {took:?}");
    }

    #[test]
    fn a_child_that_does_not_return_is_ended_at_the_time_limit() {
        let begun = Instant::now();
        let out = run_limited(hog("sleep"), Limits { memory: 4 * GIB, time: Duration::from_secs(2) }).unwrap();
        assert_eq!(out, Outcome::TimedOut);
        let took = begun.elapsed();
        assert!(took >= Duration::from_secs(2) && took < Duration::from_secs(10), "took {took:?}");
    }

    #[test]
    fn the_limit_does_not_reach_this_process() {
        let _ = run_limited(hog("memory"), Limits { memory: GIB / 4, time: Duration::from_secs(60) }).unwrap();
        // This process is not in the job: it can commit twice the child's limit.
        let big = vec![1u8; (GIB / 2) as usize];
        assert_eq!(big[big.len() - 1], 1);
    }
}
