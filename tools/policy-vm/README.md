# Policy layer in a microVM, reset per request

A prototype of a [Strands Box](https://github.com/strands-agents/box) variant:
the Shell layer (Strands Shell, which parses and runs the agent's commands and
asks policy about each effect) runs in a Firecracker microVM, and the Dogwood
policy engine and its history stay on the host. The microVM is reset to a mark
between requests, so each request starts from the same guest memory and nothing
one request did is left for the next. The question it answers: is that
economically viable?

"Request" here is one command the agent hands the Shell (one `zsh -c`). A
command makes one or more policy decisions (`shell:exec` per command, `fs:*` per
file operation), and they all happen in that request's VM: the Shell carries
state from one effect of a command to the next, so a VM per single decision does
not fit the interpreter. Filesystem access is left out: the Shell has only its
in-memory filesystem.

## How it works

```
host process (policy-vm-host)                     microVM (Linux 6.18, 1 vCPU)
  Dogwood engine + history (redb)                   /init = policy-vm-guest
  ShellPolicyInterceptor (Box's adapter)            Strands Shell + box-shell kernel
        ^      | verdict                            EffectInterceptor -> doorbell
        |      v                                          |
   Unix socket  <---------  Firecracker doorbell device <--  one MMIO write per call
```

- **Doorbell** (`src/vmm/src/devices/pseudo/doorbell.rs`): a prototype device.
  The guest writes the guest-physical address of a 4 KiB message page to it; the
  device, on the vCPU thread, sends the message to a host Unix socket, waits for
  the reply and writes it into the page. One VM exit per call. A wait for the
  next request is interruptible, so the host can pause and reset a guest that is
  waiting. It holds no guest-visible state, so a reset needs nothing from it. It
  is attached when `FC_POLICY_DOORBELL` names a socket; the guest maps it
  through `/dev/mem`.
- **Guest** (`guest/`): a static binary run as `/init` from an initramfs. Each
  request builds a fresh Strands Shell over Box's `box-shell` kernel, with an
  `EffectInterceptor` that sends each effect to the host (`Decide`) and each
  outcome (`Outcome`), and returns the output.
- **Host** (`host/`): Box's own `ShellPolicyInterceptor` over a `PolicyEngine`,
  with history batched as Box does (every 1,000 events or 1 s). Between requests
  it resets the VM with one `PUT /snapshot/reset {"resume_vm": true}` before it
  sends the next request.
- The policy (`policy.dw`) permits the Shell's commands except `curl`, permits
  `/tmp`, and has a history rule: `uname` at most 3 times an hour. Its count
  lives on the host and holds across resets (statuses of 6 `uname` requests in a
  VM reset before each: 0, 0, 0, 126, 126, 126).

## Running it

```bash
. ~/workspace/fc-env.sh
cargo build --release -p firecracker --bin firecracker       # repo root
cd tools/policy-vm
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release \
    -p policy-vm-guest --target aarch64-unknown-linux-gnu
cargo build --release -p policy-vm-host
python3 mk_initrd.py target/aarch64-unknown-linux-gnu/release/policy-vm-guest initrd.cpio.gz
export PVM_POLICY=$PWD/policy.dw PVM_FIRECRACKER=../../build/.../firecracker \
    PVM_KERNEL=vmlinux PVM_INITRD=initrd.cpio.gz PVM_SNAPSHOT=snap PVM_HOT=1
PVM_DIR=$(mktemp -d) PVM_WARMUP=3 target/release/policy-vm-host snap    # once
PVM_DIR=$(mktemp -d) target/release/policy-vm-host inproc 200            # Box today
PVM_DIR=$(mktemp -d) target/release/policy-vm-host vm 200                # one VM
PVM_DIR=$(mktemp -d) target/release/policy-vm-host pool 64 300 echo      # 64 VMs
```

The guest is built for `-gnu` with a static C runtime because Strands Shell
pulls in `ring` (through `reqwest`), which needs a C compiler for the target;
there is no `aarch64-linux-musl-gcc` on the build host.

## Results

Graviton3 host (64 vCPUs, Linux 6.18). Guest: 1 vCPU, 128 MiB, restored from a
snapshot taken after 3 warm-up rounds of every workload, marked with hot pages.
Medians of 200 requests after 20 warm-up requests.

### One VM against the in-process Shell

"Latency" is from sending the request to having the result. The reset happens
between requests, before the next one is sent; when requests are further apart
than a reset (0.5 ms), it is off the critical path, so it is listed apart. CPU
is all CPU per request: the host process, and in the VM case also every
Firecracker thread (the guest included).

| workload  | decisions | in-process latency | VM latency | reset  | in-process CPU | VM CPU   |
| --------- | --------- | ------------------ | ---------- | ------ | -------------- | -------- |
| `echo`    | 1         | 280 us             | 333 us     | 462 us | 281 us         | 839 us   |
| `jq`      | 2         | 960 us             | 1,004 us   | 487 us | 964 us         | 1,549 us |
| `text`    | 5         | 1,111 us           | 1,314 us   | 473 us | 1,119 us       | 1,861 us |
| `loop`    | 11        | 2,488 us           | 2,787 us   | 479 us | 2,509 us       | 3,391 us |
| `tmpfile` | 5         | 1,192 us           | 1,356 us   | 476 us | 1,283 us       | 2,000 us |
| `denied`  | 1         | 239 us             | 283 us     | 456 us | 240 us         | 776 us   |

(`text` is a sort/uniq/head pipeline, `loop` ten `echo`s into `wc`, `tmpfile`
writes and reads `/tmp`, `denied` is a refused `curl`.)

- The VM adds 40-300 us of latency and 0.54-0.88 ms of CPU per request. The
  reset is most of the CPU: 0.46-0.49 ms, of which about 0.3 ms is setting the
  vCPU and interrupt controller back.
- The Dogwood decision itself costs about 185 us per decision on the host, the
  same in both modes. It, not the VM, is the larger cost of a multi-decision
  command in-process.
- Each decision is two doorbell calls (decide, then record the outcome); the
  calls cost little next to the decision.
- Without hot pages each request costs about 250 us more (`echo` on a booted VM:
  1,033 us for reset and request together, against 786 us), mostly write-protect
  faults.

### Many VMs at once

Each VM on its own host thread with its own engine and history, as one box per
agent session would have; 300 requests each, back to back.

| workload | VMs | requests/s | latency (p99)    | reset (p99)     | CPU per request | memory per VM (PSS) |
| -------- | --- | ---------- | ---------------- | --------------- | --------------- | ------------------- |
| `echo`   | 1   | 1,216      | 340 (1,412) us   | 463 (479) us    | 852 us          | 37.7 MiB            |
| `echo`   | 16  | 17,080     | 356 (1,279) us   | 468 (550) us    | 887 us          | 4.0 MiB             |
| `echo`   | 64  | 43,380     | 532 (1,588) us   | 588 (1,260) us  | 1,172 us        | 2.1 MiB             |
| `jq`     | 1   | 662        | 991 (2,080) us   | 485 (515) us    | 1,542 us        | 42.0 MiB            |
| `jq`     | 64  | 22,960     | 1,456 (3,296) us | 699 (10,800) us | 2,175 us        | 2.4 MiB             |

- Restored VMs share the snapshot's memory file through the page cache, so a VM
  costs about 2 MiB of its own: the pages it wrote and its mark's copies of
  them. 64 VMs use about 140 MiB in all. A booted VM, with no file to share,
  holds 88 MiB.
- Starting a VM from the snapshot takes 3.5 ms (about 100-190 ms with 16-64
  starting at once), and marking it 0.9 ms. Booting one takes 92 ms.
- With all 64 host vCPUs busy, CPU per request rises by about a third.

### What it costs

c7g.16xlarge (64 vCPU, 128 GiB) is $2.32 an hour on demand in us-east-1
([Usage AI](https://instances.usage.ai/aws/ec2/c7g.16xlarge)), so a vCPU-second
costs $1.0e-5.

- **Extra CPU of the VM**: 0.55-0.9 ms a request, $0.006-0.009 per million
  requests.
- **All in**: a full host does 43,000 `echo` requests a second (156 million an
  hour), $0.015 per million; 23,000 `jq` requests a second, $0.028 per million.
  In-process, the same `echo` costs about $0.003 per million.
- **Memory**: 2 MiB a VM, so memory allows tens of thousands of idle boxes per
  host. At the instance's price split evenly between CPU and memory, an idle
  box's VM costs about $0.00002 an hour.

One agent step's model call costs on the order of a cent, so a VM per request
adds about a millionth of that. Per request, the VM costs 2-4 times the CPU of
the in-process Shell, but the amounts are small either way.

## What a VM changes about trust

In Box the Shell runs in the trusted process, so its account of an effect (the
program it resolved, the path) is what policy judges. In a VM the Shell is
untrusted: a guest an attacker took over can describe effects falsely, or skip
asking. That is harmless for effects confined to the VM, which the reset undoes,
and it is the point of the design: a parser or interpreter bug no longer lands
in the trusted process and no longer outlives the request. Effects that reach
outside (host files, the network) must then be carried out by the host after its
own decision, as Box's egress gateway already does for network requests, not
merely approved for the guest to do.

## Limits of the prototype

- The doorbell is a stand-in for a real transport: a fixed address, no device
  tree node, `/dev/mem` and `/proc/self/pagemap` in the guest, 4 KiB messages
  (output is cut to 1,500 bytes per stream), and the vCPU thread blocks on the
  host socket. vsock is the obvious production path; in-place reset does not
  support it yet. This Firecracker build runs without a seccomp filter.
- One guest vCPU; Linux, not a unikernel. A unikernel would mostly shrink the
  memory each VM shares, which is already shared; the reset's cost is mostly
  vCPU and interrupt controller state, which a unikernel does not change.
- No Monty (Python) requests yet; Monty raises only `fs:*` decisions, which this
  prototype leaves out.
