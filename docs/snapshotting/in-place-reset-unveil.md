# In-place reset: Unveil findings

An Unveil run (concurrency analysis, 4 targets) checked the in-place reset code
at commit 19e7e0d96 against the properties in
[in-place-reset-spec.md](in-place-reset-spec.md). It modelled the mark and
overlay lifecycle, the phases of a reset, block and vsock state at a reset, and
the vCPU and GIC reset in Lean 4 with Veil, ran bounded model checks, and turned
each counterexample into a test on the real code. Three independent reviewers
then judged each finding: does the test fail for the right reason, is the
behaviour intended, and can a user reach it.

Labels: a finding is **agent-confirmed** when a majority of the three reviewers
upheld it; its severity is the reviewers' median. No finding was rated high.
Every agent-confirmed finding but one is fixed, each with a regression test
adapted from its reproduction. The full report (one page per finding) is in the
run directory, `unveil-runs/fc-reset/`, outside this repository.

## Agent-confirmed, medium

- **A failed mark left a started overlay** (R7). `mark_reset_point` dropped the
  previous mark and started the drives' overlays one by one before steps that
  can fail, so a failure left earlier drives with an overlay no mark names.
  *Fixed:* the state is saved before any drive changes; a failure after that
  ends every overlay (writing it into its backing file) and leaves no mark.
- **A retried reset returned Ok with memory not at the mark** (R1, R7).
  `reset_memory` consumed the dirty-page tracking before steps that can fail, so
  the retry R7 allows no longer saw the pages the guest wrote. *Fixed:* a failed
  reset puts the pages it took back into the tracking.
- **A guest device reset with a read in flight lost memory restoration** (R1,
  R3). The block device's reset dropped the io_uring completions without marking
  the guest pages the kernel wrote as dirty. *Fixed:* the device reset waits for
  the I/O in flight with `drain_for_reset`, which marks them.
- **A reset that would be refused restored memory first** (R7). `reset_paused`
  drained I/O and restored guest memory before checking that each drive and
  device can be reset. *Fixed:* a read-only check of drives and devices (marked,
  overlaid, same backing file, still active) runs before anything changes, and a
  refused reset leaves the microVM as it was. A drive the guest reset after the
  mark therefore refuses the reset until the microVM is marked again.
- **`PATCH /drives` with a new `path_on_host` dropped the overlay of a marked
  drive** (R2), so a reset could not return the drive to the mark. *Fixed:* the
  request is refused while the drive is marked.
- **A snapshot after a failed first mark missed acknowledged writes** (R4):
  `create_snapshot` looked for unsaved overlay bytes only when a reset point
  existed. *Fixed:* it looks at each drive's overlay.

## Agent-confirmed, low

- **KVM's manual dirty-log mode stayed on after a refused `hot_pages` mark**.
  *Fixed:* it is enabled after the overlays start, with the mark's other
  fallible steps done first.
- **Nothing stopped resuming a partly reset microVM** (R7). *Fixed:* `Resume`
  and `resume_vm` are refused after a reset failed part way, until a reset
  succeeds or the microVM is marked again.
- **Block runtime state outside the queue was not restored** (R3, R6): the
  completion eventfd kept the discarded timeline's count, and the rate limiter's
  tokens were not reset. *Fixed:* the reset clears the eventfd and puts the rate
  limiter's buckets back (same timer fd, disarmed). A limiter blocked at the
  mark is restored unblocked, since the saved state does not record it.
- **vCPU fan-out replies were not matched to requests**: `pause_vcpus`,
  `resume_vcpus` and `reset_vcpus` returned at the first unexpected reply, and a
  reply arriving after `recv_timeout` stayed queued for the next command.
  *Fixed:* every vCPU's reply is read for each fan-out, and replies left from an
  earlier command are dropped first (an `Exited` reply's code is kept for the
  exit handler).
- **GIC redistributor LPI state**: `PROPBASER` and `PENDBASER` were restored
  with writes KVM ignores while LPIs are enabled. *Fixed:* `EnableLPIs` is
  cleared before the bases are written; the saved `GICR_CTLR` is restored last.
- **The async engine marked a chunk dirty when a write was submitted**, so a
  failed write left the chunk reading zeros or stale bytes (R2). *Fixed:* the
  chunks are marked when the write completes successfully.
- **`update_file` on an async drive dropped in-flight requests** without
  completing them. This predates the reset feature (7df135919). *Fixed:* the
  update finishes them into the used ring first, as a snapshot does.
- **A mark taken inside the arch-timer interrupt handler is not restored**: KVM
  ignores a write of the timer interrupt's active bit, so the reset re-inits the
  vCPU (A5) and the guest's handler state and the GIC disagree. **Open:** fixing
  it means refusing such a mark, retrying it, or keeping the known gap.

## Not confirmed

- A reset refused for a re-pathed drive had already restored memory: judged
  documented by R7 ("fails part way"). The read-only check above now refuses it
  before anything changes.
- Backlogged vsock host connections survive a reset: R5 says the device keeps
  accepting host connections.
- A failed vCPU reinit leaves a secondary vCPU powered off: documented by R7;
  `Resume` is now refused after it.
- Each vCPU thread writes its saved counter in parallel, so the VM's counter
  offset after a reset depends on which thread writes last: the spec promises
  only that the counters go back, and the test exaggerated the skew.
- GICv2 hosts are not refused (model only; this host cannot create a GICv2).

## Held under bounded checking

Re-marking with async writes in flight is safe (the mark drains the ring before
starting the overlay), and kicking vCPUs during a reset had no violation.
