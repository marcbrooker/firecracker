//! The host side: the Dogwood policy engine (and its history) for Strands
//! Shell commands that run either in this process, as Box runs them today,
//! or each in a Firecracker microVM that is reset to a mark between
//! commands.
//!
//! ```text
//! policy-vm-host inproc N WORKLOAD...
//! policy-vm-host vm     N WORKLOAD...
//! ```
//!
//! Env: `PVM_POLICY` (policy file), `PVM_DIR` (work directory: history,
//! sockets, console log), and for `vm`: `PVM_FIRECRACKER`, `PVM_KERNEL`,
//! `PVM_INITRD`, `PVM_MEM_MIB` (default 128), `PVM_HOT` (hot-page mark).
//! Prints one line per workload, then a JSON summary on the last line.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use box_shell::{
    EffectAttempt, EffectInterceptor, EffectOutcome, EffectPermit, Filesystem, ShellKernel,
};
use policy::{GovernedBox, Policy, PolicyEngine, Principal, ShellPolicyInterceptor};
use proto::{RunResult, ToGuest, ToHost};

const WORKLOADS: &[(&str, &str)] = &[
    ("echo", "echo hello"),
    ("jq", r#"echo '{"a":[1,2,3],"b":"x"}' | jq '.a | length'"#),
    (
        "text",
        r"printf 'b\na\nc\na\n' | sort | uniq -c | sort -rn | head -n 2",
    ),
    (
        "loop",
        "for i in 1 2 3 4 5 6 7 8 9 10; do echo $i; done | wc -l",
    ),
    ("tmpfile", "echo data > /tmp/f; cat /tmp/f | tr a-z A-Z"),
    ("denied", "curl -s http://example.com"),
    // Allowed 3 times an hour by a history rule: the count lives on the host.
    ("uname", "uname -s"),
];

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

/// Keeps the history flusher running.
static FLUSHER: std::sync::Mutex<Option<policy::HistoryFlusher>> = std::sync::Mutex::new(None);

fn engine(dir: &Path) -> Arc<dyn EffectInterceptor> {
    let path = PathBuf::from(env("PVM_POLICY"));
    let text = std::fs::read_to_string(&path).expect("policy file");
    let engine = PolicyEngine::open(
        vec![Policy { origin: path, text }],
        &dir.join("dogwood.redb"),
    )
    .expect("policy opens");
    // As Box runs it (crates/box/src/run/hosted.rs): history is persisted
    // every 1,000 events or every second, not on every decision.
    let engine = Arc::new(engine);
    let interval = Duration::from_secs(1);
    engine
        .set_periodic_history(1_000, interval)
        .expect("history batching");
    *FLUSHER.lock().unwrap() = Some(engine.start_history_flusher(interval).expect("flusher"));
    ShellPolicyInterceptor::into_handle(
        engine,
        Principal::agent(),
        GovernedBox::assigned("policy-vm"),
    )
}

/// Wraps the policy adapter to count and time decisions.
struct Timed {
    inner: Arc<dyn EffectInterceptor>,
    stats: Arc<std::sync::Mutex<(u32, Duration)>>,
}

struct TimedPermit {
    inner: Box<dyn EffectPermit>,
    stats: Arc<std::sync::Mutex<(u32, Duration)>>,
}

#[async_trait::async_trait]
impl EffectInterceptor for Timed {
    async fn intercept(&self, effect: &EffectAttempt<'_>) -> io::Result<Box<dyn EffectPermit>> {
        let t = Instant::now();
        let r = self.inner.intercept(effect).await;
        let mut s = self.stats.lock().unwrap();
        s.0 += 1;
        s.1 += t.elapsed();
        r.map(|inner| {
            Box::new(TimedPermit {
                inner,
                stats: Arc::clone(&self.stats),
            }) as Box<dyn EffectPermit>
        })
    }
}

#[async_trait::async_trait]
impl EffectPermit for TimedPermit {
    async fn record_outcome(self: Box<Self>, outcome: EffectOutcome) -> io::Result<()> {
        let t = Instant::now();
        let r = self.inner.record_outcome(outcome).await;
        self.stats.lock().unwrap().1 += t.elapsed();
        r
    }

    fn mark_indeterminate(self: Box<Self>) {
        self.inner.mark_indeterminate();
    }
}

fn runtime() -> (tokio::runtime::Runtime, tokio::task::LocalSet) {
    (
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime"),
        tokio::task::LocalSet::new(),
    )
}

/// CPU time of this process, nanoseconds.
fn self_cpu_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid out-pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// CPU time of every thread of `pid`, nanoseconds, from schedstat.
fn proc_cpu_ns(pid: u32) -> u64 {
    let mut total = 0;
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        for t in tasks.flatten() {
            if let Ok(s) = std::fs::read_to_string(t.path().join("schedstat")) {
                total += s
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            }
        }
    }
    total
}

fn pss_kib(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Pss:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

#[derive(Default)]
struct Samples {
    total_us: Vec<f64>,
    reset_us: Vec<f64>,
    serve_us: Vec<f64>,
    guest_run_us: Vec<f64>,
    policy_us: Vec<f64>,
    decisions: u32,
    calls: u32,
    pages: Vec<f64>,
    status: i32,
    stdout: String,
    /// Exit status of every request, in order, run-length encoded.
    statuses: Vec<(i32, u32)>,
}

impl Samples {
    fn status(&mut self, status: i32) {
        self.status = status;
        match self.statuses.last_mut() {
            Some((s, n)) if *s == status => *n += 1,
            _ => self.statuses.push((status, 1)),
        }
    }
}

fn median(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut v = v.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn p99(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut v = v.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 * 0.99) as usize).min(v.len() - 1)]
}

fn report(mode: &str, name: &str, s: &Samples, n: usize, cpu_ns: u64) -> serde_json::Value {
    let line = serde_json::json!({
        "mode": mode, "workload": name, "n": n,
        "total_us_med": median(&s.total_us), "total_us_p99": p99(&s.total_us),
        "reset_us_med": median(&s.reset_us), "serve_us_med": median(&s.serve_us),
        "guest_run_us_med": median(&s.guest_run_us), "policy_us_med": median(&s.policy_us),
        "decisions_per_req": s.decisions as f64 / n as f64,
        "doorbell_calls_per_req": s.calls as f64 / n as f64,
        "pages_med": median(&s.pages),
        "cpu_us_per_req": cpu_ns as f64 / 1000.0 / n as f64,
        "status": s.status, "statuses": s.statuses, "stdout": s.stdout.trim(),
    });
    println!(
        "{mode:6} {name:8} total {:8.1} us (p99 {:8.1}) reset {:7.1} serve {:7.1} guest-run {:7.1} policy {:6.1} | {:4.1} decisions, {:4.1} calls, {:4.0} pages | cpu {:7.1} us/req | status {} {:?}",
        median(&s.total_us),
        p99(&s.total_us),
        median(&s.reset_us),
        median(&s.serve_us),
        median(&s.guest_run_us),
        median(&s.policy_us),
        s.decisions as f64 / n as f64,
        s.calls as f64 / n as f64,
        median(&s.pages),
        cpu_ns as f64 / 1000.0 / n as f64,
        s.status,
        s.stdout.trim(),
    );
    line
}

fn inproc(n: usize, names: &[&str], dir: &Path) -> Vec<serde_json::Value> {
    let interceptor = engine(dir);
    let (rt, local) = runtime();
    let mut out = Vec::new();
    for &(name, command) in WORKLOADS.iter().filter(|(w, _)| names.contains(w)) {
        let mut s = Samples::default();
        let warm: usize = std::env::var("PVM_WARM")
            .ok()
            .and_then(|w| w.parse().ok())
            .unwrap_or(20);
        let mut cpu0 = 0;
        for i in 0..warm + n {
            if i == warm {
                cpu0 = self_cpu_ns();
            }
            let stats = Arc::new(std::sync::Mutex::new((0u32, Duration::ZERO)));
            let timed = Arc::new(Timed {
                inner: Arc::clone(&interceptor),
                stats: Arc::clone(&stats),
            });
            let t0 = Instant::now();
            let o = rt.block_on(local.run_until(async {
                let vfs = strands_shell::vfs_config::build_vfs(
                    &strands_shell::vfs_config::VfsConfig::default(),
                )
                .expect("vfs");
                let fs = Arc::new(Filesystem::serving(vfs, &[]).expect("fs"));
                let mut shell = ShellKernel::over(fs, timed).shell();
                shell.run(command).await
            }));
            let us = t0.elapsed().as_secs_f64() * 1e6;
            if i >= warm {
                let st = stats.lock().unwrap();
                s.total_us.push(us);
                s.policy_us.push(st.1.as_secs_f64() * 1e6);
                s.decisions += st.0;
                s.status(o.status);
                s.stdout = o.stdout;
            }
        }
        out.push(report("inproc", name, &s, n, self_cpu_ns() - cpu0));
    }
    out
}

/// One Firecracker process, driven over its API socket.
struct Fc {
    child: Child,
    sock: PathBuf,
    api: Option<UnixStream>,
}

impl Fc {
    fn api(&mut self, method: &str, path: &str, body: &str) -> (u16, String) {
        for _ in 0..2 {
            if self.api.is_none() {
                self.api = Some(UnixStream::connect(&self.sock).expect("api socket"));
            }
            let s = self.api.as_mut().unwrap();
            let req = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            if s.write_all(req.as_bytes()).is_err() {
                self.api = None;
                continue;
            }
            match read_http(s) {
                Ok(r) => return r,
                Err(_) => self.api = None,
            }
        }
        panic!("API {method} {path} failed");
    }

    fn ok(&mut self, method: &str, path: &str, body: &str) -> String {
        let (code, text) = self.api(method, path, body);
        assert!((200..300).contains(&code), "{method} {path}: {code} {text}");
        text
    }
}

impl Drop for Fc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_http(s: &mut UnixStream) -> io::Result<(u16, String)> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if s.read(&mut byte)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf).to_string();
    let code = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let len = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    s.read_exact(&mut body)?;
    Ok((code, String::from_utf8_lossy(&body).to_string()))
}

fn recv(s: &mut UnixStream) -> ToHost {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).expect("frame length");
    let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
    s.read_exact(&mut buf).expect("frame");
    serde_json::from_slice(&buf)
        .unwrap_or_else(|e| panic!("bad frame {e}: {}", String::from_utf8_lossy(&buf)))
}

fn send(s: &mut UnixStream, msg: &ToGuest) {
    let body = serde_json::to_vec(msg).unwrap();
    let mut buf = (body.len() as u32).to_le_bytes().to_vec();
    buf.extend_from_slice(&body);
    s.write_all(&buf).expect("send frame");
}

fn boot(dir: &Path) -> (Fc, UnixStream) {
    let sock = dir.join("api.sock");
    let door = dir.join("doorbell.sock");
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(&door);
    let listener = UnixListener::bind(&door).expect("doorbell socket");
    let console = std::fs::File::create(dir.join("console.log")).expect("console log");
    let child = Command::new(env("PVM_FIRECRACKER"))
        .arg("--api-sock")
        .arg(&sock)
        .arg("--level")
        .arg("Warning")
        .env("FC_POLICY_DOORBELL", &door)
        .stdin(Stdio::null())
        .stdout(console.try_clone().unwrap())
        .stderr(console)
        .spawn()
        .expect("firecracker starts");
    let t0 = Instant::now();
    while !sock.exists() {
        assert!(t0.elapsed() < Duration::from_secs(5), "no API socket");
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut fc = Fc {
        child,
        sock,
        api: None,
    };
    if let Some(snap) = std::env::var_os("PVM_SNAPSHOT").map(PathBuf::from)
        && snap.join("vmstate").exists()
    {
        fc.ok(
            "PUT",
            "/snapshot/load",
            &serde_json::json!({
                "snapshot_path": snap.join("vmstate"),
                "mem_backend": {"backend_type": "File", "backend_path": snap.join("mem")},
                "track_dirty_pages": true,
                "resume_vm": true,
            })
            .to_string(),
        );
        let (door, _) = listener.accept().expect("doorbell connects");
        return (fc, door);
    }
    let mem: u32 = std::env::var("PVM_MEM_MIB")
        .ok()
        .and_then(|m| m.parse().ok())
        .unwrap_or(128);
    fc.ok(
        "PUT",
        "/boot-source",
        &serde_json::json!({
            "kernel_image_path": env("PVM_KERNEL"),
            "initrd_path": env("PVM_INITRD"),
            "boot_args": "console=ttyS0 reboot=k panic=1 quiet rdinit=/init",
        })
        .to_string(),
    );
    fc.ok(
        "PUT",
        "/machine-config",
        &serde_json::json!({"vcpu_count": 1, "mem_size_mib": mem, "track_dirty_pages": true})
            .to_string(),
    );
    fc.ok("PUT", "/actions", r#"{"action_type": "InstanceStart"}"#);
    let (door, _) = listener.accept().expect("doorbell connects");
    (fc, door)
}

/// Send `command` to a guest waiting for one, and answer its effects until
/// it reports the result: (result, time in policy, decisions).
fn serve(
    door: &mut UnixStream,
    interceptor: &Arc<dyn EffectInterceptor>,
    rt: &tokio::runtime::Runtime,
    local: &tokio::task::LocalSet,
    permits: &mut HashMap<u64, Box<dyn EffectPermit>>,
    seq: u64,
    command: &str,
) -> (RunResult, Duration, u32) {
    send(
        door,
        &ToGuest::Request {
            seq,
            command: command.to_string(),
        },
    );
    let mut policy = Duration::ZERO;
    let mut decisions = 0;
    loop {
        match recv(door) {
            ToHost::Decide { id, attempt } => {
                let tp = Instant::now();
                let effect = attempt.as_effect();
                let verdict = rt.block_on(local.run_until(interceptor.intercept(&effect)));
                policy += tp.elapsed();
                decisions += 1;
                let reply = match verdict {
                    Ok(permit) => {
                        let dir = permit
                            .spawn_working_directory()
                            .map(|p| p.display().to_string());
                        permits.insert(id, permit);
                        ToGuest::Verdict(Ok(dir))
                    }
                    Err(e) => ToGuest::Verdict(Err(e.to_string())),
                };
                send(door, &reply);
            }
            ToHost::Outcome { id, outcome } => {
                let tp = Instant::now();
                if let Some(p) = permits.remove(&id) {
                    let _ = rt.block_on(local.run_until(p.record_outcome(outcome.to_outcome())));
                }
                policy += tp.elapsed();
                send(door, &ToGuest::Ack);
            }
            ToHost::Ready { result: Some(r) } => {
                assert_eq!(r.seq, seq);
                return (r, policy, decisions);
            }
            ToHost::Ready { result: None } => panic!("a Ready without a result"),
        }
    }
}

/// One guest VM, booted (or restored from `PVM_SNAPSHOT`), warmed up and
/// marked, with its own policy engine and history, as one box would have.
struct Vm {
    fc: Fc,
    door: UnixStream,
    pid: u32,
    interceptor: Arc<dyn EffectInterceptor>,
    rt: tokio::runtime::Runtime,
    local: tokio::task::LocalSet,
    permits: HashMap<u64, Box<dyn EffectPermit>>,
    seq: u64,
    start_ms: f64,
    mark_ms: f64,
}

impl Vm {
    /// Start a VM in `dir` and run the warm-up (`PVM_WARMUP` rounds of every
    /// workload); it is left waiting for a request, not yet marked.
    fn start(dir: &Path) -> Self {
        let interceptor = engine(dir);
        let (rt, local) = runtime();
        let t0 = Instant::now();
        let (fc, mut door) = boot(dir);
        // A booted guest's first message is an empty Ready; a restored one
        // repeats the Ready it was waiting on when the snapshot was taken.
        let ToHost::Ready { .. } = recv(&mut door) else {
            panic!("expected the first Ready");
        };
        let pid = fc.child.id();
        let mut vm = Vm {
            fc,
            door,
            pid,
            interceptor,
            rt,
            local,
            permits: HashMap::new(),
            seq: 1 << 32,
            start_ms: t0.elapsed().as_secs_f64() * 1e3,
            mark_ms: 0.0,
        };
        let warmup: usize = std::env::var("PVM_WARMUP")
            .ok()
            .and_then(|w| w.parse().ok())
            .unwrap_or(0);
        for _ in 0..warmup {
            for &(_, command) in WORKLOADS.iter().filter(|(w, _)| *w != "uname") {
                vm.request(command);
            }
        }
        vm
    }

    fn mark(&mut self) {
        self.fc.ok("PATCH", "/vm", r#"{"state": "Paused"}"#);
        let t = Instant::now();
        let mark = if std::env::var_os("PVM_HOT").is_some() {
            r#"{"hot_pages": true}"#
        } else {
            "{}"
        };
        self.fc.ok("PUT", "/snapshot/reset-mark", mark);
        self.mark_ms = t.elapsed().as_secs_f64() * 1e3;
    }

    fn request(&mut self, command: &str) -> (RunResult, Duration, u32) {
        self.seq += 1;
        serve(
            &mut self.door,
            &self.interceptor,
            &self.rt,
            &self.local,
            &mut self.permits,
            self.seq,
            command,
        )
    }

    fn reset(&mut self) -> serde_json::Value {
        let stats = self
            .fc
            .ok("PUT", "/snapshot/reset", r#"{"resume_vm": true}"#);
        serde_json::from_str(&stats).unwrap_or_default()
    }
}

/// Boot a VM, warm it up and take a Full snapshot of it into `PVM_SNAPSHOT`.
fn snap(dir: &Path) {
    let out = PathBuf::from(env("PVM_SNAPSHOT"));
    std::fs::create_dir_all(&out).expect("snapshot directory");
    let mut vm = Vm::start(dir);
    vm.fc.ok("PATCH", "/vm", r#"{"state": "Paused"}"#);
    vm.fc.ok(
        "PUT",
        "/snapshot/create",
        &serde_json::json!({
            "snapshot_type": "Full",
            "snapshot_path": out.join("vmstate"),
            "mem_file_path": out.join("mem"),
        })
        .to_string(),
    );
    println!(
        "snapshot in {} (booted and warmed up in {:.1} ms)",
        out.display(),
        vm.start_ms
    );
}

/// `K` VMs at once, each on its own thread, each serving `n` requests.
fn pool(k: usize, n: usize, names: &[&str], dir: &Path) -> Vec<serde_json::Value> {
    let command = WORKLOADS
        .iter()
        .find(|(w, _)| *w == names[0])
        .expect("a workload")
        .1;
    let barrier = Arc::new(std::sync::Barrier::new(k + 1));
    let done = Arc::new(std::sync::Barrier::new(k + 1));
    let threads: Vec<_> = (0..k)
        .map(|i| {
            let d = dir.join(format!("vm{i}"));
            let (barrier, done) = (Arc::clone(&barrier), Arc::clone(&done));
            std::thread::spawn(move || {
                std::fs::create_dir_all(&d).unwrap();
                let mut vm = Vm::start(&d);
                vm.mark();
                let pss_mark = pss_kib(vm.pid);
                barrier.wait();
                let cpu0 = proc_cpu_ns(vm.pid);
                let mut lat = Vec::with_capacity(n);
                for _ in 0..n {
                    let t0 = Instant::now();
                    vm.reset();
                    let t1 = Instant::now();
                    vm.request(command);
                    lat.push((
                        (t1 - t0).as_secs_f64() * 1e6,
                        t1.elapsed().as_secs_f64() * 1e6,
                    ));
                }
                let pss = pss_kib(vm.pid);
                let cpu = proc_cpu_ns(vm.pid) - cpu0;
                done.wait();
                (lat, pss_mark, pss, cpu, vm.start_ms, vm.mark_ms)
            })
        })
        .collect();
    barrier.wait();
    let me0 = self_cpu_ns();
    let t0 = Instant::now();
    done.wait();
    let wall = t0.elapsed().as_secs_f64();
    let me = self_cpu_ns() - me0;
    let res: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    let resets: Vec<f64> = res.iter().flat_map(|r| r.0.iter().map(|l| l.0)).collect();
    let serves: Vec<f64> = res.iter().flat_map(|r| r.0.iter().map(|l| l.1)).collect();
    let pss_mark: u64 = res.iter().map(|r| r.1).sum();
    let pss: u64 = res.iter().map(|r| r.2).sum();
    let fc_cpu: u64 = res.iter().map(|r| r.3).sum();
    let start_ms: Vec<f64> = res.iter().map(|r| r.4).collect();
    let line = serde_json::json!({
        "mode": "pool", "workload": names[0], "vms": k, "n_per_vm": n,
        "throughput_per_s": (k * n) as f64 / wall,
        "reset_us_med": median(&resets), "reset_us_p99": p99(&resets),
        "latency_us_med": median(&serves), "latency_us_p99": p99(&serves),
        "pss_mib_per_vm_at_mark": pss_mark as f64 / 1024.0 / k as f64,
        "pss_mib_per_vm_after": pss as f64 / 1024.0 / k as f64,
        "fc_cpu_us_per_req": fc_cpu as f64 / 1000.0 / (k * n) as f64,
        "host_cpu_us_per_req": me as f64 / 1000.0 / (k * n) as f64,
        "cpu_us_per_req": (fc_cpu + me) as f64 / 1000.0 / (k * n) as f64,
        "start_ms_med": median(&start_ms),
    });
    println!("{line}");
    vec![line]
}

fn vm(n: usize, names: &[&str], dir: &Path) -> Vec<serde_json::Value> {
    let mut vm = Vm::start(dir);
    vm.mark();
    let (boot_ms, mark_ms, pid) = (vm.start_ms, vm.mark_ms, vm.pid);
    let pss_mark = pss_kib(pid);
    eprintln!("started to Ready in {boot_ms:.1} ms, mark {mark_ms:.1} ms, PSS {pss_mark} KiB");
    let mut out = Vec::new();
    for &(name, command) in WORKLOADS.iter().filter(|(w, _)| names.contains(w)) {
        let mut s = Samples::default();
        let warm: usize = std::env::var("PVM_WARM")
            .ok()
            .and_then(|w| w.parse().ok())
            .unwrap_or(20);
        let (mut fc0, mut me0) = (0, 0);
        for i in 0..warm + n {
            if i == warm {
                fc0 = proc_cpu_ns(pid);
                me0 = self_cpu_ns();
            }
            let t0 = Instant::now();
            let st = vm.reset();
            let t1 = Instant::now();
            let (result, policy, decisions) = vm.request(command);
            let t2 = Instant::now();
            if i >= warm {
                s.total_us.push((t2 - t0).as_secs_f64() * 1e6);
                s.reset_us.push((t1 - t0).as_secs_f64() * 1e6);
                s.serve_us.push((t2 - t1).as_secs_f64() * 1e6);
                s.guest_run_us.push(result.run_us as f64);
                s.policy_us.push(policy.as_secs_f64() * 1e6);
                s.pages.push(st["pages"].as_f64().unwrap_or(0.0));
                s.decisions += decisions;
                s.calls += result.calls;
                s.status(result.status);
                s.stdout = if result.stdout.is_empty() {
                    result.stderr
                } else {
                    result.stdout
                };
            }
        }
        let cpu = (proc_cpu_ns(pid) - fc0) + (self_cpu_ns() - me0);
        let mut line = report("vm", name, &s, n, cpu);
        line["fc_cpu_us_per_req"] = ((proc_cpu_ns(pid) - fc0) as f64 / 1000.0 / n as f64).into();
        line["pss_kib"] = pss_kib(pid).into();
        out.push(line);
    }
    out.push(
        serde_json::json!({"boot_ms": boot_ms, "mark_ms": mark_ms, "pss_kib_at_mark": pss_mark}),
    );
    out
}

fn n_arg(args: &[String]) -> usize {
    args.get(2).and_then(|n| n.parse().ok()).unwrap_or(1)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).expect("mode: inproc or vm").as_str();
    let n: usize = args.get(2).and_then(|n| n.parse().ok()).unwrap_or(200);
    let names: Vec<&str> = if args.len() > 3 {
        args[3..].iter().map(String::as_str).collect()
    } else {
        WORKLOADS.iter().map(|(w, _)| *w).collect()
    };
    let dir = PathBuf::from(env("PVM_DIR"));
    std::fs::create_dir_all(&dir).expect("work directory");
    let out = match mode {
        "inproc" => inproc(n, &names, &dir),
        "vm" => vm(n, &names, &dir),
        "snap" => {
            snap(&dir);
            return;
        }
        // policy-vm-host pool K N WORKLOAD
        "pool" => {
            let n: usize = args.get(3).and_then(|n| n.parse().ok()).unwrap_or(200);
            pool(
                n_arg(&args),
                n,
                &[args.get(4).map_or("echo", String::as_str)],
                &dir,
            )
        }
        _ => panic!("mode: inproc, vm, snap or pool"),
    };
    println!("{}", serde_json::Value::Array(out));
}
