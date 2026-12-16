//! Yerel çözümleyiciyi QEMU vmdk sürücüsüyle rastgele zincirlerde karşılaştırır.
use super::*;
use crate::disk;
use std::{
	fs::{self, File},
	os::unix::fs::FileExt,
	path::{Path, PathBuf},
	process::Command,
	time::{SystemTime, UNIX_EPOCH},
};

const MIB: u64 = 1024 * 1024;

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
			.join(format!("sparse-{}-{nonce:x}", std::process::id()));
		fs::create_dir_all(&dir).unwrap();
		Self(dir)
	}
}
impl Drop for Temp {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

struct Local(File, u64);
impl Local {
	fn open(path: &Path) -> Self {
		let file = File::open(path).unwrap();
		let size = file.metadata().unwrap().len();
		Self(file, size)
	}
}
impl Source for Local {
	fn size(&self) -> u64 {
		self.1
	}
	fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
		Ok(self.0.read_exact_at(buf, offset)?)
	}
}

/// Tekrarlanabilir xorshift üreteci.
struct Rng(u64);
impl Rng {
	fn next(&mut self) -> u64 {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		self.0
	}
	fn below(&mut self, n: u64) -> u64 {
		self.next() % n
	}
	fn fill(&mut self, bytes: &mut [u8]) {
		for chunk in bytes.chunks_mut(8) {
			let value = self.next().to_le_bytes();
			chunk.copy_from_slice(&value[..chunk.len()]);
		}
	}
	fn shuffle<T>(&mut self, items: &mut [T]) {
		for i in (1..items.len()).rev() {
			items.swap(i, self.below(i as u64 + 1) as usize);
		}
	}
}

fn put32(bytes: &mut Vec<u8>, at: u64, value: u32) {
	let at = at as usize;
	if bytes.len() < at + 4 {
		bytes.resize(at + 4, 0);
	}
	bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
fn put64(bytes: &mut Vec<u8>, at: u64, value: u64) {
	let at = at as usize;
	if bytes.len() < at + 8 {
		bytes.resize(at + 8, 0);
	}
	bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}
fn put(bytes: &mut Vec<u8>, at: u64, data: &[u8]) {
	let at = at as usize;
	if bytes.len() < at + data.len() {
		bytes.resize(at + data.len(), 0);
	}
	bytes[at..at + data.len()].copy_from_slice(data);
}

/// Rastgele grainleri olan VMFSSPARSE dosyası; beklenen görüntüyü günceller.
fn cowd(rng: &mut Rng, size: u64, grain_sectors: u64, image: &mut [u8]) -> Vec<u8> {
	let sectors = size / 512;
	let grain = grain_sectors * 512;
	let tables = sectors.div_ceil(4096 * grain_sectors);
	let mut file = vec![0u8; 512];
	put(&mut file, 0, b"COWD");
	for (i, value) in [1, 3, sectors, grain_sectors, 4, tables]
		.into_iter()
		.enumerate()
	{
		put32(&mut file, 4 + i as u64 * 4, value as u32);
	}
	let mut grains: Vec<u64> = (0..sectors / grain_sectors)
		.filter(|_| rng.below(5) == 0)
		.collect();
	rng.shuffle(&mut grains);
	let table_base = 4 + tables.div_ceil(128);
	let data_base = table_base + tables * 32;
	let mut allocated = vec![false; tables as usize];
	for (n, index) in grains.into_iter().enumerate() {
		let table = index / 4096;
		if !allocated[table as usize] {
			allocated[table as usize] = true;
			put32(
				&mut file,
				4 * 512 + table * 4,
				(table_base + table * 32) as u32,
			);
		}
		let sector = data_base + n as u64 * grain_sectors;
		put32(
			&mut file,
			(table_base + table * 32) * 512 + (index % 4096) * 4,
			sector as u32,
		);
		let mut data = vec![0u8; grain as usize];
		rng.fill(&mut data);
		put(&mut file, sector * 512, &data);
		let start = (index * grain) as usize;
		image[start..start + grain as usize].copy_from_slice(&data);
	}
	file.resize((data_base * 512).max(file.len() as u64) as usize, 0);
	file
}

/// Veri, sıfır ve UNMAP grainleri olan SESPARSE dosyası.
fn sesparse(rng: &mut Rng, size: u64, image: &mut [u8]) -> Vec<u8> {
	let sectors = size / 512;
	let grains = sectors / 8;
	let tables = grains.div_ceil(4096);
	let gd_sectors = (tables * 8).div_ceil(512);
	let gt = 8 + gd_sectors;
	let bitmap = gt + tables * 64;
	let backmap = bitmap + 1;
	let data = backmap + 1;
	let header = [
		0xcafe_babe,
		0x2_0000_0001,
		sectors,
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
		gd_sectors,
		gt,
		tables * 64,
		bitmap,
		1,
		backmap,
		1,
		data,
		sectors,
	];
	let mut file = vec![0u8; 512];
	for (i, value) in header.into_iter().enumerate() {
		put64(&mut file, i as u64 * 8, value);
	}
	for (i, value) in [0xcafe_cafe, 1, 1, 0].into_iter().enumerate() {
		put64(&mut file, 512 + i as u64 * 8, value);
	}
	// Tablo numaraları dizin sırasından bağımsız verilir.
	let mut order: Vec<u64> = (0..tables).collect();
	rng.shuffle(&mut order);
	let mut picks: Vec<u64> = (0..grains).filter(|_| rng.below(4) == 0).collect();
	rng.shuffle(&mut picks);
	let mut cluster = 0u64;
	for index in picks {
		let table = index / 4096;
		let slot = order[table as usize];
		put64(&mut file, 8 * 512 + table * 8, 0x1000_0000_0000_0000 | slot);
		let entry = (gt + slot * 64) * 512 + (index % 4096) * 8;
		let start = (index * 4096) as usize;
		match rng.below(6) {
			0 => {
				put64(&mut file, entry, 0x2000_0000_0000_0000);
				image[start..start + 4096].fill(0);
			}
			1 => {
				put64(&mut file, entry, 0x1000_0000_0000_0000);
				image[start..start + 4096].fill(0);
			}
			_ => {
				let value = 0x3000_0000_0000_0000
					| ((cluster & 0xfff) << 48)
					| ((cluster >> 12) & 0x0000_ffff_ffff_ffff);
				put64(&mut file, entry, value);
				let mut bytes = vec![0u8; 4096];
				rng.fill(&mut bytes);
				put(&mut file, (data + cluster * 8) * 512, &bytes);
				image[start..start + 4096].copy_from_slice(&bytes);
				cluster += 1;
			}
		}
	}
	file.resize((data * 512).max(file.len() as u64) as usize, 0);
	file
}

fn descriptor(
	kind: &str,
	extent: &str,
	file: &str,
	cid: u32,
	parent: Option<(&str, u32)>,
	sectors: u64,
) -> String {
	let (hint, parent_cid) = match parent {
		Some((name, cid)) => (format!("parentFileNameHint=\"{name}\"\n"), cid),
		None => (String::new(), u32::MAX),
	};
	format!(
		"# Disk DescriptorFile\nversion=1\nCID={cid:08x}\nparentCID={parent_cid:08x}\ncreateType=\"{kind}\"\n{hint}# Extent description\nRW {sectors} {extent} \"{file}\"\n"
	)
}

fn qemu(dir: &Path, args: &[&str]) -> String {
	let result = Command::new("qemu-img")
		.current_dir(dir)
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

#[test]
fn native_chain_matches_qemu_on_random_sparse_layers() {
	let t = Temp::new();
	for seed in [0x9e37_79b9_7f4a_7c15u64, 0x0123_4567_89ab_cdef, 7] {
		let mut rng = Rng(seed);
		let size = 40 * MIB;
		let sectors = size / 512;
		let mut image = vec![0u8; size as usize];
		rng.fill(&mut image);
		// Taban: ince VMFS dosyasındaki boşluklar zaten sıfır okunur.
		image[(3 * MIB) as usize..(5 * MIB) as usize].fill(0);
		let dir = t.0.join(format!("s{seed:x}"));
		fs::create_dir_all(&dir).unwrap();
		fs::write(dir.join("base-flat.vmdk"), &image).unwrap();
		let mut layers = vec![("base", "vmfs", "VMFS", "base-flat.vmdk")];
		let cow1 = cowd(&mut rng, size, 1, &mut image);
		fs::write(dir.join("a-delta.vmdk"), cow1).unwrap();
		layers.push(("a", "vmfsSparse", "VMFSSPARSE", "a-delta.vmdk"));
		let se = sesparse(&mut rng, size, &mut image);
		fs::write(dir.join("b-sesparse.vmdk"), se).unwrap();
		layers.push(("b", "seSparse", "SESPARSE", "b-sesparse.vmdk"));
		let top = image.clone();
		let cow2 = cowd(&mut rng, size, 8, &mut image);
		fs::write(dir.join("c-delta.vmdk"), cow2).unwrap();
		layers.push(("c", "vmfsSparse", "VMFSSPARSE", "c-delta.vmdk"));
		let mut parent: Option<(String, u32)> = None;
		for (n, (name, kind, extent, file)) in layers.iter().enumerate() {
			let cid = 0x1000 + n as u32;
			let text = descriptor(
				kind,
				extent,
				file,
				cid,
				parent.as_ref().map(|(p, c)| (p.as_str(), *c)),
				sectors,
			);
			fs::write(dir.join(format!("{name}.vmdk")), text).unwrap();
			parent = Some((format!("{name}.vmdk"), cid));
		}
		let files: Vec<Local> = layers
			.iter()
			.map(|(_, _, _, file)| Local::open(&dir.join(file)))
			.collect();
		let kinds = [
			ExtentKind::Flat { offset: 0 },
			ExtentKind::VmfsSparse,
			ExtentKind::SeSparse,
			ExtentKind::VmfsSparse,
		];
		// Her alt zinciri (taban+1, taban+2, ...) QEMU ile karşılaştır.
		for depth in 1..=layers.len() {
			let runs: Vec<Vec<Run>> = (0..depth)
				.rev()
				.map(|n| {
					layer_runs(
						&[LayerExtent {
							kind: kinds[n],
							sectors,
							file: n,
							source: &files[n],
						}],
						size,
					)
					.unwrap()
				})
				.collect();
			let disk = Disk {
				size,
				runs: resolve(runs, size).unwrap(),
				files: files.iter().take(depth).collect::<Vec<_>>(),
			};
			let name = format!("{}.vmdk", layers[depth - 1].0);
			let raw = dir.join(format!("{depth}.raw"));
			qemu(
				&dir,
				&[
					"convert",
					"-f",
					"vmdk",
					"-O",
					"raw",
					&name,
					raw.to_str().unwrap(),
				],
			);
			let expected = fs::read(&raw).unwrap();
			fs::remove_file(&raw).unwrap();
			let mut native = vec![0u8; size as usize];
			// Parça sınırlarını zorlamak için düzensiz boyutlarla oku.
			let mut offset = 0u64;
			while offset < size {
				let len = (rng.below(3 * MIB) + 1).min(size - offset);
				disk.read(
					offset,
					&mut native[offset as usize..(offset + len) as usize],
				)
				.unwrap();
				offset += len;
			}
			assert!(native == expected, "seed {seed:x} depth {depth}: content");
			let map = qemu(&dir, &["map", "--output=json", "-f", "vmdk", &name]);
			assert_eq!(
				disk.top_ranges(),
				disk::map_ranges(&map, size).unwrap(),
				"seed {seed:x} depth {depth}: ranges"
			);
			if depth == 3 {
				assert!(native == top);
			}
			if depth == 4 {
				assert!(native == image);
			}
		}
	}
}

impl<T: Source> Source for &T {
	fn size(&self) -> u64 {
		(**self).size()
	}
	fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
		(**self).read_at(offset, buf)
	}
}

#[test]
fn corrupt_sparse_metadata_is_rejected() {
	let t = Temp::new();
	let mut rng = Rng(42);
	let size = 20 * MIB;
	let sectors = size / 512;
	let mut image = vec![0u8; size as usize];
	let good = sesparse(&mut rng, size, &mut image);
	let check = |bytes: &[u8]| {
		let path = t.0.join("x");
		fs::write(&path, bytes).unwrap();
		let file = Local::open(&path);
		layer_runs(
			&[LayerExtent {
				kind: ExtentKind::SeSparse,
				sectors,
				file: 0,
				source: &file,
			}],
			size,
		)
		.map(|_| ())
	};
	check(&good).unwrap();
	// Güncel ESXi donmuş katmanlarda da reserved1=0x200 yazar; düzen aynıdır.
	let mut current = good.clone();
	put64(&mut current, 48, 0x200);
	check(&current).unwrap();
	let mut cases: Vec<Vec<u8>> = Vec::new();
	// Ayrılmış alanlar, dolgu, sürüm, günlük bayrağı, dizin ve grain girdileri.
	for (at, value) in [
		(48u64, 0x400u64),
		(56, 0x200),
		(208, 1),
		(8, 0x2_0000_0002),
		(512 + 24, 1),
	] {
		let mut bytes = good.clone();
		put64(&mut bytes, at, value);
		cases.push(bytes);
	}
	let mut bytes = good.clone();
	put64(&mut bytes, 8 * 512, 0x2000_0000_0000_0000);
	cases.push(bytes);
	let mut bytes = good.clone();
	put64(&mut bytes, 8 * 512, 0x1000_0000_0000_7fff);
	cases.push(bytes);
	let gt = u64::from_le_bytes(good[18 * 8..19 * 8].try_into().unwrap());
	for value in [
		0x4000_0000_0000_0000u64,
		0x0000_0000_0000_0001,
		0x3000_ffff_ffff_ffff,
	] {
		let mut bytes = good.clone();
		put64(&mut bytes, 8 * 512, 0x1000_0000_0000_0000);
		put64(&mut bytes, gt * 512, value);
		cases.push(bytes);
	}
	for (n, bytes) in cases.iter().enumerate() {
		assert!(check(bytes).is_err(), "case {n} accepted");
	}
	// VMFSSPARSE: kısa dizin ve dosya dışı grain.
	let mut cow = cowd(&mut rng, size, 1, &mut image);
	let path = t.0.join("c");
	let run = |bytes: &[u8]| {
		fs::write(&path, bytes).unwrap();
		let file = Local::open(&path);
		layer_runs(
			&[LayerExtent {
				kind: ExtentKind::VmfsSparse,
				sectors,
				file: 0,
				source: &file,
			}],
			size,
		)
		.map(|_| ())
	};
	run(&cow).unwrap();
	let mut short = cow.clone();
	put32(&mut short, 24, 1);
	assert!(run(&short).is_err());
	put32(&mut cow, 4 * 512, 8);
	put32(&mut cow, 8 * 512, 0x7fff_ffff);
	assert!(run(&cow).is_err());
}

/// Gerçek ESXi SESPARSE veya VMFSSPARSE dosyalarını QEMU haritasıyla
/// karşılaştırır: `ESXI2PVE_TEST_SPARSE=/yol/a-sesparse.vmdk:/yol/b-delta.vmdk`.
#[test]
#[ignore = "requires real ESXi sparse files"]
fn real_sparse_matches_qemu_map() {
	let paths = std::env::var_os("ESXI2PVE_TEST_SPARSE").expect("sparse paths");
	for path in std::env::split_paths(&paths) {
		real_sparse(&path);
	}
}

fn real_sparse(path: &Path) {
	let file = Local::open(path);
	let mut header = [0u8; 512];
	file.read_at(0, &mut header).unwrap();
	let (kind, create, extent, sectors) = if &header[..4] == b"COWD" {
		let sectors = u64::from(u32::from_le_bytes(header[12..16].try_into().unwrap()));
		(ExtentKind::VmfsSparse, "vmfsSparse", "VMFSSPARSE", sectors)
	} else {
		let sectors = u64::from_le_bytes(header[16..24].try_into().unwrap());
		(ExtentKind::SeSparse, "seSparse", "SESPARSE", sectors)
	};
	let size = sectors * 512;
	let runs = layer_runs(
		&[LayerExtent {
			kind,
			sectors,
			file: 0,
			source: &file,
		}],
		size,
	)
	.unwrap();
	let t = Temp::new();
	fs::write(
		t.0.join("x.vmdk"),
		descriptor(create, extent, path.to_str().unwrap(), 1, None, sectors),
	)
	.unwrap();
	let map = qemu(&t.0, &["map", "--output=json", "-f", "vmdk", "x.vmdk"]);
	let entries = crate::json::parse(&map).unwrap();
	let mut qemu_runs = Vec::new();
	for entry in entries.array().unwrap() {
		let start = entry.get("start").unwrap().integer().unwrap();
		let length = entry.get("length").unwrap().integer().unwrap();
		let present = entry
			.optional("present")
			.is_some_and(crate::json::Value::is_true);
		if !present {
			continue;
		}
		let place = match entry.optional("offset") {
			Some(offset)
				if entry
					.optional("data")
					.is_some_and(crate::json::Value::is_true) =>
			{
				Place::Data {
					file: 0,
					offset: offset.integer().unwrap(),
				}
			}
			_ => Place::Zero,
		};
		push(
			&mut qemu_runs,
			Run {
				start,
				length,
				place,
				depth: 0,
			},
		)
		.unwrap();
	}
	let data: u64 = runs
		.iter()
		.filter(|r| matches!(r.place, Place::Data { .. }))
		.map(|r| r.length)
		.sum();
	eprintln!("{}: {} parça, {data} bayt veri", path.display(), runs.len());
	assert_eq!(runs, qemu_runs, "{}", path.display());
}

/// Gerçek ESXi zincirini (descriptor'dan tabana) yerel çözümleyiciyle okur ve
/// snapshotları ESXi'de birleştirilmiş diskle bayt bayt karşılaştırır:
/// `ESXI2PVE_TEST_CHAIN=/a/top.vmdk=/b/flat.vmdk:/c/top.vmdk=/d/flat.vmdk`.
#[test]
#[ignore = "requires real ESXi snapshot chains and consolidated disks"]
fn real_chain_matches_consolidated_disk() {
	let pairs = std::env::var("ESXI2PVE_TEST_CHAIN").expect("chain pairs");
	for pair in pairs.split(':') {
		let (top, expected) = pair.split_once('=').expect("top=expected");
		real_chain(Path::new(top), Path::new(expected));
	}
}

fn real_chain(top: &Path, expected: &Path) {
	let started = std::time::Instant::now();
	let mut path = top.to_path_buf();
	let mut size = None;
	let mut layers: Vec<Vec<(ExtentKind, u64, Local)>> = Vec::new();
	let mut child_parent_cid: Option<u32> = None;
	loop {
		let text = fs::read_to_string(&path).unwrap();
		let d = crate::vmware::parse_descriptor(&text).unwrap();
		assert!(size.is_none_or(|s| s == d.size), "capacity");
		size = Some(d.size);
		if let Some(expected) = child_parent_cid {
			assert_eq!(d.cid, Some(expected), "parentCID/CID: {}", path.display());
		}
		child_parent_cid = d.parent_cid;
		let dir = path.parent().unwrap().to_path_buf();
		let mut extents = Vec::new();
		for line in text.lines() {
			let mut fields = line.split_whitespace();
			if !matches!(fields.next(), Some("RW" | "RDONLY")) {
				continue;
			}
			let sectors: u64 = fields.next().unwrap().parse().unwrap();
			let (kind, name) = &d.extents[extents.len()];
			let kind = match kind.as_str() {
				"VMFS" => ExtentKind::Flat { offset: 0 },
				"FLAT" => ExtentKind::Flat {
					offset: line.rsplit_once('"').unwrap().1.trim().parse().unwrap(),
				},
				"VMFSSPARSE" => ExtentKind::VmfsSparse,
				"SESPARSE" => ExtentKind::SeSparse,
				other => panic!("extent {other}"),
			};
			extents.push((kind, sectors, Local::open(&dir.join(name))));
		}
		layers.push(extents);
		match d.parent {
			Some(parent) => path = dir.join(parent),
			None => break,
		}
	}
	let size = size.unwrap();
	let total: usize = layers.iter().map(Vec::len).sum();
	let mut next = total;
	let mut runs = Vec::new();
	for layer in &layers {
		next -= layer.len();
		let extents: Vec<_> = layer
			.iter()
			.enumerate()
			.map(|(n, (kind, sectors, file))| LayerExtent {
				kind: *kind,
				sectors: *sectors,
				file: next + n,
				source: file,
			})
			.collect();
		runs.push(layer_runs(&extents, size).unwrap());
	}
	for (depth, layer) in runs.iter().enumerate() {
		let bytes: u64 = layer.iter().map(|r| r.length).sum();
		eprintln!("katman {depth}: {} parça, {bytes} bayt", layer.len());
	}
	let files: Vec<Local> = layers
		.into_iter()
		.rev()
		.flatten()
		.map(|(_, _, f)| f)
		.collect();
	let disk = Disk {
		size,
		runs: resolve(runs, size).unwrap(),
		files,
	};
	eprintln!(
		"harita: {} parça, {:.2}s",
		disk.runs.len(),
		started.elapsed().as_secs_f64()
	);
	let reference = Local::open(expected);
	assert_eq!(reference.size(), size, "consolidated size");
	let step = 4 * MIB;
	let mut a = vec![0u8; step as usize];
	let mut b = vec![0u8; step as usize];
	let mut bad = Vec::new();
	let mut offset = 0;
	while offset < size {
		let len = step.min(size - offset) as usize;
		disk.read(offset, &mut a[..len]).unwrap();
		reference.read_at(offset, &mut b[..len]).unwrap();
		if a[..len] != b[..len] {
			bad.push(offset);
		}
		offset += len as u64;
	}
	eprintln!(
		"{}: {} uyuşmayan 4 MiB blok, {:.1}s",
		top.display(),
		bad.len(),
		started.elapsed().as_secs_f64()
	);
	assert!(
		bad.is_empty(),
		"mismatch at {:?}",
		&bad[..bad.len().min(16)]
	);
	// İsteğe bağlı: yerel NBD sunucusu -> doğrulamalı paralel aktarım ->
	// son karşılaştırma -> birleştirilmiş diskle bayt karşılaştırması.
	let Some(work) = std::env::var_os("ESXI2PVE_TEST_TARGET") else {
		return;
	};
	let work = PathBuf::from(work);
	fs::create_dir_all(&work).unwrap();
	let socket = work.join("chain.sock");
	let target = work.join("target.raw");
	let verified = work.join("target.verified.jsonl");
	let _ = fs::remove_file(&target);
	let _ = fs::remove_file(&verified);
	let _ = fs::remove_file(verified.with_extension("metrics.jsonl"));
	File::create(&target).unwrap().set_len(size).unwrap();
	let served = crate::san::Served::start(disk.boxed(), &socket, &top.to_string_lossy()).unwrap();
	let readers = 4;
	let sockets = vec![socket.clone(); readers];
	let options = crate::transfer::TransferOptions {
		source_readers: readers,
		..Default::default()
	};
	let whole = [disk::Range {
		start: 0,
		length: size,
	}];
	let copy = std::time::Instant::now();
	crate::transfer::copy_parallel(&sockets, &target, &whole, size, &verified, &options, |_| {
		Ok(())
	})
	.unwrap();
	let copied = copy.elapsed().as_secs_f64();
	let compare = std::time::Instant::now();
	let (bad, _) = crate::transfer::compare_ranges(
		&sockets,
		&target,
		&whole,
		size,
		options.verification,
		|_| Ok(()),
	)
	.unwrap();
	let compared = compare.elapsed().as_secs_f64();
	served.close().unwrap();
	assert!(bad.is_empty(), "final compare: {bad:?}");
	let written = Local::open(&target);
	let mut offset = 0;
	while offset < size {
		let len = step.min(size - offset) as usize;
		written.read_at(offset, &mut a[..len]).unwrap();
		reference.read_at(offset, &mut b[..len]).unwrap();
		assert!(a[..len] == b[..len], "target differs at {offset}");
		offset += len as u64;
	}
	let mib = size as f64 / MIB as f64;
	eprintln!(
		"NBD aktarım {copied:.1}s ({:.0} MiB/s), karşılaştırma {compared:.1}s ({:.0} MiB/s); hedef birleştirilmiş diskle aynı",
		mib / copied,
		mib / compared
	);
	fs::remove_file(&target).unwrap();
}
