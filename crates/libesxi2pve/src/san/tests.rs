use super::*;
use crate::{
	disk,
	process::{CommandOutput, CommandSpec},
	transfer,
};
use std::{
	fs::{self, File},
	os::unix::fs::FileExt,
	path::PathBuf,
	process::{Child, Command, Stdio},
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DEV: &str = "600000000000000000000000000000a1";
const WWID: &str = "3600000000000000000000000000000a1";
const SECOND_WWID: &str = "3600000000000000000000000000000a2";
const UUID: &str = "68620000-00000000-0000-001122334455";
const MIB: u64 = 1024 * 1024;
const SIZE: u64 = 8 * MIB;
const LFB: u64 = 512 * MIB;

struct Temp(PathBuf);
impl Temp {
	fn new() -> Self {
		let nonce = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap()
			.as_nanos() as u32;
		let root = Path::new(env!("CARGO_MANIFEST_DIR"))
			.join("../..")
			.canonicalize()
			.unwrap();
		let dir = root
			.join(".t")
			.join(format!("san-{}-{nonce:x}", std::process::id()));
		fs::create_dir_all(&dir).unwrap();
		Self(dir)
	}
}
impl Drop for Temp {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

struct FakeBlockdev {
	state: BTreeMap<String, bool>,
	setro_error: Option<String>,
	setrw_error: Option<String>,
	changes: Vec<(String, bool)>,
}
impl CommandExecutor for FakeBlockdev {
	fn execute(
		&mut self,
		spec: &CommandSpec,
		stdout: &Path,
		stderr: &Path,
	) -> Result<CommandOutput> {
		assert_eq!(spec.program, "blockdev");
		let path = fs::read_link(&spec.args[1])?;
		let wwid = path.file_name().unwrap().to_str().unwrap();
		let mode = self.state.get_mut(wwid).unwrap();
		let mut code = 0;
		let output = match spec.args[0].as_str() {
			"--getro" => {
				if *mode {
					"1\n"
				} else {
					"0\n"
				}
			}
			"--setro" => {
				self.changes.push((wwid.into(), true));
				*mode = true;
				if self.setro_error.as_deref() == Some(wwid) {
					code = 1;
				}
				""
			}
			"--setrw" => {
				self.changes.push((wwid.into(), false));
				if self.setrw_error.as_deref() == Some(wwid) {
					code = 1;
				} else {
					*mode = false;
				}
				""
			}
			other => panic!("unexpected blockdev option {other}"),
		};
		process::write_private(stdout, output)?;
		process::write_private(
			stderr,
			if code == 0 {
				""
			} else {
				"injected blockdev failure"
			},
		)?;
		Ok(CommandOutput {
			code,
			timed_out: false,
		})
	}
}

fn mode_fixture(root: &Path, initial: [(&str, bool); 2]) -> (San, Journal<FakeBlockdev>) {
	let locks = lock_devices(&root.join("locks"), initial.map(|(wwid, _)| wwid)).unwrap();
	fs::create_dir_all(root).unwrap();
	let mut devices = BTreeMap::new();
	let mut state = BTreeMap::new();
	for (wwid, ro) in initial {
		let path = root.join(wwid);
		File::create(&path).unwrap();
		devices.insert(wwid.into(), Device::fixture(&path, 512).unwrap());
		state.insert(wwid.into(), ro);
	}
	let san = San {
		layout: BTreeMap::new(),
		devices,
		filesystems: BTreeMap::new(),
		modes: Vec::new(),
		_locks: locks,
	};
	let fake = FakeBlockdev {
		state,
		setro_error: None,
		setrw_error: None,
		changes: Vec::new(),
	};
	let journal = Journal::new(
		fake,
		root.into(),
		&root.join("events.jsonl"),
		Duration::from_secs(2),
	)
	.unwrap();
	(san, journal)
}

#[test]
fn readonly_modes_are_restored_to_their_individual_initial_values() {
	let temp = Temp::new();
	let (mut san, mut journal) =
		mode_fixture(&temp.0.join("job"), [(WWID, false), (SECOND_WWID, true)]);
	san.protect(&mut journal).unwrap();
	assert!(journal.executor.state.values().all(|ro| *ro));
	assert_eq!(journal.executor.changes, [(WWID.into(), true)]);
	// Başlangıçta salt okunur olan bir eşlemenin bayrağı iş sırasında sıfırlanmış olabilir.
	journal.executor.state.insert(SECOND_WWID.into(), false);
	assert!(san.restore(&mut journal).into_iter().all(|r| r.is_ok()));
	assert!(!journal.executor.state[WWID] && journal.executor.state[SECOND_WWID]);
	assert_eq!(
		journal.executor.changes,
		[
			(WWID.into(), true),
			(SECOND_WWID.into(), true),
			(WWID.into(), false)
		]
	);
	let resources = process::read_text(&journal.dir.join("resources.jsonl")).unwrap();
	assert_eq!(resources.matches("san-ro-initial").count(), 2);
	assert_eq!(resources.matches("san-ro-restored").count(), 2);
}

#[test]
fn partial_setro_failure_still_restores_both_changed_maps() {
	let temp = Temp::new();
	let (mut san, mut journal) =
		mode_fixture(&temp.0.join("job"), [(WWID, false), (SECOND_WWID, false)]);
	journal.executor.setro_error = Some(SECOND_WWID.into());
	assert!(san.protect(&mut journal).is_err());
	assert!(journal.executor.state.values().all(|ro| *ro));
	assert!(san.restore(&mut journal).into_iter().all(|r| r.is_ok()));
	assert!(journal.executor.state.values().all(|ro| !*ro));
}

#[test]
fn failed_restore_does_not_skip_another_map() {
	let temp = Temp::new();
	let (mut san, mut journal) =
		mode_fixture(&temp.0.join("job"), [(WWID, false), (SECOND_WWID, false)]);
	san.protect(&mut journal).unwrap();
	journal.executor.setrw_error = Some(SECOND_WWID.into());
	let restored = san.restore(&mut journal);
	assert!(restored[0].is_err() && restored[1].is_ok());
	assert!(!journal.executor.state[WWID] && journal.executor.state[SECOND_WWID]);
}

#[test]
fn a_second_job_cannot_capture_the_same_live_san_flags() {
	let temp = Temp::new();
	let job = temp.0.join("first");
	let (mut first, mut first_log) = mode_fixture(&job, [(WWID, false), (SECOND_WWID, true)]);
	first.protect(&mut first_log).unwrap();
	assert!(lock_devices(&job.join("locks"), [WWID]).is_err());
	assert!(first.restore(&mut first_log).into_iter().all(|r| r.is_ok()));
	assert!(lock_devices(&job.join("locks"), [WWID]).is_ok());
}

fn place(bytes: &mut [u8], offset: usize, value: impl AsRef<[u8]>) {
	let value = value.as_ref();
	bytes[offset..offset + value.len()].copy_from_slice(value);
}
fn set32(bytes: &mut [u8], offset: usize, val: u32) {
	place(bytes, offset, val.to_le_bytes());
}
fn set64(bytes: &mut [u8], offset: usize, val: u64) {
	place(bytes, offset, val.to_le_bytes());
}
fn remote(file: &str) -> String {
	format!("/vmfs/volumes/{UUID}/{file}")
}

#[test]
fn san_csv_checks_device_identity_and_order() {
	let other = "3600000000000000000000000000000a2";
	let header = "\"Volume Name\",\"VMFS UUID\",\"Extent Number\",\"Device Name\",Partition\n";
	let first = format!("\"DS,1\",{UUID},0,naa.{DEV},2,\n");
	let second = format!("\"DS,1\",{UUID},1,naa.{},1,\n", &other[1..]);
	let csv = format!("{header}{second}{first}");
	let paths = vec![remote("base.vmdk")];
	let layout = esxi_layout(&csv, &paths, &[other.into(), WWID.to_ascii_uppercase()]).unwrap();
	assert_eq!(layout[UUID][0].wwid, WWID);
	assert_eq!(layout[UUID][0].partition, 2);
	assert_eq!(layout[UUID][1].wwid, other);
	assert!(esxi_layout(&csv, &paths, &[WWID.into()]).is_err());
	let bad = format!("{header}{first}{first}");
	assert!(esxi_layout(&bad, &paths, &[WWID.into()]).is_err());
}

#[test]
fn gpt_4kn_selects_vmfs_partition_and_detects_corruption() {
	let temp = Temp::new();
	let path = temp.0.join("gpt.img");
	let disk = File::create(&path).unwrap();
	let sector = 4096;
	disk.set_len(128 * sector).unwrap();
	let mut mbr = [0; 512];
	mbr[450] = 0xee;
	place(&mut mbr, 510, [0x55, 0xaa]);
	disk.write_all_at(&mbr, 0).unwrap();
	let mut gpt = [0u8; 92];
	place(&mut gpt, 0, b"EFI PART");
	set32(&mut gpt, 8, 0x10000);
	set32(&mut gpt, 12, 92);
	set32(&mut gpt, 16, 0x80a6d8ca);
	set64(&mut gpt, 24, 1);
	set64(&mut gpt, 32, 127);
	set64(&mut gpt, 40, 6);
	set64(&mut gpt, 48, 122);
	place(&mut gpt, 56, [0x13; 16]);
	set64(&mut gpt, 72, 2);
	set32(&mut gpt, 80, 128);
	set32(&mut gpt, 84, 128);
	set32(&mut gpt, 88, 0x6c1f9b8d);
	disk.write_all_at(&gpt, sector).unwrap();
	let mut entries = [0; 128 * 128];
	place(
		&mut entries,
		256,
		[
			0x2a, 0xe0, 0x31, 0xaa, 0x0f, 0x40, 0xdb, 0x11, 0x95, 0x90, 0, 0x0c, 0x29, 0x11, 0xd1,
			0xb8,
		],
	);
	place(&mut entries, 272, [0x22; 16]);
	set64(&mut entries, 288, 16);
	set64(&mut entries, 296, 63);
	disk.write_all_at(&entries, 2 * sector).unwrap();
	let fixture = Device::fixture(&path, sector).unwrap();
	let partition = fixture.partition(3).unwrap();
	assert_eq!(
		(partition.start, partition.size),
		(16 * sector, 48 * sector)
	);
	assert!(fixture.partition(1).is_err());
	disk.write_all_at(&[0xff], 2 * sector + 290).unwrap();
	assert!(fixture.partition(3).is_err());
}

fn make_vmfs(path: &Path, version: u32, tbz_shift: u32) -> Vmfs {
	let disk = File::create(path).unwrap();
	let partition = MIB;
	let volume_data = 16 * MIB;
	let volume_size = if version == 6 { 2 * LFB } else { 256 * MIB };
	disk.set_len(partition + volume_data + volume_size).unwrap();
	let mut mbr = [0; 512];
	mbr[450] = 0xfb;
	set32(&mut mbr, 454, (partition / 512) as u32);
	set32(&mut mbr, 458, ((volume_data + volume_size) / 512) as u32);
	place(&mut mbr, 510, [0x55, 0xaa]);
	disk.write_all_at(&mbr, 0).unwrap();
	let alignment = if version == 5 { 512 } else { 4096usize };
	let lvm = partition + MIB;
	let mut device = [0; 512];
	set32(&mut device, 0, 0xc001_d00d);
	set32(&mut device, 4, version);
	set32(&mut device, 0x66, 1);
	set32(&mut device, 0x6a, 1);
	set64(&mut device, 0x7a, volume_data);
	place(&mut device, 0x82, [0x72; 16]);
	set32(&mut device, 0xca, alignment as u32);
	disk.write_all_at(&device, lvm).unwrap();
	let mut logical = [0; 512];
	set64(&mut logical, 0, volume_size);
	set32(&mut logical, 0x10, 1);
	place(&mut logical, 0x54, [0xad; 16]);
	set64(&mut logical, 0x80, volume_size / (256 * MIB) - 1);
	set32(&mut logical, 0x90, 1);
	disk.write_all_at(&logical, lvm + alignment as u64).unwrap();
	let table = lvm + alignment as u64 + 512 * 1024;
	disk.write_all_at(format!("naa.{DEV}:1\0").as_bytes(), table - 8192)
		.unwrap();
	let mut physical = [0u8; 128];
	physical[0] = 1;
	set64(&mut physical, 9, volume_data);
	set64(&mut physical, 25, volume_size);
	set32(&mut physical, 33, 1);
	disk.write_all_at(&physical, table + alignment.max(1024) as u64)
		.unwrap();
	let write_fs = |offset: u64, bytes: &[u8]| {
		disk.write_all_at(bytes, partition + volume_data + offset)
			.unwrap()
	};

	let mut header = [0; 512];
	set32(&mut header, 0, 0x2fab_f15e);
	set32(&mut header, 4, if version == 5 { 14 } else { 24 });
	place(
		&mut header,
		9,
		[
			0, 0, 0x62, 0x68, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x22, 0x33, 0x44, 0x55,
		],
	);
	set32(&mut header, 0x19, 4);
	set64(&mut header, 0xa1, MIB);
	set32(&mut header, 0xd1, 65536);
	set32(&mut header, 0xd5, 1);
	set32(&mut header, 0xd9, if version == 5 { 8192 } else { 65536 });
	set32(&mut header, 0x134, alignment as u32);
	place(&mut header, 0x138, 9u16.to_le_bytes());
	write_fs(2 * MIB, &header);

	let fdc = if version == 5 { 4 * MIB } else { 7 * MIB };
	let fd_size = if version == 5 { 2048 } else { 2 * alignment };
	let data = if version == 5 { 1024 } else { fd_size - 2560 };
	let position = fdc + 65536 + (2 * alignment) as u64;
	let address = |slot: u32| 4 + (slot << 22);
	let inode = |slot: u32, kind: u32, size: u64, blocks: &[u64], contents: Option<&str>| {
		let mut fd = vec![0; fd_size];
		set32(&mut fd, alignment, address(slot));
		set32(&mut fd, alignment + 4, 7);
		set32(&mut fd, alignment + 0xc, kind);
		set64(&mut fd, alignment + 0x14, size);
		set64(&mut fd, alignment + 0x1c, MIB);
		set32(
			&mut fd,
			alignment + 0x44,
			if contents.is_some() { 0x10d1 } else { 1 },
		);
		set32(&mut fd, alignment + 0x64, 0x6664_6d64);
		if version == 6 {
			set32(&mut fd, alignment + 0x6c, tbz_shift);
		}
		fd[alignment + 0x89] = 20;
		if let Some(contents) = contents {
			place(&mut fd, alignment + 512, contents.as_bytes());
		}
		for (i, block) in blocks.iter().enumerate() {
			if version == 5 {
				set32(&mut fd, data + i * 4, 1 | (*block as u32) << 6);
			} else {
				set64(&mut fd, data + i * 8, 1 | block << 51);
			}
		}
		write_fs(position + u64::from(slot) * fd_size as u64, &fd);
	};
	let resource = |at: u64, count: u32, item_size: u32, child: u32| {
		let mut meta = [0; 88];
		set32(&mut meta, 0, count);
		set32(&mut meta, 4, 1);
		set32(&mut meta, 8, 65536);
		set32(&mut meta, 0xc, item_size);
		set32(&mut meta, 0x10, 2 * alignment as u32 + count * item_size);
		set32(&mut meta, 0x18, 1);
		set32(&mut meta, 0x20, 0x7266_6d64);
		set32(&mut meta, 0x34, child);
		write_fs(at, &meta);
	};
	inode(1, 5, MIB, &[10], None);
	inode(2, 5, MIB, &[fdc / MIB], None);
	inode(3, 5, MIB, &[11], None);
	inode(4, 5, MIB, &[12], None);
	resource(10 * MIB, 16, fd_size as u32, 4096);
	resource(10 * MIB + 4096, 512, 512, 0);
	resource(fdc, 16, fd_size as u32, 0);
	resource(11 * MIB, 16, 4096, 0);
	resource(12 * MIB, 16, 8192, 0);
	let mut names = vec![
		"base.vmdk",
		"base-flat.vmdk",
		"cow.vmdk",
		"cow-delta.vmdk",
		"se.vmdk",
		"se-sesparse.vmdk",
	];
	let descriptor = |kind: &str,
	                  cid: &str,
	                  parent_cid: &str,
	                  parent: &str,
	                  extent: &str,
	                  file: &str| {
		let parent = if parent.is_empty() {
			String::new()
		} else {
			format!("parentFileNameHint=\"{parent}\"\n")
		};
		format!(
			"# Disk DescriptorFile\nversion=1\nCID={cid}\nparentCID={parent_cid}\ncreateType=\"{kind}\"\n{parent}# Extent description\nRW 16384 {extent} \"{file}\"\n"
		)
	};
	let base = descriptor("vmfs", "12121212", "ffffffff", "", "VMFS", names[1]);
	let cow = descriptor(
		"vmfsSparse",
		"21212121",
		"12121212",
		names[0],
		"VMFSSPARSE",
		names[3],
	);
	let se = descriptor(
		"seSparse", "31313131", "21212121", names[2], "SESPARSE", names[5],
	);
	for (slot, text) in [(5, base), (7, cow), (9, se)] {
		inode(slot, 3, text.len() as u64, &[], Some(&text));
	}
	inode(6, 3, SIZE, &[32, 33, 34, 35, 36, 37, 38, 39], None);
	inode(8, 3, 65536, &[40], None);
	inode(10, 3, 65536, &[41], None);
	write_fs(32 * MIB, &vec![b'P'; SIZE as usize]);
	let mut cow = vec![0; 65536];
	place(&mut cow, 0, b"COWD");
	for (i, val) in [1, 3, 16384, 1, 4, 4].into_iter().enumerate() {
		set32(&mut cow, 4 + i * 4, val);
	}
	set32(&mut cow, 4 * 512, 8);
	set32(&mut cow, 8 * 512 + 2048 * 4, 80);
	cow[80 * 512..81 * 512].fill(b'A');
	write_fs(40 * MIB, &cow);
	let mut se = vec![0; 65536];
	for (i, val) in [
		0xcafe_babe,
		0x2_0000_0001,
		16384,
		8,
		64,
		0,
		0,
		0,
		0,
		0,
		1,
		1,
		2,
		1,
		3,
		1,
		8,
		1,
		16,
		64,
		80,
		1,
		81,
		1,
		96,
		32,
	]
	.into_iter()
	.enumerate()
	{
		set64(&mut se, i * 8, val);
	}
	for (i, val) in [0xcafe_cafe, 1, 1, 0].into_iter().enumerate() {
		set64(&mut se, 512 + i * 8, val);
	}
	set64(&mut se, 8 * 512, 0x1000_0000_0000_0000);
	set64(&mut se, 16 * 512 + 256 * 8, 0x3000_0000_0000_0000);
	set64(&mut se, 16 * 512 + 384 * 8, 0x2000_0000_0000_0000);
	se[96 * 512..104 * 512].fill(b'B');
	write_fs(41 * MIB, &se);
	if version == 6 {
		names.push("mixed-flat.vmdk");
		inode(11, 3, LFB + 3 * MIB, &[42], None);
		let metadata = position + 11 * fd_size as u64 + alignment as u64;
		write_fs(metadata + 0x44, &3u32.to_le_bytes()); // Indirect block addresses.
		write_fs(metadata + 0x8c, &1u32.to_le_bytes()); // One large file block.
		let mut addresses = vec![0; 65536];
		for slot in 0..512 {
			set64(&mut addresses, slot * 8, (1 << 15) | 7);
		}
		set64(&mut addresses, 3 * 8, (1 << 15) | (1 << 7) | 7);
		set64(&mut addresses, 512 * 8, (43 << 51) | 1);
		set64(&mut addresses, 513 * 8, (45 << 51) | 1);
		set64(&mut addresses, 514 * 8, (46 << 51) | (1 << 7) | 1);
		write_fs(42 * MIB, &addresses);
		write_fs(LFB, b"head");
		write_fs(LFB + MIB - 2, b"MiB!");
		write_fs(LFB + 3 * MIB - 2, b"ab");
		write_fs(LFB + 3 * MIB, b"stale data");
		write_fs(LFB + 4 * MIB, b"ok");
		write_fs(2 * LFB - 2, b"LF");
		write_fs(43 * MIB, b"sf");
		write_fs(44 * MIB - 2, b"12");
		write_fs(45 * MIB, b"34");
		write_fs(46 * MIB - 2, b"xy");
		write_fs(46 * MIB, b"stale data");
	}
	let (mut dir, stride, start, filename) = if version == 5 {
		(vec![0u8; names.len() * 140], 140, 0, 12)
	} else {
		let mut directory = vec![0u8; 65536 + 8192];
		set32(&mut directory, 0, 0xf5_0001);
		set32(&mut directory, 4, names.len() as u32);
		set32(&mut directory, 12, 1);
		place(&mut directory, 65536 + 2, 3u16.to_le_bytes());
		directory[65536 + 64] = 0x35; // Directory block has free slots.
		place(&mut directory, 65536 + 4096 + 2, 1u16.to_le_bytes());
		place(
			&mut directory,
			65536 + 4096 + 4,
			(names.len() as u16).to_le_bytes(),
		);
		(directory, 288, 65536 + 4096 + 64, 24)
	};
	for (i, name) in names.iter().enumerate() {
		let offset = start + i * stride;
		set32(&mut dir, offset, 3);
		set32(&mut dir, offset + 4, address(i as u32 + 5));
		set32(&mut dir, offset + 8, 7);
		place(&mut dir, offset + filename, name.as_bytes());
	}
	inode(0, 2, dir.len() as u64, &[13], None);
	write_fs(13 * MIB, &dir);
	disk.sync_all().unwrap();
	let device = Device::fixture(path, 512).unwrap();
	let extent = Extent {
		ordinal: 0,
		wwid: WWID.into(),
		partition: 1,
	};
	let volume = lvm::Volume::open(vec![device.partition(1).unwrap()], Some(&[extent])).unwrap();
	Vmfs::open(Arc::new(volume)).unwrap()
}

#[test]
fn vmfs6_reads_large_and_small_file_blocks_in_one_file() {
	let temp = Temp::new();
	let fs = make_vmfs(&temp.0.join("mixed-vmfs6.img"), 6, 20);
	let file = fs.open_file("mixed-flat.vmdk").unwrap();
	assert_eq!(file.size, LFB + 3 * MIB);
	for (offset, expected) in [
		(0, b"head"),
		(MIB - 2, b"MiB!"),
		(3 * MIB - 2, b"ab\0\0"),
		(4 * MIB - 2, b"\0\0ok"),
		(LFB - 2, b"LFsf"),
		(LFB + MIB - 2, b"1234"),
		(LFB + 2 * MIB - 2, b"xy\0\0"),
	] {
		let mut actual = [0; 4];
		file.read(offset, &mut actual).unwrap();
		assert_eq!(&actual, expected, "file offset {offset}");
	}
}

#[test]
fn vmfs6_rejects_single_tbz_bit_when_it_covers_only_part_of_the_slot() {
	let temp = Temp::new();
	let fs = make_vmfs(&temp.0.join("partial-tbz-vmfs6.img"), 6, 17);
	let error = fs
		.open_file("mixed-flat.vmdk")
		.err()
		.expect("a 128 KiB TBZ unit must not zero an entire 1 MiB slot");
	assert!(error.to_string().contains("0x1"), "{error}");
}

fn load(fs: &Vmfs, name: &str, parent: Option<&str>) -> Result<Chain> {
	Chain::load(
		&remote(name),
		SIZE,
		parent.map(remote).as_deref(),
		|path, _| {
			let file = fs.open_file(datastore(path)?.1)?;
			Ok((
				SourceFile {
					remote: path.into(),
					file,
				},
				None,
			))
		},
	)
}

fn qemu(image: &Image, args: &[&str]) -> String {
	let result = Command::new("qemu-img")
		.current_dir(&image.directory)
		.args(args)
		.output()
		.unwrap();
	assert!(
		result.status.success(),
		"{}",
		String::from_utf8_lossy(&result.stderr)
	);
	String::from_utf8(result.stdout).unwrap()
}

struct ChildServer(Child);
impl Drop for ChildServer {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}

#[test]
fn qemu_san_base_and_both_sparse_layers() {
	let t = Temp::new();
	for version in [5, 6] {
		let fs = make_vmfs(&t.0.join(format!("vmfs{version}.img")), version, 20);
		assert_eq!(fs.uuid, UUID);
		assert!(load(&fs, "se.vmdk", Some("base.vmdk")).is_err());
		let socket = t.0.join("ext.sock");
		let target = t.0.join(format!("guest{version}.raw"));
		let chain = load(&fs, "base.vmdk", None).unwrap();
		let mut previous = chain.fingerprint.clone();
		let image = chain
			.expose(t.0.join(format!("base{version}")), &socket)
			.unwrap();
		qemu(
			&image,
			&[
				"convert",
				"-f",
				"vmdk",
				"-O",
				"raw",
				&image.spec,
				target.to_str().unwrap(),
			],
		);
		image.close().unwrap();
		let mut expected = vec![b'P'; SIZE as usize];
		let base = load(&fs, "base.vmdk", None).unwrap().disk(SIZE).unwrap();
		let mut native = vec![0; SIZE as usize];
		base.read(0, &mut native).unwrap();
		assert_eq!(native, expected);
		assert_eq!(
			base.top_ranges(),
			vec![disk::Range {
				start: 0,
				length: SIZE
			}]
		);
		for (i, (name, parent)) in [("cow.vmdk", "base.vmdk"), ("se.vmdk", "cow.vmdk")]
			.into_iter()
			.enumerate()
		{
			let tag = format!("{version}-{i}");
			let chain = load(&fs, name, Some(parent)).unwrap();
			assert_eq!(chain.parent_fingerprint.as_deref(), Some(previous.as_str()));
			previous = chain.fingerprint.clone();
			let image = chain.expose(t.0.join(&tag), &socket).unwrap();
			let map = qemu(&image, &["map", "--output=json", "-f", "vmdk", &image.spec]);
			let ranges = disk::map_ranges(&map, SIZE).unwrap();
			let mib = MIB as usize;
			if i == 0 {
				assert_eq!(
					ranges,
					vec![disk::Range {
						start: MIB,
						length: 512
					}]
				);
				expected[mib..mib + 512].fill(b'A');
			} else {
				assert_eq!(
					ranges,
					vec![
						disk::Range {
							start: MIB,
							length: 4096
						},
						disk::Range {
							start: MIB + MIB / 2,
							length: 4096
						}
					]
				);
				expected[mib..mib + 4096].fill(b'B');
				expected[mib + mib / 2..mib + mib / 2 + 4096].fill(0);
			}
			// Yerel çözümleyici QEMU ile aynı fark aralıklarını ve içeriği vermeli.
			let disk = load(&fs, name, Some(parent)).unwrap().disk(SIZE).unwrap();
			assert_eq!(disk.top_ranges(), ranges);
			let mut native = vec![0; SIZE as usize];
			disk.read(0, &mut native).unwrap();
			assert_eq!(native, expected);
			let logical = t.0.join(format!("{tag}.sock"));
			let mut daemon = ChildServer(
				Command::new("qemu-nbd")
					.current_dir(&image.directory)
					.args([
						"--read-only",
						"--format=vmdk",
						"--socket",
						logical.to_str().unwrap(),
						&image.spec,
					])
					.stdout(Stdio::null())
					.spawn()
					.unwrap(),
			);
			let started = Instant::now();
			while !logical.exists() {
				assert!(
					daemon.0.try_wait().unwrap().is_none(),
					"qemu-nbd closed early"
				);
				assert!(started.elapsed() < Duration::from_secs(5));
				std::thread::sleep(Duration::from_millis(10));
			}
			transfer::copy(
				&logical,
				&target,
				&ranges,
				SIZE,
				&t.0.join(format!("{tag}.verified.jsonl")),
				&Default::default(),
				|_| Ok(()),
			)
			.unwrap();
			drop(daemon);
			image.close().unwrap();
			assert!(!socket.exists());
			assert_eq!(fs::read(&target).unwrap(), expected);
		}
	}
}

/// Yerel sunucu, aktarım hattına ve son karşılaştırmaya birden çok paralel
/// bağlantıyla zinciri sunar; harita özeti zincir değişmedikçe aynı kalır.
#[test]
fn native_san_export_feeds_parallel_transfer_and_compare() {
	let t = Temp::new();
	for version in [5, 6] {
		let fs = make_vmfs(&t.0.join(format!("n{version}.img")), version, 20);
		let mut expected = vec![b'P'; SIZE as usize];
		let mib = MIB as usize;
		expected[mib..mib + 4096].fill(b'B');
		expected[mib + mib / 2..mib + mib / 2 + 4096].fill(0);
		let first = load(&fs, "se.vmdk", Some("cow.vmdk")).unwrap();
		let socket = t.0.join(format!("n{version}.sock"));
		let served = first.serve(SIZE, &socket, "se.vmdk").unwrap();
		assert_eq!(
			served.ranges,
			vec![
				disk::Range {
					start: MIB,
					length: 4096
				},
				disk::Range {
					start: MIB + MIB / 2,
					length: 4096
				}
			]
		);
		let again = load(&fs, "se.vmdk", Some("cow.vmdk"))
			.unwrap()
			.disk(SIZE)
			.unwrap();
		assert_eq!(again.digest(), served.digest);
		let target = t.0.join(format!("n{version}.raw"));
		File::create(&target).unwrap().set_len(SIZE).unwrap();
		let sockets = vec![socket.clone(); 3];
		let options = transfer::TransferOptions {
			source_readers: 3,
			..Default::default()
		};
		transfer::copy_parallel(
			&sockets,
			&target,
			&[disk::Range {
				start: 0,
				length: SIZE,
			}],
			SIZE,
			&t.0.join(format!("n{version}.verified.jsonl")),
			&options,
			|_| Ok(()),
		)
		.unwrap();
		assert_eq!(fs::read(&target).unwrap(), expected);
		let whole = [disk::Range {
			start: 0,
			length: SIZE,
		}];
		let (bad, _) = transfer::compare_ranges(
			&sockets,
			&target,
			&whole,
			SIZE,
			options.verification,
			|_| Ok(()),
		)
		.unwrap();
		assert!(bad.is_empty());
		// Hedefteki bir bozulma karşılaştırmada tam yerinden bulunur.
		let damaged = File::options().write(true).open(&target).unwrap();
		damaged.write_all_at(b"x", 3 * MIB + 7).unwrap();
		let (bad, _) = transfer::compare_ranges(
			&sockets,
			&target,
			&whole,
			SIZE,
			options.verification,
			|_| Ok(()),
		)
		.unwrap();
		assert_eq!(bad.len(), 1);
		assert!(bad[0].start <= 3 * MIB + 7 && 3 * MIB + 7 < bad[0].start + bad[0].length);
		served.close().unwrap();
		assert!(!socket.exists());
	}
}

#[test]
#[ignore = "requires decompressed public Fox-IT VMFS test images"]
fn public_vmfs_images() {
	let directory = std::env::var_os("ESXI2PVE_TEST_VMFS").expect("public fixture directory");
	let directory = Path::new(&directory);
	for version in [5, 6] {
		let open = |name: &str| Device::fixture(&directory.join(name), 512).unwrap().image();
		let single = lvm::Volume::open(vec![open(&format!("vmfs{version}.bin"))], None).unwrap();
		let fs = Vmfs::open(Arc::new(single)).unwrap_or_else(|e| panic!("VMFS{version}: {e}"));
		assert_eq!(fs.version(), version);
		let expected = match version {
			5 => "68626efc-2ea12e18-b4ef-bc2411b17e28",
			6 => "68626f2d-90e23158-8a2e-bc2411b17e28",
			_ => unreachable!(),
		};
		assert_eq!(fs.uuid, expected);
		for (path, offset, expected) in [
			("small", 0, b"tiny\n".as_slice()),
			("directory/file89", 0, b"File 89\n".as_slice()),
			("normal-flat.vmdk", 42 << 30, &[0x42; 512]),
			("large-flat.vmdk", 117 << 30, &[0x42; 512]),
			("large-flat.vmdk", 13 << 30, &[0; 512]),
		] {
			let file = fs
				.open_file(path)
				.unwrap_or_else(|e| panic!("VMFS{version} {path}: {e}"));
			let mut bytes = vec![0; expected.len()];
			file.read(offset, &mut bytes).unwrap();
			assert_eq!(&bytes, expected, "VMFS{version} {path} @{offset}");
		}
		assert!(fs.open_file("rdm-rdm.vmdk").is_err());
		assert!(fs.open_file("symlink").is_err());
		assert!(lvm::Volume::open(vec![open(&format!("vmfs{version}-span-0.bin"))], None).is_err());
		let span = lvm::Volume::open(
			vec![
				open(&format!("vmfs{version}-span-1.bin")),
				open(&format!("vmfs{version}-span-0.bin")),
			],
			None,
		)
		.unwrap();
		let mut raw = [0u8; 1024];
		span.read((2 << 30) - 512, &mut raw).unwrap();
		assert_eq!(span.size, 4 << 30);
		let span = Vmfs::open(Arc::new(span)).unwrap();
		assert_eq!(span.version(), version);
		assert_ne!(span.uuid, fs.uuid);
	}
}
