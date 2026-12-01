use super::{esxi_wwid, le32, le64};
use crate::{
	Error, Result,
	config::san_wwid,
	ensure,
	process::{self, CommandExecutor, Journal},
};
use std::{
	collections::{BTreeMap, BTreeSet},
	fs::{self, File, OpenOptions},
	io,
	os::fd::AsRawFd,
	os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt},
	path::{Path, PathBuf},
	sync::Arc,
};

const O_DIRECT: i32 = 0x4000; // Linux asm-generic/x86.
const MAX_READ: usize = 32 * 1024 * 1024;
const VMFS_GUID: [u8; 16] = [
	0x2a, 0xe0, 0x31, 0xaa, 0x0f, 0x40, 0xdb, 0x11, 0x95, 0x90, 0, 0x0c, 0x29, 0x11, 0xd1, 0xb8,
];

pub(super) struct Device {
	file: File,
	path: PathBuf,
	sys: PathBuf,
	wwid: String,
	size: u64,
	sector: u64,
	direct: bool,
}

#[derive(Clone)]
pub(super) struct Partition {
	pub device: Arc<Device>,
	pub start: u64,
	pub size: u64,
}
impl Partition {
	pub fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<()> {
		ensure(
			offset
				.checked_add(buffer.len() as u64)
				.is_some_and(|end| end <= self.size),
			tr!("VMFS bölüm sınırı dışında G/Ç"),
		)?;
		self.device.read(self.start + offset, buffer)
	}
}

impl Device {
	pub fn discover(wwids: &[String]) -> Result<BTreeMap<String, Arc<Self>>> {
		let wanted: BTreeSet<_> = wwids.iter().filter_map(|w| san_wwid(w)).collect();
		let mut result = BTreeMap::new();
		for entry in fs::read_dir("/sys/block")? {
			let entry = entry?;
			let Some(wwid) = dm_wwid(&entry.path())? else {
				continue;
			};
			if wanted.contains(&wwid) {
				ensure(
					!result.contains_key(&wwid),
					tr!("Birden fazla dm-multipath aygıtı bulundu: {}", wwid),
				)?;
				let sys = entry.path().canonicalize()?;
				let alias = fs::read_to_string(sys.join("dm/name"))?;
				let alias = alias.trim();
				ensure(
					!alias.is_empty() && alias != "." && alias != ".." && !alias.contains('/'),
					tr!("Geçersiz dm-multipath aygıt adı"),
				)?;
				let path = Path::new("/dev/mapper").join(alias);
				result.insert(wwid.clone(), Arc::new(Self::open(path, sys, wwid)?));
			}
		}
		for wwid in wanted {
			ensure(
				result.contains_key(&wwid),
				tr!("dm-multipath WWID bulunamadı: {}", wwid),
			)?;
		}
		Ok(result)
	}

	fn open(path: PathBuf, sys: PathBuf, wwid: String) -> Result<Self> {
		ensure(
			cfg!(any(target_arch = "x86_64", target_arch = "x86")),
			tr!("Bu mimaride SAN doğrudan G/Ç desteklenmiyor"),
		)?;
		let file = OpenOptions::new()
			.read(true)
			.custom_flags(O_DIRECT)
			.open(&path)
			.map_err(|e| {
				Error(tr!(
					"SAN aygıtı doğrudan okumaya açılamadı: {} ({e})",
					path.display(),
					e = e
				))
			})?;
		let size = sys_number(&sys.join("size"))?
			.checked_mul(512)
			.ok_or_else(|| Error(tr!("SAN aygıt boyutu geçersiz")))?;
		let sector = sys_number(&sys.join("queue/logical_block_size"))?;
		ensure(
			matches!(sector, 512 | 4096) && size >= 512 && size % sector == 0,
			tr!(
				"SAN aygıt sektör boyutu veya kapasitesi desteklenmiyor: {}",
				path.display()
			),
		)?;
		let dev = Self {
			file,
			path,
			sys,
			wwid,
			size,
			sector,
			direct: true,
		};
		dev.check_identity()?;
		Ok(dev)
	}

	pub fn recheck(&self) -> Result<()> {
		self.check_identity()?;
		ensure(
			fs::read_to_string(self.sys.join("ro"))?.trim() == "1",
			tr!(
				"PVE dm-multipath kaynağı salt okunur olmalı: {}",
				self.path.display()
			),
		)
	}

	fn check_identity(&self) -> Result<()> {
		self.check_pinned()?;
		let current = fs::metadata(&self.path)?;
		ensure(
			current.file_type().is_block_device()
				&& current.rdev() == self.file.metadata()?.rdev()
				&& sys_number(&self.sys.join("size"))? == self.size / 512
				&& sys_number(&self.sys.join("queue/logical_block_size"))? == self.sector,
			tr!(
				"SAN aygıt kimliği veya geometrisi değişti: {}",
				self.path.display()
			),
		)
	}

	pub(super) fn check_pinned(&self) -> Result<()> {
		#[cfg(test)]
		if !self.direct {
			return Ok(());
		}
		let opened = self.file.metadata()?;
		ensure(
			opened.file_type().is_block_device()
				&& sys_device(opened.rdev()).canonicalize()? == self.sys
				&& dm_wwid(&self.sys)?.as_deref() == Some(&self.wwid),
			tr!(
				"SAN aygıt kimliği veya geometrisi değişti: {}",
				self.path.display()
			),
		)
	}

	pub(super) fn blockdev_path(&self) -> String {
		format!("/proc/{}/fd/{}", std::process::id(), self.file.as_raw_fd())
	}

	pub(super) fn check_idle<E: CommandExecutor>(&self, journal: &mut Journal<E>) -> Result<()> {
		#[cfg(test)]
		if !self.direct {
			return Ok(());
		}
		ensure(
			process::find_program("dmsetup"),
			tr!("Eksik araçlar: {}. Paket kurulmadı.", "dmsetup"),
		)?;
		let busy = || {
			tr!(
				"PVE'de kullanılan SAN kaynağı salt okunura çevrilemez: {}",
				self.path.display()
			)
		};
		let mut openers = 1; // Bu okuyucunun sabitlenmiş dosya tanımlayıcısı.
		for entry in fs::read_dir(self.sys.join("holders"))? {
			let holder = entry?.path().canonicalize()?;
			let uuid = fs::read_to_string(holder.join("dm/uuid")).unwrap_or_default();
			ensure(is_partition_map(uuid.trim(), &self.wwid), busy())?;
			ensure(!has_openers(journal, &holder, 0)?, busy())?;
			openers += 1;
		}
		ensure(!has_openers(journal, &self.sys, openers)?, busy())
	}

	pub fn path(&self) -> &Path {
		&self.path
	}

	fn read(&self, offset: u64, bytes: &mut [u8]) -> Result<()> {
		let end = offset
			.checked_add(bytes.len() as u64)
			.ok_or_else(|| Error(tr!("SAN okuma sınırı taştı")))?;
		ensure(
			end <= self.size && bytes.len() <= MAX_READ,
			tr!("SAN okuma sınırı geçersiz"),
		)?;
		if self.direct && !bytes.is_empty() {
			// Sektör-altı VMFS metadata okumalarını cihaz sektörlerine genişlet.
			let base = offset / self.sector * self.sector;
			let size = ((end.div_ceil(self.sector) * self.sector) - base) as usize;
			let prefix = (offset - base) as usize;
			const ALIGN: usize = 4096;
			if prefix == 0 && size == bytes.len() && bytes.as_ptr().align_offset(ALIGN) == 0 {
				self.file.read_exact_at(bytes, base)?;
			} else {
				let mut raw = vec![0u8; size + ALIGN];
				let at = raw.as_ptr().align_offset(ALIGN);
				let block = &mut raw[at..at + size];
				self.file.read_exact_at(block, base)?;
				bytes.copy_from_slice(&block[prefix..prefix + bytes.len()]);
			}
		} else {
			self.file.read_exact_at(bytes, offset)?;
		}
		Ok(())
	}

	pub fn partition(self: &Arc<Self>, number: u32) -> Result<Partition> {
		let result = self.partition_bounds(number);
		let (start, size) = result.map_err(|e| {
			Error(tr!(
				"SAN aygıtı {} bölüm {number}: {e}",
				self.path.display(),
				number = number,
				e = e
			))
		})?;
		Ok(Partition {
			device: Arc::clone(self),
			start,
			size,
		})
	}

	fn partition_bounds(&self, number: u32) -> Result<(u64, u64)> {
		let mut mbr = [0u8; 512];
		self.read(0, &mut mbr)?;
		ensure(
			mbr[510..] == [0x55, 0xaa],
			tr!("VMFS bölüm tablosu bulunamadı"),
		)?;
		let (first, last) = if mbr[446..510].chunks_exact(16).any(|e| e[4] == 0xee) {
			self.gpt(number)?
		} else {
			ensure(
				self.sector == 512 && (1..=4).contains(&number),
				tr!("VMFS için bu MBR bölüm biçimi desteklenmiyor"),
			)?;
			let entry = &mbr[446 + (number as usize - 1) * 16..][..16];
			ensure(entry[4] == 0xfb, tr!("MBR bölüm türü VMware VMFS değil"))?;
			let start = u64::from(le32(entry, 8));
			let count = u64::from(le32(entry, 12));
			ensure(count > 0, tr!("VMFS bölümü boş"))?;
			(start, start + count - 1)
		};
		ensure(
			first > 0 && first <= last && last < self.size / self.sector,
			tr!("VMFS bölüm sınırı geçersiz"),
		)?;
		Ok((first * self.sector, (last + 1 - first) * self.sector))
	}

	fn gpt(&self, number: u32) -> Result<(u64, u64)> {
		let mut header = vec![0; self.sector as usize];
		self.read(self.sector, &mut header)?;
		let n = le32(&header, 12) as usize;
		ensure(
			&header[..8] == b"EFI PART"
				&& (92..=header.len()).contains(&n)
				&& le32(&header, 8) == 0x0001_0000
				&& le64(&header, 24) == 1,
			tr!("GPT başlığı geçersiz"),
		)?;
		let expected = le32(&header, 16);
		header[16..20].fill(0);
		ensure(
			crc32(&header[..n]) == expected,
			tr!("GPT başlık CRC uyuşmuyor"),
		)?;
		let first_usable = le64(&header, 40);
		let last_usable = le64(&header, 48);
		let at = le64(&header, 72);
		let count = le32(&header, 80);
		let stride = le32(&header, 84) as usize;
		ensure(
			(1..=count).contains(&number)
				&& count <= 16384
				&& (128..=4096).contains(&stride)
				&& stride.is_power_of_two()
				&& at >= 2 && at < self.size / self.sector
				&& last_usable < self.size / self.sector
				&& first_usable <= last_usable,
			tr!("GPT bölüm tablosu sınırları geçersiz"),
		)?;
		let size = count as usize * stride;
		ensure(
			size <= 4 * 1024 * 1024 && at + (size as u64).div_ceil(self.sector) <= first_usable,
			tr!("GPT bölüm dizisi geçersiz"),
		)?;
		let mut entries = vec![0u8; size];
		self.read(at * self.sector, &mut entries)?;
		ensure(
			crc32(&entries) == le32(&header, 88),
			tr!("GPT bölüm CRC uyuşmuyor"),
		)?;
		let p = (number as usize - 1) * stride;
		ensure(
			entries[p..p + 16] == VMFS_GUID,
			tr!("GPT bölüm türü VMware VMFS değil"),
		)?;
		let first = le64(&entries, p + 32);
		let last = le64(&entries, p + 40);
		ensure(
			first >= first_usable && first <= last && last <= last_usable,
			tr!("GPT VMFS bölüm aralığı geçersiz"),
		)?;
		ensure(
			entries.chunks_exact(stride).enumerate().all(|(i, entry)| {
				i + 1 == number as usize
					|| entry[..16] == [0; 16]
					|| le64(entry, 40) < first
					|| le64(entry, 32) > last
			}),
			tr!("GPT VMFS bölümü başka bölümle çakışıyor"),
		)?;
		Ok((first, last))
	}

	#[cfg(test)]
	pub fn fixture(path: &Path, sector: u64) -> Result<Arc<Self>> {
		let file = File::open(path)?;
		let size = file.metadata()?.len();
		Ok(Arc::new(Self {
			file,
			path: path.into(),
			sys: PathBuf::new(),
			wwid: String::new(),
			size,
			sector,
			direct: false,
		}))
	}

	#[cfg(test)]
	pub fn image(self: &Arc<Self>) -> Partition {
		Partition {
			device: Arc::clone(self),
			start: 0,
			size: self.size,
		}
	}
}

fn crc32(data: &[u8]) -> u32 {
	let mut crc = !0u32;
	for &b in data {
		crc ^= u32::from(b);
		for _ in 0..8 {
			crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
		}
	}
	!crc
}

fn sys_number(path: &Path) -> Result<u64> {
	fs::read_to_string(path)?
		.trim()
		.parse()
		.map_err(|_| Error(tr!("Linux aygıt bilgisi geçersiz: {}", path.display())))
}

fn dm_wwid(sys: &Path) -> Result<Option<String>> {
	match fs::read_to_string(sys.join("dm/uuid")) {
		Ok(id) => Ok(id.trim().strip_prefix("mpath-").and_then(san_wwid)),
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(e) => Err(e.into()),
	}
}

fn is_partition_map(uuid: &str, wwid: &str) -> bool {
	let Some((partition, parent)) = uuid
		.strip_prefix("part")
		.and_then(|s| s.split_once("-mpath-"))
	else {
		return false;
	};
	partition.parse::<u32>().is_ok_and(|n| n > 0) && san_wwid(parent).as_deref() == Some(wwid)
}

fn has_openers<E: CommandExecutor>(
	journal: &mut Journal<E>,
	sys: &Path,
	allowed: u32,
) -> Result<bool> {
	let dev = fs::read_to_string(sys.join("dev"))?;
	let (major, minor) = dev
		.trim()
		.split_once(':')
		.filter(|(major, minor)| major.parse::<u32>().is_ok() && minor.parse::<u32>().is_ok())
		.ok_or_else(|| Error(tr!("Linux aygıt bilgisi geçersiz: {}", sys.display())))?;
	let open = journal.run(
		"dmsetup",
		[
			"info",
			"-c",
			"--noheadings",
			"-o",
			"open",
			"-j",
			major,
			"-m",
			minor,
		],
	)?;
	let open: u32 = open.trim().parse().map_err(|_| {
		Error(tr!(
			"dm-multipath açık kullanıcı sayısı geçersiz: {}",
			sys.display()
		))
	})?;
	Ok(open > allowed)
}

fn sys_device(dev: u64) -> PathBuf {
	let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & 0xffff_f000);
	let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
	PathBuf::from(format!("/sys/dev/block/{major}:{minor}"))
}

fn ancestors(node: &Path, paths: &mut BTreeSet<PathBuf>) -> Result<()> {
	let node = node.canonicalize()?;
	if !paths.insert(node.clone()) {
		return Ok(());
	}
	ensure(
		paths.len() <= 1024,
		tr!("Linux blok aygıt zinciri çok geniş"),
	)?;
	if node.join("partition").is_file() {
		let parent = node
			.parent()
			.ok_or_else(|| Error(tr!("Bölümün üst aygıtı bulunamadı")))?;
		ancestors(parent, paths)?;
	}
	match fs::read_dir(node.join("slaves")) {
		Ok(dir) => {
			for slave in dir {
				ancestors(&slave?.path(), paths)?;
			}
		}
		Err(e) if e.kind() == io::ErrorKind::NotFound => {}
		Err(e) => return Err(e.into()),
	}
	Ok(())
}

pub(super) fn check_target<'a>(
	path: &Path,
	sources: impl Iterator<Item = &'a Arc<Device>>,
) -> Result<()> {
	let metadata = fs::metadata(path)?;
	let is_block = metadata.file_type().is_block_device();
	let target = sys_device(if is_block {
		metadata.rdev()
	} else {
		metadata.dev()
	});
	if !is_block && !target.exists() {
		// Ağ dosya sistemleri gibi sanal st_dev değerlerinin sysfs girişi yoktur.
		return Ok(());
	}
	let mut target_tree = BTreeSet::new();
	ancestors(&target, &mut target_tree)?;
	let mut source_tree = BTreeSet::new();
	let mut source_ids = BTreeSet::new();
	for source in sources {
		ancestors(&source.sys, &mut source_tree)?;
		source_ids.insert(&source.wwid);
	}
	ensure(
		target_tree.is_disjoint(&source_tree),
		tr!(
			"PVE hedefi kaynak SAN LUN'u ile çakışıyor: {}",
			path.display()
		),
	)?;
	for node in target_tree {
		let disk_name = fs::read_to_string(node.join("device/wwid"));
		let id = match disk_name {
			Ok(value) => esxi_wwid(value.trim()),
			Err(e) if e.kind() == io::ErrorKind::NotFound => None,
			Err(e) => return Err(e.into()),
		};
		let mapped = dm_wwid(&node)?;
		ensure(
			!id.as_ref().is_some_and(|w| source_ids.contains(w))
				&& !mapped.as_ref().is_some_and(|w| source_ids.contains(w)),
			tr!(
				"PVE hedefi kaynak SAN WWID'sini kullanıyor: {}",
				path.display()
			),
		)?;
	}
	Ok(())
}
