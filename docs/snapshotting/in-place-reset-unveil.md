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
upheld it; its severity is the reviewers' median. Nothing here has been fixed
yet. No finding was rated high. The tests and the full report (one page per
finding) are in the run directory, `unveil-runs/fc-reset/`, outside this
repository.

## Agent-confirmed, medium

- **A failed mark leaves a started overlay** (R7). *Fixed:* the state is saved before
  any drive changes, a failure after that ends every overlay (writing it into
  the backing file) and leaves no mark, and manual dirty-log mode is enabled
  after the overlays start. `mark_reset_point` drops the
  previous mark and starts the drives' overlays one by one before the steps that
  can fail. If a later drive's overlay cannot start, the earlier drives keep an
  overlay that no mark names; on a re-mark the old overlay has already been
  merged into the backing file. The same root cause leaves KVM's manual
  dirty-log mode on after a refused `hot_pages` mark (low; documented as
  one-way, but not for a refused mark).
- **A retried reset returns Ok with memory not at the mark** (R1, R7). *Fixed:*
  a failed reset puts the pages it took back into the tracking.
  `reset_memory` consumes the dirty-page tracking before the steps that can
  fail. R7 allows resetting again after a failed reset, but the retry no longer
  sees the pages the guest wrote, and leaves them as they were.
- **A guest device reset with a read in flight loses memory restoration** (R1,
  R3). The block device's reset drains io_uring with `drain(true)` and drops the
  completions without marking the guest pages the kernel wrote as dirty, so the
  next reset to the mark does not put them back. *Fixed:* the device reset
  waits for the I/O in flight with `drain_for_reset`, which marks the pages.
- **A reset that will be refused restores memory first** (R7). *Fixed:* a
  read-only check of the devices and drives runs before the drain. `reset_paused`
  drains I/O and restores guest memory before it checks that each drive and
  device can be reset (for example a drive the guest reset after the mark). The
  reset then fails with memory already at the mark. A mark-side variant (a drive
  path changed after the mark) was judged covered by R7's "fails part way"
  clause; the guest-driven variant was not.
- **`PATCH /drives` with a new `path_on_host` drops the overlay of a marked
  drive** (R2). *Fixed:* the request is refused while the drive is marked. The update is accepted while a mark exists; later guest writes
  go to the new file and a reset cannot return the drive to the mark.
- **A snapshot after a failed first mark misses acknowledged writes** (R4).
  *Fixed:* the check looks at each drive's overlay, not at the mark.
  `create_snapshot` checks drives for unsaved overlay bytes only when a reset
  point exists, so a drive with an overlay but no mark is snapshotted without
  them.

## Agent-confirmed, low

- **No guard against resuming a partly reset microVM** (R7). *Fixed:* `Resume`
  and `resume_vm` are refused after a reset failed part way, until a reset
  succeeds or the microVM is marked again. R7 says such a VM
  must not be resumed; nothing stops `Resume`.
- **Block runtime state outside the queue is not restored** (R3, R6): the
  completion eventfd keeps the discarded timeline's count (an interrupt after
  the reset when the guest has not negotiated `EVENT_IDX`), and the rate
  limiter's tokens and `is_blocked` are not reset, so a request served at the
  mark can be throttled after the reset. *Fixed:* the reset clears the
  eventfd and puts the rate limiter's buckets back (`restore_in_place`, same
  timer fd, disarmed). A limiter that was blocked at the mark is restored
  unblocked, since the saved state does not record it.
- **vCPU fan-out replies are not matched to requests**: `pause_vcpus`,
  `resume_vcpus` and `reset_vcpus` return at the first unexpected reply and a
  reply that arrives after `recv_timeout` stays queued, so a later command reads
  a stale answer. **Fixed:** every vCPU's reply is read for each fan-out, and
  replies left over from an earlier command are dropped before a new one.
- **A mark taken inside the arch-timer handler is not restored**: KVM ignores
  the write of the timer interrupt's active bit. Not fixed: a design choice
  (spec A5), see the fix report.
- **GIC redistributor LPI state**: `PROPBASER` and `PENDBASER` are restored with
  writes KVM ignores once LPIs are enabled (on kernel 6.18 `EnableLPIs` itself
  is cleared). **Fixed:** `EnableLPIs` is cleared before the bases are written;
  the saved `GICR_CTLR` is restored last.
- **The async engine marks a chunk dirty when a write is submitted**, and a
  failed write leaves the chunk reading zeros or stale bytes (R2). *Fixed:*
  the chunks are marked when the write completes successfully.
- **`update_file` on an async drive drops in-flight requests** without
  completing them. This predates the reset feature (7df135919). *Fixed:* the
  update finishes them into the used ring first, as a snapshot does.

## Not confirmed

- A reset refused for a re-pathed drive has already restored memory: judged
  documented by R7 ("fails part way").
- Backlogged vsock host connections survive a reset: R5 says the device keeps
  accepting host connections.
- A failed vCPU reinit leaves a secondary vCPU powered off: documented by R7.
- Each vCPU thread writes its saved counter in parallel, so the VM's counter
  offset after a reset depends on which thread writes last: the spec promises
  only that the counters go back, and the test exaggerated the skew between the
  saved counters (the real skew is a few thousand ticks).
- GICv2 hosts are not refused (model only; this host cannot create a GICv2).

## Held under bounded checking

Re-marking with async writes in flight is safe (the mark drains the ring before
starting the overlay), and kicking vCPUs during a reset had no violation.
