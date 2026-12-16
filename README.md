# esxi2pve

[English](README.md) | [Türkçe](README.tr.md)

A command-line tool for migrating virtual machines from VMware ESXi to Proxmox VE. It supports four migration methods, persistent logs, verified disk transfers and Turkish/English messages. Written in Rust and powered by `libesxi2pve`.

## Language selection

Turkish and English are supported. The first nonempty value is used, in this order:

1. `ESXI2PVE_LANG` — an explicit override for this application.
2. `LC_ALL`
3. `LC_MESSAGES`
4. `LANG`

`tr`, `tr_TR.UTF-8` and `tr-TR` select Turkish. English locales, `C`/`POSIX`, unsupported languages and an unset environment select English. Empty values are skipped. No installed system locale or translation package is required.

```console
ESXI2PVE_LANG=tr esxi2pve --help
ESXI2PVE_LANG=en esxi2pve --help
LANG=tr_TR.UTF-8 esxi2pve --help
```

Higher-priority variables still take precedence in the last example. Interactive confirmation requires `EVET` in Turkish and `YES` in English. Each prompt allows three attempts, including the first. `--yes` accepts both prompts in either language. Help, application errors, descriptive log messages and `RECOVERY.txt` use the selected language. Commands, options, JSON keys, phase identifiers and filenames remain stable. State and event records include `language: "tr"` or `"en"`. Existing records are not translated retroactively. Raw SSH/QEMU/PVE and operating-system output is preserved.

## Building from source

The repository contains two packages in one Cargo workspace:

```text
esxi2pve/
├── Cargo.toml
├── Cargo.lock
├── crates/
│   ├── libesxi2pve/   migration library
│   └── esxi2pve/      command-line application
└── README.md
```

```console
cd esxi2pve
cargo build --offline --release
./target/release/esxi2pve --help
```

For amd64 (`x86_64-unknown-linux-gnu`), `.cargo/config.toml` enables `-C target-feature=+crt-static` to produce a glibc-based static position-independent executable (static PIE). The build requires Rust 1.89 or newer, a linker and static glibc archives, normally provided by `libc6-dev` on Debian. Other targets require their own build configuration.

Run Cargo from the repository root so it reads `.cargo/config.toml`. When building from elsewhere with `--manifest-path`, also pass the repository configuration using `--config`. To inspect static linking, use `file` and `readelf`: the binary should report `static-pie linked` with neither an ELF interpreter (`INTERP`) nor shared-library dependencies (`NEEDED`).

Deploy the resulting `esxi2pve` binary to the target PVE node. No Rust runtime or separate Rust library file is required. External SSH/QEMU/PVE tools must still be available on the target. Both packages share the root lock file, build configuration and release profile. The default package is the CLI; use `--workspace` for both packages or `-p libesxi2pve` to select the library.

Bash completion can be loaded into the current shell, or installed system-wide with the Debian `bash-completion` package:

```console
source <(esxi2pve completion bash)
esxi2pve completion bash > /etc/bash_completion.d/esxi2pve
```

Fixed values, options and directories are completed. On PVE, `--storage`, `--bridge` and `--san-lun` are suggested from `pvesm status`, Linux bridges and dm-multipath WWIDs.

## Requirements

Run as root on the target PVE node, with an unused VMID, active storage and a Linux bridge.

Common local tools are `ssh`, `qemu-img`, `qemu-nbd`, `qm`, `pvesm` and `kill`. `migrate` also uses PVE's `pvenode` to check tasks associated with the target. SSHFS access also uses `sshfs`, `fusermount3` and `findmnt`. SAN access uses `pvs` from `lvm2`, `findmnt`, `zpool` or `btrfs` according to the target type. Only the needed target settings are read from `/etc/pve/storage.cfg`; that configuration is not copied into logs. Use PVE's QEMU tools from `pve-qemu-kvm` and the SSH client from `openssh-client`. Missing tools are reported at startup.

ESXi needs SSH, `vim-cmd`, `vmkfstools`, `esxcli`, `readlink`, `stat`, `dd` and `sha256sum`. Live Clone computes block hashes using `dd | sha256sum` in ESXi's built-in shell. The operation fails if that shell does not support `pipefail`.

The SSH host key must already be verified and present in `known_hosts`. `StrictHostKeyChecking=yes` is enforced; unknown host keys are not accepted automatically. Existing key/ssh-agent authentication is tried first. If it fails, OpenSSH prompts for a password on a real terminal. The password is never put in arguments, environment variables or logs. `--known-hosts` and `--ssh-key` take absolute paths.

## Plan first

The IP addresses, IDs and storage names below are examples:

```console
esxi2pve plan --method snapshot-iterative \
	--esxi 192.0.2.10 --esxi-vmid 12 --vmid 212 \
	--storage local-lvm --bridge vmbr0 --iterations 0
```

The plan performs actual ESXi/PVE discovery, keeps logs and validates the selected read-only source access. With the default access, it unmounts SSHFS/SFTP at the end of the plan. It only queries the source and target VMs. `--mode` is an alias for `--method`, and `snapshot-delta` is an alias for `snapshot-iterative`.

## Base copy followed by the final delta only

```console
esxi2pve migrate --method snapshot-iterative \
	--esxi 192.0.2.10 --esxi-vmid 12 --vmid 212 \
	--storage local-lvm --bridge vmbr0 --iterations 0 \
	--start --health-tcp 192.0.2.30:443
```

Sequence:

1. Acquire the local target VMID lock, inspect the source and validate the selected read-only source access. After operator confirmation, acquire the source lock and recheck source hardware.
2. Create the target VM powered off with a `migrate` lock and allocate new raw disks.
3. Request a snapshot with `vim-cmd vmsvc/snapshot.create VMID NAME DESCRIPTION 0 1`: no memory snapshot, guest filesystem quiescing requested. Verify its ID and that every disk switched to a new descriptor.
4. Clone the frozen base using `vmkfstools -i ... -d thin`. Transfer it with `qemu-img convert -n` and perform a full `qemu-img compare`. Local SHA-256 block hashes are recorded only when the clone delta engine needs them as a baseline (`live-clone` or `--delta-engine clone`). Remove only the verified temporary clone. The source VM remains running during this stage.
5. After cutover confirmation, request graceful shutdown with `vim-cmd vmsvc/power.shutdown VMID` and poll its power state. No forced power-off or reset is used.
6. Validate the final snapshot descriptor's parent/CID chain. Use `qemu-img map` to select logical ranges containing data or explicit zeros in the top layer.
7. Export the decoded chain through several independent `qemu-nbd --read-only` processes (`--source-readers`, default 4). QEMU serializes VMDK reads inside one process, so parallel reads need separate processes. The Rust NBD client distributes the logical ranges across them, giving each chunk one reader and one write owner. It asynchronously reads those ranges and writes to the same guest offsets on the target. Batches of at most 64MiB are fsynced and read back for SHA-256 verification. The separate verification journal is also synced.
8. Attach the disks and verify again that the source is powered off. With `--start`, boot the target and check service readiness.
9. Close source disk readers and release the source lock. This job's ESXi snapshots are kept by default; with `--remove-snapshots` they are consolidated and removed.

By default the final delta stage does not scan the whole disk. Consistency relies on the initial full comparison, ordered parent/CID links, and verified readback of applied deltas. Chunk verification covers only planned ranges; a region missing from the delta map would not be detected. Correct application shutdown is also necessary.

`--final-compare` (snapshot-iterative with `--delta-engine qemu`) adds an independent full-disk comparison after the final delta, while the source is off and before the target is attached or started. The frozen final chain and the target are read in parallel and compared byte by byte. Mismatched 4 MiB blocks are listed in `final-compare-N.json`, rewritten through the same verified transfer engine (`final-repair-N.verified.jsonl`) and compared again. Repair is limited to 1% of the disk or 64 MiB, whichever is larger; a larger mismatch or a second mismatch stops the operation. Any repair is reported as a warning and in `state.json` as `final_compare_repaired_bytes`, because it means chunk verification missed a difference. The comparison reads the whole disk during downtime.

`--iterations 0` disables online delta rounds. The default six rounds take additional snapshots while the source runs, applying each newly frozen previous layer in order. Cutover begins once an iteration is below the default 64MiB convergence threshold. Without convergence, the final delta can be large.

The terminal shows completed and total data and average throughput for each disk and copy stage. Full-copy amounts are estimates derived from the QEMU disk map and reported percentage. Mirroring uses PVE's reported amounts and delta transfer counts durably verified bytes. These figures do not measure network traffic. Full comparison and SHA-256 scans run as separate steps after the copy.

## SAN source access over Fibre Channel

`--source-backend san` is available with `snapshot-iterative` and `--delta-engine qemu`. ESXi management runs over SSH. VMDK data for the frozen base clone and successive delta layers is read from FC devices on the PVE node. The Rust reader reads VMFS5/VMFS6 directly and resolves the VMDK chain itself without QEMU: it reads the grain directories and tables of VMFSSPARSE and SESPARSE layers, builds one map of the virtual disk and serves it over a private Unix NBD socket. The full copy, delta ranges and `--final-compare` all read this map; unchanged base regions are read in large blocks instead of one grain at a time. The full copy uses the same chunk-verified transfer engine as deltas. The resolved map is written to `LABEL-native-map-N.json` in the job directory, and the chain fingerprint and map digest are checked again after each step.

The ESXi datastore LUNs must be visible on PVE as existing `dm-multipath` maps. Use the NAA/EUI-based WWIDs shown by `multipath -ll` and pass one `--san-lun` for each LUN required by all the VM's disks. The VMFS UUID, partition number and extent order are discovered from on-disk metadata and checked against ESXi. Target storage is checked against source LUNs before changing their access flags and again after each target disk is created. Local LVM/LVM-thin, ZFS, Btrfs and local filesystems with visible backing block devices can be inspected. Network storage and target types with opaque physical backing are rejected because separation cannot be verified. Thick LVM storage on a separate LUN is also a target option.

Both `plan` and `migrate` record each matched source device's original `ro` flag with `blockdev --getro`. For a writable map, the application checks for local PVE users with `dmsetup` before switching it with `blockdev --setro`. One job at a time may use a given WWID on the node. On normal success or error exits, the application restores and verifies each device's original flag. The flag applies to the main dm-multipath device on PVE. VMFS file access is read-only through partition offsets.

```console
esxi2pve plan --method snapshot-iterative --source-backend san \
	--san-lun 3600000000000000000000000000000a1 \
	--san-lun 3600000000000000000000000000000a2 \
	--esxi 192.0.2.10 --esxi-vmid 12 --vmid 212 \
	--storage local-lvm --bridge vmbr0
```

Review the plan output and `san-extent` entries in `resources.jsonl`, then use `migrate` with the same options for a transfer. A mismatch, read error or verification failure stops the job. Qualify SAN access with a test VM on your FC, ESXi and PVE setup before production use. [SAN read path and supported layouts](docs/architecture.md#san-source).

The `san-ro-initial` and `san-ro-restored` entries in `resources.jsonl` record the WWID, map path and `ro` flag. After a forced process termination, check current device modes for any map without a verified restoration entry.

## Delta transfer engine

Source reads, target writes and durable verification overlap in a bounded pipeline. The balanced I/O controller adjusts outstanding source requests according to observed target latency and pressure. Defaults are chunks of at most 4 MiB, 4 parallel source readers, an initial depth equal to the reader count, maximum depth 16 and a 128 MiB data buffer budget.

Use options such as `--source-readers 8 --io-max-depth 8 --io-memory-mib 64` to set explicit limits. Readback after persistence uses `O_DIRECT` by default, with support checked before transfer. Explicit `--verify-read buffered` permits page-cache readback and records a warning. A checksum mismatch retransfers only the affected chunk once; its reread source hash must match the original. A second mismatch, device error or sync failure stops the operation.

Workflow, control limits, failure behavior and metric files: [Transfer engine](docs/architecture.md).

## Other migration methods

| Method | Sequence | Downtime and verification |
|---|---|---|
| `offline` | Graceful shutdown → full copy → full compare → configure target | Downtime covers the entire transfer; simplest workflow |
| `live-clone` | Snapshot → copy frozen clone → graceful shutdown → clone final chain → compare 64MiB SHA-256 blocks → apply changed blocks over NBD | Final cloning and complete hash scans are part of downtime |
| `snapshot-iterative` | Frozen base clone → optional online delta rounds → graceful shutdown → final logical delta | Aims for short downtime when the final delta is small; no fixed-time guarantee |
| `live-mirror` | Graceful shutdown → boot from remote read-only disk with a local qcow2 write layer → check service → live `qm move-disk` → verify QMP and persistent configuration | Boot depends on remote I/O and network speed; time until first readiness is reported |

For Offline or Live Clone, change `--method` in the example and omit `--iterations`.

Snapshot mode also offers an explicit `--delta-engine clone`: instead of a logical map, clone each frozen chain on ESXi and compare hash blocks. This costs more space, scans and time. Errors never trigger an automatic switch to this engine.

## Live Mirror

```console
esxi2pve migrate --method live-mirror \
	--esxi 192.0.2.10 --esxi-vmid 12 --vmid 212 \
	--storage local-lvm --staging-storage local \
	--start --health-tcp 192.0.2.30:443 --mirror-mib 64
```

Staging must be a different `dir` storage on an actual local ext2/3/4, XFS, Btrfs or ZFS filesystem. Free space for the full virtual disk capacity plus 2GiB is required: an overlay can fill completely in the worst case. Each remote disk is sampled using 64 random 4KiB reads and 16MiB of sequential reads. Defaults are a 25ms p95 limit and 20MiB/s sequential minimum. This sample is not a sustained-performance guarantee. A failing sample prevents target startup.

Guest writes go to the local qcow2 layer. Service readiness is checked before starting bulk mirroring. PVE's `qm move-disk --format raw --delete 0 --bwlimit ...` manages QMP mirroring/pivot and persistent VM configuration together. Bandwidth is capped at the smaller of the requested rate and half the measured sequential rate. MiB/s is converted to KiB/s for PVE. There is no fallback to live `dd` or `qemu-img convert -U` on failure.

Verify the persistent PVE disk path, active QMP device ID, raw format, absence of backing storage, and completion of block jobs. Check the service a second time, then write `mirror-local.verified`. The unused staging overlay is retained because of `--delete 0`; inspect it before removing it.

**If cleanup cannot delete a failed Live Mirror target, NBD/SSHFS processes and the local overlay can still back its disks. Inspect `RECOVERY.txt` and the QMP/PVE disk configuration.**

## Services and hardware

Without `--start`, the verified target is left powered off; the service outage is not marked as ended. Live Mirror requires `--start`. The CLI's `--health-tcp IP:PORT` tests only TCP connectivity: specify the target VM's address and port. Application-specific verification, such as a database query, can be implemented using the library's `with_health_check` Rust callback. First readiness is recorded once; continuous availability throughout mirroring is not claimed.

PVSCSI/LSI controllers map to corresponding PVE SCSI models. Other cases require explicit `--disk-bus`/`--scsihw`. BIOS/EFI and Secure Boot state are mapped. Source NVRAM, custom Secure Boot keys and TPM state are not transferred. Guests using custom keys or boot entries may need preparation. The tool does not inject guest drivers or repair bootloaders. The first sorted data disk is assumed to be the boot disk. Separate VMX snapshot and data-disk directories may cause this version to stop at chain validation.

Limits: 1..6 disks, at most one NIC. Existing snapshot chains, RDM, independent/shared disks or shared SCSI buses, encryption, vTPM and PCI passthrough are rejected. Raw-writing targets must be local files or block devices. Ceph requires krbd mapping for raw methods; librbd URIs are not mapped or written implicitly. PVE's live move may support other storage types, but Ceph has not been tested end to end.

Before snapshots, check 16GiB of free reserve per datastore. Before each clone, require the full virtual disk size plus 16GiB. The fixed reserve can still be exhausted by writes, so monitor datastore usage during migration. This check does not reserve space continuously.

## Persistent logs and recovery

```text
/var/log/esxi2pve/JOB.jsonl
/var/lib/esxi2pve/JOB/
  state.json                   atomically written phase and state
  RECOVERY.txt                 recovery notes in the job language
  resources.jsonl              snapshot/clone/volume/NBD and QMP inventory
  commands/000001.argv.json    exact argument array
  commands/000001.stdout       output written while the command runs
  commands/000001.stderr       errors and progress written while it runs
  commands/000001.result.json  exit code and timeout status
  target-0.sha256.pending      checksum progress during scanning
  final-ranges-0.verified.jsonl fsynced delta verification records
  final-compare-0.json         mismatched ranges of --final-compare
  final-repair-0.verified.jsonl verification records of repaired ranges
```

Times use Unix epoch seconds. `source_connection`, `source_inspection`, `source_mount`, `source_lock` and `target_creation` are separate phases. The last eight lines/8KiB of failed-command stderr are included in the error message; the full file is preserved. `RECOVERY.txt` records attempted and confirmed creation, startup, shutdown and mounting. Live Mirror dependency warnings are shown only for that method after startup without verified independence. Files use mode 0600 and new private directories use 0700. SSH password prompts are not redirected to logs. `target_create_attempted` and `target_start_attempted` are written before their respective commands.

```console
esxi2pve status /var/lib/esxi2pve/JOB
```

This reads saved `state.json`; it does not query a live VM or confirm that the job is still running. For long QEMU operations, inspect the corresponding `.stderr`; local hash scans update `.sha256.pending` and the event log. Delta verification records are synced batch by batch. There is no automatic log rotation or retention policy; archive logs only after the job finishes.

After a successful or failed transfer, the application releases the `.esxi2pve.lock` acquired by the job. By default it leaves its own snapshots on ESXi, writes their names and IDs to `resources.jsonl` as `snapshot-kept` and notes them in `RECOVERY.txt`. Consolidate them on ESXi before starting another snapshot job for the same source; a new job rejects an existing snapshot chain. With `--remove-snapshots`, it consolidates and removes its own snapshots by ID with `vim-cmd vmsvc/snapshot.remove`, newest first, waits for ESXi tasks to finish and verifies removal. The source VM stays in place. `resources.jsonl` records any partial source clones.

On transfer failure, the application checks the job ID in the PVE target description, releases its `migrate` lock with `qm unlock`, stops a running target, and deletes it with `qm destroy`. Writes made after target startup are also discarded. Only confirmed allocations from this job are cleaned up among unreferenced volumes. A cleanup error does not interrupt other independent steps. A verified target is retained if only cleanup fails. `transfer_verified`, `target_destroyed`, `remove_snapshots`, `snapshots_cleaned` and `cleanup_errors` in `state.json` report the outcome.

The source lock is cooperative. Keep concurrent snapshot, disk and hardware changes out of the migration window. After SIGTERM/SIGKILL or a power failure, inspect the cleanup status in `RECOVERY.txt` and the command records. The application does not restart the source or resume an earlier job.

## Compatibility

Disk layout, guest drivers, firmware and storage affect migration compatibility. VMFS/SEsparse, VMware Tools quiescing, guest boot, PVE live disk moves and Ceph require validation for the specific source and target configuration. Qualify the complete migration and application health checks with a test VM before production use. Automated disk and workflow tests do not establish end-to-end compatibility with every ESXi/PVE environment.

## Troubleshooting

`read: Connection reset by peer` can indicate an SSH/SFTP failure. Confirm that ESXi provides SFTP, that the SSH host key is verified, and that the configured account can read the VM directory. Inspect the failed command's `.stderr` and `RECOVERY.txt`.

If cleanup is incomplete, use `RECOVERY.txt`, `state.json` and the command results to see which steps finished. An existing source lock may belong to an earlier or concurrent job. Verify that its owning job and dependent ESXi/PVE operations have finished before removing the unused empty lock directory with `rmdir`.

## Packages and crates.io

Both packages are published separately from this repository: `libesxi2pve` is the library and `esxi2pve` is the CLI. The CLI uses a local path and a version requirement for the library; published packages resolve the version from crates.io.

Run checks and create local package archives from the repository root:

```console
cargo test --offline --workspace --all-targets
cargo clippy --offline --workspace --all-targets -- -D warnings
cargo package --workspace --allow-dirty
```

Publish the library first and wait for it to become available before publishing the CLI:

```console
cargo publish -p libesxi2pve --dry-run
cargo publish -p libesxi2pve
cargo publish -p esxi2pve --dry-run
cargo publish -p esxi2pve
```

Publishing requires a crates.io account, authentication and ownership of the package names. A Git push does not publish crates. Inspect each archive before publishing; source files, both READMEs, the license and CLI translation resources are included.

After publication, install with `cargo install esxi2pve --locked`. For a static amd64 GNU build, use `RUSTFLAGS="-C target-feature=+crt-static" cargo install esxi2pve --locked --target x86_64-unknown-linux-gnu`; Cargo installation does not inherit this repository's `.cargo/config.toml`. External PVE/SSH/QEMU tools remain required.

## Development guidance

[AGENTS.md](AGENTS.md) is the shared guide for AI-assisted development. Tools supporting AGENTS.md can also load the scoped [library](crates/libesxi2pve/AGENTS.md) and [CLI](crates/esxi2pve/AGENTS.md) instructions according to the working location. The guide defines architecture boundaries, code style, data consistency, language/output compatibility and verification commands. With other tools, include these files in the working context.

## License

Licensed under GNU GPL version 3 or any later version (`GPL-3.0-or-later`). See [LICENSE](LICENSE).

## Job names and terminal output

Job directories use a UTC start time and VM IDs, for example:

```text
/var/lib/esxi2pve/2026-10-24T103000.123456789Z_esxi-72_pve-108281_p3832933/
```

The date/time is UTC (Z), followed by the source ESXi VMID and target PVE VMID. Names are independent of the selected language. Nine-digit nanoseconds and the process ID (PID) are always present; the format is fixed. Directories are allocated exclusively; an existing name is an error. Existing jobs are not renamed or overwritten. The event log uses the same job name with a .jsonl suffix. The source host and all job metadata remain available in state.json.

Terminal messages use the PVE node's local time with a UTC offset, localized phase/level labels, concise command descriptions and elapsed command durations. Progress percentages are shown at most once every two seconds, plus the first and last record. --verbose shows full command arguments, command result paths and every progress event.

GNU date from Debian coreutils resolves the system timezone or TZ; the offset is cached for the current minute. If date is unavailable or fails, terminal timestamps explicitly fall back to UTC (Z). Formatting does not invoke a process for every event.

JSONL event fields, raw phase identifiers, epoch timestamps and commands/*.argv.json, stdout, stderr and result.json files retain their formats and complete records. Display throttling never drops persistent progress records. Terminal messages go to stderr. Final and status results are human-readable on a terminal; --json forces JSON, and redirected/piped stdout automatically remains JSON. status can read both old and new job directories and reports saved state, not live VM status.
