//! The guest side: `/init` of a microVM that runs Strands Shell commands,
//! asking the host's policy server about every effect through the doorbell
//! (`src/vmm/src/devices/pseudo/doorbell.rs`).
//!
//! The loop: tell the host it is ready (with the last result), get one
//! command, run it in a fresh Shell, repeat. The host resets the VM to its
//! mark between commands, so each command starts from the same memory, and
//! nothing a command did is left for the next.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use box_shell::{
    EffectAttempt, EffectInterceptor, EffectOutcome, EffectPermit, Filesystem, ShellKernel,
};
use proto::{Attempt, MAX_MESSAGE, Outcome, RunResult, ToGuest, ToHost};

/// Must match `DOORBELL_ADDR` in Firecracker.
const DOORBELL_ADDR: u64 = (512u64 << 30) - 0x1000;
const PAGE: usize = 4096;
const STATUS_OK: u32 = 0;
const STATUS_RETRY: u32 = 1;
/// Written before a call; the device always overwrites it.
const STATUS_UNSET: u32 = 0xffff_ffff;

/// One synchronous call to the host per [`Doorbell::call`].
struct Doorbell {
    reg: *mut u64,
    page: *mut u8,
    gpa: u64,
    calls: u32,
}

// SAFETY: one Doorbell, used behind a Mutex, from one thread at a time.
unsafe impl Send for Doorbell {}

fn check(ret: libc::c_int, what: &str) -> io::Result<()> {
    if ret < 0 {
        return Err(io::Error::new(
            io::Error::last_os_error().kind(),
            format!("{what}: {}", io::Error::last_os_error()),
        ));
    }
    Ok(())
}

impl Doorbell {
    fn open() -> io::Result<Self> {
        // SAFETY: plain syscalls on fresh arguments; results checked.
        unsafe {
            let fd = libc::open(c"/dev/mem".as_ptr(), libc::O_RDWR | libc::O_SYNC);
            check(fd, "open /dev/mem")?;
            let reg = libc::mmap(
                std::ptr::null_mut(),
                PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                DOORBELL_ADDR as libc::off_t,
            );
            if reg == libc::MAP_FAILED {
                return Err(io::Error::other(format!(
                    "mmap doorbell: {}",
                    io::Error::last_os_error()
                )));
            }
            let page = libc::mmap(
                std::ptr::null_mut(),
                PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_POPULATE | libc::MAP_LOCKED,
                -1,
                0,
            );
            if page == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            check(libc::mlock(page, PAGE), "mlock")?;
            std::ptr::write_volatile(page.cast::<u8>(), 1);
            // The page's frame, from /proc/self/pagemap (needs CAP_SYS_ADMIN).
            let pm = libc::open(c"/proc/self/pagemap".as_ptr(), libc::O_RDONLY);
            check(pm, "open pagemap")?;
            let mut entry = 0u64;
            let off = (page as u64 / PAGE as u64) * 8;
            let n = libc::pread(pm, (&raw mut entry).cast(), 8, off as libc::off_t);
            if n != 8 || entry & (1 << 63) == 0 || entry & ((1 << 55) - 1) == 0 {
                return Err(io::Error::other(format!("pagemap entry {entry:#x}")));
            }
            libc::close(pm);
            let gpa = (entry & ((1 << 55) - 1)) * PAGE as u64;
            Ok(Self {
                reg: reg.cast(),
                page: page.cast(),
                gpa,
                calls: 0,
            })
        }
    }

    fn call(&mut self, msg: &[u8]) -> Vec<u8> {
        assert!(msg.len() <= MAX_MESSAGE, "message of {} bytes", msg.len());
        self.calls += 1;
        // SAFETY: `page` is our locked page; `reg` is the device window.
        unsafe {
            std::ptr::copy_nonoverlapping(msg.as_ptr(), self.page.add(8), msg.len());
            self.page.cast::<u32>().write_volatile(msg.len() as u32);
            loop {
                self.page.add(4).cast::<u32>().write_volatile(STATUS_UNSET);
                std::arch::asm!("dsb sy");
                self.reg.write_volatile(self.gpa);
                std::arch::asm!("dsb sy");
                match self.page.add(4).cast::<u32>().read_volatile() {
                    STATUS_OK => break,
                    STATUS_RETRY => continue,
                    other => panic!("doorbell status {other:#x}"),
                }
            }
            let len = self.page.cast::<u32>().read_volatile() as usize;
            std::slice::from_raw_parts(self.page.add(8), len).to_vec()
        }
    }

    fn ask(&mut self, msg: &ToHost) -> ToGuest {
        let bytes = serde_json::to_vec(msg).expect("serializes");
        serde_json::from_slice(&self.call(&bytes)).expect("a reply")
    }
}

type Shared = Arc<Mutex<Doorbell>>;

/// Asks the host about every effect.
struct Remote {
    door: Shared,
    next: std::sync::atomic::AtomicU64,
}

struct RemotePermit {
    door: Shared,
    id: u64,
}

#[async_trait]
impl EffectInterceptor for Remote {
    async fn intercept(&self, effect: &EffectAttempt<'_>) -> io::Result<Box<dyn EffectPermit>> {
        let attempt = Attempt::from_effect(effect).ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "unknown effect kind")
        })?;
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let reply = self
            .door
            .lock()
            .unwrap()
            .ask(&ToHost::Decide { id, attempt });
        match reply {
            ToGuest::Verdict(Ok(_)) => Ok(Box::new(RemotePermit {
                door: Arc::clone(&self.door),
                id,
            })),
            ToGuest::Verdict(Err(msg)) => Err(io::Error::new(io::ErrorKind::PermissionDenied, msg)),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }
}

#[async_trait]
impl EffectPermit for RemotePermit {
    async fn record_outcome(self: Box<Self>, outcome: EffectOutcome) -> io::Result<()> {
        let msg = ToHost::Outcome {
            id: self.id,
            outcome: Outcome::from_outcome(outcome),
        };
        self.door.lock().unwrap().ask(&msg);
        Ok(())
    }

    fn mark_indeterminate(self: Box<Self>) {
        let msg = ToHost::Outcome {
            id: self.id,
            outcome: Outcome::Indeterminate,
        };
        self.door.lock().unwrap().ask(&msg);
    }
}

fn clip(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

async fn run_one(door: &Shared, command: &str) -> (strands_shell::Output, u64) {
    let vfs =
        strands_shell::vfs_config::build_vfs(&strands_shell::vfs_config::VfsConfig::default())
            .expect("the Shell's filesystem");
    let fs = Arc::new(Filesystem::serving(vfs, &[]).expect("a filesystem"));
    let remote = Arc::new(Remote {
        door: Arc::clone(door),
        next: 0.into(),
    });
    let t0 = Instant::now();
    let mut shell = ShellKernel::over(fs, remote).shell();
    let out = shell.run(command).await;
    (out, t0.elapsed().as_micros() as u64)
}

fn mount(src: &std::ffi::CStr, target: &std::ffi::CStr, fstype: &std::ffi::CStr) {
    // SAFETY: plain syscalls; failure (already mounted) is fine.
    unsafe {
        libc::mkdir(target.as_ptr(), 0o755);
        libc::mount(
            src.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            0,
            std::ptr::null(),
        );
    }
}

fn main() {
    if std::process::id() == 1 {
        mount(c"proc", c"/proc", c"proc");
        mount(c"devtmpfs", c"/dev", c"devtmpfs");
    }
    let door = match Doorbell::open() {
        Ok(d) => Arc::new(Mutex::new(d)),
        Err(err) => {
            eprintln!("policy-vm-guest: {err}");
            loop {
                std::thread::park();
            }
        }
    };
    eprintln!(
        "policy-vm-guest: ready, page at {:#x}",
        door.lock().unwrap().gpa
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let local = tokio::task::LocalSet::new();
    let mut result: Option<RunResult> = None;
    loop {
        let reply = door.lock().unwrap().ask(&ToHost::Ready {
            result: result.take(),
        });
        let ToGuest::Request { seq, command } = reply else {
            panic!("expected a request, got {reply:?}");
        };
        door.lock().unwrap().calls = 0;
        let (out, run_us) = runtime.block_on(local.run_until(run_one(&door, &command)));
        result = Some(RunResult {
            seq,
            status: out.status,
            stdout: clip(out.stdout, 1500),
            stderr: clip(out.stderr, 1500),
            run_us,
            calls: door.lock().unwrap().calls,
        });
    }
}
