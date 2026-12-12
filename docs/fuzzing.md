# Fuzzing

> [!WARNING]
>
> The fuzzing feature is not for production use. Binaries built with this
> feature must never be deployed to production.

Firecracker includes compile-time helpers for fuzz testing its internals via the
`fuzzing` feature flag.

## What it changes

Building with `--features fuzzing` alters several subsystems to make Firecracker
more amenable to fuzz testing:

- TCP Initial Sequence Numbers use a deterministic hardcoded value instead of
  the usual random ones, so network behavior is reproducible across runs.
- The balloon device processes the stats queue inline rather than relying on the
  timer-driven path, which is not available during fuzzing.

## Building

To build Firecracker with the fuzzing helpers enabled:

```bash
cargo build --features "fuzzing"
```

## Fuzz targets

`src/vmm/fuzz` is a [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate,
outside the Firecracker workspace, with these targets:

- `overlay`: differential fuzzing of the drive overlay behind in-place reset
  ([in-place-reset.md](snapshotting/in-place-reset.md)). Each input is a
  sequence of guest requests (writes, reads, discards, flushes) and reset
  operations (resets, some with a read in flight, new marks, and writing the
  drive out), run on a marked virtio-block device with the Sync or Async engine.
  Every read and written-out copy is checked against a model of the disk, and
  the backing file against the drive's contents at the last mark. The same check
  runs from a fixed seed in `src/vmm/tests/reset.rs`.

To run a target, with a nightly toolchain and `cargo-fuzz` installed:

```bash
cd src/vmm/fuzz
cargo +nightly fuzz run overlay -- -max_len=512
```

On aarch64, also set `RUSTFLAGS="-C link-arg=-lgcc -C link-arg=-lfdt"`. The
Async engine needs io_uring, which Docker's default seccomp profile refuses.
