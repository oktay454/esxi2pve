# Transfer engine

[English](architecture.md) | [Türkçe](architecture.tr.md)

The delta transfer engine applies selected logical regions of a frozen source disk chain to a local raw file or block device. QEMU decodes the disk format; Rust manages source reads, target writes, SHA-256 verification and durable verification records. Over SSHFS, QEMU performs the initial full copy and comparison. With SAN access, the VMDK chain is resolved natively and QEMU is not used (see [SAN source](#san-source)).

## Workflow

```text
Frozen source + validated descriptor/CID chain
    ↓
Split nonoverlapping logical ranges into chunks of at most 4 MiB
    ↓
Asynchronous reads over parallel NBD readers of the same frozen chain
    ↓
Data queue bounded by a shared memory budget
    ↓
Source SHA-256 → positional target write
    ↓
Group chunks whose writes have completed
    ↓
fsync → target readback → SHA-256 comparison
    ├─ Match → append verification records and fsync
    └─ Mismatch → reread source; does its original hash still match?
                      ├─ No → fail
                      └─ Yes → rewrite once, fsync, reread and verify
    ↓
Entire plan durably verified, no pending work → complete
```

The source event loop multiplexes nonblocking requests and replies over one or more NBD connections. Each connection belongs to a separate `qemu-nbd` process that exports the same read-only frozen chain; QEMU serializes VMDK reads inside one process, so parallel reads need separate processes. A new chunk goes to the reader with the fewest outstanding requests. Request handles map out-of-order replies to their correct offsets on each connection. Writer threads share the input queue; each chunk goes to one writer, which hashes the source data before its positional write. A separate persistence worker fsyncs each group, reads its chunks back and hashes them in parallel, and only then appends the group to the verification journal. Writers and readback workers each use up to half the CPU threads, at most 8, because SHA-256 is CPU bound. No additional async runtime is required.

These stages overlap across different groups. While a previous group is being verified, subsequent reads and writes to disjoint offsets can progress. Each range has one owner within a round. Disks and snapshot rounds complete in dependency order; different source generations are never concurrently applied to the same target offsets. Zero regions from the QEMU map are included in the plan.

## Limits and I/O balance

| Setting | Default |
|---|---:|
| Source read chunk | At most 4 MiB |
| Parallel source readers | 4; `--source-readers` accepts 1..16 |
| Initial outstanding reads | Reader count, at least 2; capped by the maximum |
| Maximum read depth (all readers) | 16; `--io-max-depth` accepts 1..64 |
| Data buffer budget | 128 MiB; `--io-memory-mib` accepts 16..1024 MiB |
| Persistence group | At most 64 MiB or 4096 chunks |
| Concurrent persistence per target | 1 |
| Source NBD read timeout | 120 seconds; configurable through the library |
| Readback | Direct I/O; `--verify-read direct` |

The writer also submits a partial group after 100 ms without another chunk. All writes belonging to a group must finish before its sync. Verification records are appended and synced after the whole group verifies. Directory entries for new journal files are also synced. Success and progress count only data with completed durable verification records.

The memory budget bounds outstanding source reads, replies and queued write payloads, and reserves space for readback and a retry within the same budget. Group metadata is separately bounded by chunk count. This option does not cap total process memory or the kernel page cache.

The balanced controller uses one-second windows of target write/readback latency, `fsync` duration, target device queue and Linux I/O pressure (PSI). A window is busy when the target write/readback p95 exceeds 100 ms, a group `fsync` p95 exceeds 1 s or the device queue exceeds 32. PSI covers the whole node, including this tool's own source and readback waits, so it marks a window busy only when target latency above 25 ms or a device queue above 8 corroborates it. Two consecutive busy windows halve the new-read depth and introduce a submission delay of 5–100 ms per 4 MiB; smaller chunks wait proportionally less. Writer backlog is already bounded by the memory budget; it blocks depth increases but does not throttle reads. After three suitable stable windows the controller first reduces that delay, then tries increasing depth by one. A depth trial that does not improve throughput by at least 5% is reverted. Active requests are allowed to finish; reductions restrict new submissions.

Local device statistics and PSI cannot reveal all workloads from other nodes sharing a SAN/storage system. Unavailable measurements are JSON `null`. This mechanism responds conservatively to observed pressure; it cannot guarantee zero latency impact on other VMs.

## Durability and readback

Default verification uses Linux `O_DIRECT` to bypass the kernel page cache. Safe Rust provides aligned buffers and supports sector-sized small chunks and disk tails. This read path is probed after target allocation and before source shutdown. Unsupported direct readback stops the operation without silently falling back.

Explicit `--verify-read buffered` uses normal readback and records a warning. Reads may be satisfied from the page cache. Both modes wait for `fsync` first; guarantees depend on the storage device's reported persistence behavior. Direct reads do not physically test power-loss behavior.

## Errors and controlled retries

A checksum mismatch retries only the affected chunk, once. The source is reread and checked against the original source hash. If the source changed, the expected hash is preserved and the operation fails. Otherwise the target is rewritten, synced and verified again. A second mismatch fails. Each disk/delta round permits at most three such retries; a fourth mismatch stops the operation. The first mismatch and retry outcome have separate durable records.

Device read/write errors, source-chain errors, full disks, permission errors and `fsync` errors are not automatically retried. Descriptor-chain fingerprints are compared before and after transfer. Do not modify the frozen chain using other tools during migration.

Errors stop new submissions. The function joins all local writer and verification workers before returning, leaving no unowned background target writes. Kernel-blocked I/O can delay that return. A timeout does not imply cancellation of underlying work. Job cleanup begins after a transfer-engine error, with diagnostic records retained.

## Final comparison

Chunk verification covers only the planned ranges. With `--final-compare` (snapshot-iterative, `--delta-engine qemu`), after the final delta and before the target is attached or started, every disk is compared byte by byte with the frozen final chain while the source is off. Each source reader gets one worker and one NBD connection; target reads use the same readback mode as the transfer. Any read error stops the comparison; incomplete coverage is never reported as a match.

Mismatched 4 MiB blocks are merged and written to `final-compare-N.json`. If they total at most 1% of the disk or 64 MiB, whichever is larger, they are rewritten through the transfer engine above (hash, `fsync`, readback, `final-repair-N.verified.jsonl`) and compared again. A larger mismatch or a second mismatch stops the operation without starting the target. Repairs are logged as warnings, recorded as `final-compare-repaired` resources and reported as `final_compare_repaired_bytes` in `state.json`. A repair means chunk verification missed a difference; investigate the source and storage. Chain fingerprints are checked before and after the comparison.

## Machine-readable records

Verification files such as `final-ranges-0.verified.jsonl` contain:

- `offset`, `length`, `sha256`: the verified logical range and original source hash.
- `attempt`: 0 for the initial transfer, 1 for a successful retry.
- `verification`: `direct` or `buffered`.

Sidecars use names such as `final-ranges-0.verified.metrics.jsonl` and `final-ranges-0.verified.retries.jsonl`. Metrics include planned/verified bytes, read requests, peak outstanding requests/buffer usage, depth, retries and stage durations. One-second records also contain local pressure, submission delay and received source bytes. Duration fields ending in `_us` are accumulated microseconds; overlapping reads mean these totals do not equal wall time. `elapsed_ms` is wall time.

These records do not implement automatic resume. Existing source snapshot chains are rejected at job start. The job's snapshots are left on ESXi and recorded by default; `--remove-snapshots` consolidates them during cleanup. No independent final full-disk hash scan runs automatically. Starting the target and confirming application health are separate checks.

## SAN source

```text
SSH to ESXi for VMX, descriptors, snapshots and power operations

Read-only dm-multipath LUNs on PVE
    → GPT/MBR partition and VMware LVM extent order
    → VMFS5/VMFS6 file and block mapping
    → Native VMDK chain resolution (VMFS/FLAT, VMFSSPARSE, SESPARSE)
    → One virtual disk over a private read-only NBD socket
    → Raw target, fsync, readback and verification record
```

`plan` matches each VMFS UUID, LUN identity, partition and extent order reported by ESXi. It also reads the VMware LVM volume identity, device table and physical coverage, and the VMFS UUID within the volume. Before changing a source access flag, it compares target LVM physical devices, ZFS pool devices, Btrfs members and locally visible filesystem devices against source WWIDs. Target storage with opaque physical backing is rejected in SAN mode. Newly allocated raw disks are checked again for source-LUN overlap before writing.

A node-local file lock protects each source WWID. The application records the map's `blockdev --getro` value before running `--setro`. For writable maps it checks open users with `dmsetup` and accepts unused `kpartx` partition mappings. `blockdev` acts on the open source device via its file descriptor. The reader rechecks map identity and read-only status during the job. After readers finish, the application uses `--setrw` or `--setro` as needed and verifies the original mode with `--getro`. It attempts restoration for every device independently.

VMFS source reads use `O_DIRECT` to bypass the PVE page cache. The Rust reader resolves file descriptors and allocation maps. VMDK extent sizes and descriptor contents are checked against the SSH view. The chain is then resolved natively: VMFSSPARSE (COWD) and SESPARSE grain directories and tables are read once, every reference is bounds-checked, and the layers are folded top to base into one sorted map whose entries point to a file offset or to zeros. An unallocated grain falls through to the layer below; SESPARSE zero and SCSI-UNMAP grains hide the layer below, as in QEMU's VMDK driver. The base must be a raw VMFS/FLAT extent. Unknown header values, a journal that still needs replay or references outside the file stop the job. SESPARSE `reserved1` may be 0 or 0x200; current ESXi writes 0x200 in frozen layers as well, and such chains were checked byte by byte against disks consolidated on ESXi.

The delta ranges are the map entries owned by the top layer (data or zero), the same rule as `depth=0` in a QEMU map. One private NBD server per step exports the map under the default export name; each source reader opens its own connection and reads go straight to the mapped VMFS blocks. The map is written to `LABEL-native-map-N.json`. After each step the descriptors, physical allocation fingerprint and a SHA-256 digest of the resolved map are computed again and must be unchanged. The NBD server waits for its workers to exit during shutdown. `--io-memory-mib` governs the logical transfer pipeline. The NBD server has separate buffers bounded by 4 MiB per request and its connection limit.

The native reader is checked in tests against QEMU on random VMFSSPARSE/SESPARSE chains and on VMFS5/VMFS6 images; QEMU is not used on the SAN path.

Supported SAN layouts are VMFS5/VMFS6 on GPT with 512- or 4096-byte logical sectors and on primary MBR partitions with 512-byte sectors. Supply all required NAA/EUI-based WWIDs for multi-LUN volumes and VM disks on multiple datastores. Supported VMDK formats include raw VMFS/FLAT extents and VMFSSPARSE and SESPARSE delta extents. VMFS-L, partial VMFS6 TBZ (to-be-zeroed) bitmaps and unrecognized layouts fail with an error.

VMFS6 can address a file in small logical blocks while storing it in large file blocks (LFBs). The reader uses the logical block size to select each pointer, computes the offset within the physical block from its address type, and resolves the next pointer at the next logical block boundary. When the file metadata reports a TBZ granularity equal to the logical block size, mask `0x01` makes only that logical block read as zero.

The file freeze and visibility of committed writes on the SAN depend on ESXi snapshot and graceful shutdown operations. Keep disk relocation, consolidation, expansion and LUN reconfiguration out of the migration window. Validate reads from a live datastore with a test VM on the same SAN and ESXi version before production use.
