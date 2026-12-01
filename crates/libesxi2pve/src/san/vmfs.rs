//! Positional, read-only file access. Only directory entries, inodes and their
//! allocation maps are interpreted; VMware remains the only filesystem writer.
use super::{c_string, le16, le32, le64, lvm::Volume, uuid};
use crate::{Error, Result, ensure, sha256::Sha256};
use std::{
	collections::{BTreeSet, HashMap},
	sync::Arc,
};

const FILE: u32 = 3;
const DIRECTORY: u32 = 2;
const SYSTEM: u32 = 5;
const RESIDENT: u32 = 0x10d1;
const DOUBLE: u32 = 0x10d0;
const FS_DESCRIPTOR: u64 = 0x20_0000;
const ROOT: u32 = 4;
const FBB: u32 = 0x0040_0004;
const FDC: u32 = 0x0080_0004;
const PBC: u32 = 0x00c0_0004;
const SBC: u32 = 0x0100_0004;
const PB2: u32 = 0x0180_0004;
const IO_STEP: usize = 8 * 1024 * 1024;
const MAX_MAP_RUNS: usize = 1_048_576;

#[derive(Clone)]
struct Inode {
	bytes: Vec<u8>,
	address: u32,
	generation: u32,
	kind: u32,
	zla: u32,
	size: u64,
	block: u64,
	tbz_shift: u32,
	offset: u64,
}
struct Resource {
	inode: Inode,
	items: u64,
	clusters: u64,
	groups: u64,
	base: u64,
	group_size: u64,
	item_size: u64,
}
#[derive(Default)]
struct Pointers {
	pages: HashMap<u64, Box<[u8]>>,
	bytes: usize,
}
struct PhysicalBlock {
	offset: u64,
	size: u64,
	tbz: u8,
}

pub(super) struct Vmfs {
	pub uuid: String,
	volume: Arc<Volume>,
	six: bool,
	dense: bool,
	align: usize,
	file_block: u64,
	sub_block: u64,
	large_block: u64,
	sfb_per_cluster: u64,
	cg_offset: u64,
	cg_clusters: u64,
	pb2_start: u64,
	pb2_address: u32,
	resources: [Option<Resource>; 6],
}

#[derive(Debug, PartialEq, Eq)]
struct Run {
	start: u64,
	length: u64,
	at: Option<u64>,
}
pub(super) struct FileView {
	volume: Arc<Volume>,
	runs: Vec<Run>,
	pub size: u64,
	pub fingerprint: String,
}
impl FileView {
	pub fn read(&self, mut offset: u64, mut buf: &mut [u8]) -> Result<()> {
		ensure(
			offset
				.checked_add(buf.len() as u64)
				.is_some_and(|end| end <= self.size),
			tr!("VMFS dosyası sınırı dışında okuma"),
		)?;
		while !buf.is_empty() {
			let i = self.runs.partition_point(|r| r.start + r.length <= offset);
			let r = &self.runs[i];
			let skip = offset - r.start;
			let len = (r.length - skip).min(buf.len().min(IO_STEP) as u64) as usize;
			if let Some(at) = r.at {
				self.volume.read(at + skip, &mut buf[..len])?;
			} else {
				buf[..len].fill(0);
			}
			buf = &mut buf[len..];
			offset += len as u64;
		}
		Ok(())
	}
}

impl Vmfs {
	pub fn open(volume: Arc<Volume>) -> Result<Self> {
		let mut header = [0u8; 512];
		volume.read(FS_DESCRIPTOR, &mut header)?;
		let major = le32(&header, 4);
		let six = major == 24;
		ensure(
			le32(&header, 0) == 0x2fab_f15e && matches!((volume.version, major), (5, 14) | (6, 24)),
			tr!("VMFS5/VMFS6 dosya sistemi başlığı doğrulanamadı"),
		)?;
		let align = if six {
			le32(&header, 0x134) as usize
		} else {
			512
		};
		let file_block = le64(&header, 0xa1);
		let sub_block = u64::from(le32(&header, 0xd9));
		let large_shift = le16(&header, 0x138);
		ensure(
			(512..=65536).contains(&align)
				&& align.is_power_of_two()
				&& (!six || align >= 4096)
				&& (512 * 1024..=8 * 1024 * 1024).contains(&file_block)
				&& file_block.is_power_of_two()
				&& (512..=file_block).contains(&sub_block)
				&& sub_block.is_power_of_two()
				&& large_shift <= 12,
			tr!("VMFS dosya sistemi blok geometrisi desteklenmiyor"),
		)?;
		let mut fs = Self {
			uuid: uuid(&header[9..25]),
			volume,
			six,
			dense: le32(&header, 0x19) & 4 != 0,
			align,
			file_block,
			sub_block,
			large_block: file_block << large_shift,
			sfb_per_cluster: (512 * 1024 * 1024 / file_block).min(8192),
			cg_offset: u64::from(le32(&header, 0xd1)),
			cg_clusters: u64::from(le32(&header, 0xd5)),
			pb2_start: le64(&header, 0xe1),
			pb2_address: le32(&header, 0xe9),
			resources: std::array::from_fn(|_| None),
		};
		ensure(
			(1..=4096).contains(&fs.cg_clusters),
			tr!("VMFS descriptor küme sayısı geçersiz"),
		)?;
		if fs.pb2_start != 0 {
			fs.load_resource(5, if six { PB2 } else { fs.pb2_address })?;
		}
		fs.load_resource(3, PBC)?;
		fs.load_resource(4, FDC)?;
		fs.load_resource(2, SBC)?;
		if six {
			let fbb = fs.system_inode(FBB)?;
			let mut meta = [0u8; 88];
			let mut cache = Pointers::default();
			fs.read_inode(&fbb, 0, &mut meta, 0, &mut cache)?;
			let child = u64::from(le32(&meta, 0x34));
			ensure(child > 0, tr!("VMFS6 küçük dosya bloğu tablosu yok"))?;
			fs.read_inode(&fbb, child, &mut meta, 0, &mut cache)?;
			ensure(
				le32(&meta, 0x20) == 0x7266_6d64 && u64::from(le32(&meta, 0)) == fs.sfb_per_cluster,
				tr!("VMFS6 küçük dosya bloğu geometrisi uyuşmuyor"),
			)?;
		}
		ensure(
			fs.inode(ROOT, &mut Pointers::default())?.kind == DIRECTORY,
			tr!("VMFS kök dizini doğrulanamadı"),
		)?;
		Ok(fs)
	}

	pub fn version(&self) -> u8 {
		if self.six { 6 } else { 5 }
	}
	pub fn identity(&self) -> &str {
		&self.volume.identity
	}
	fn inode_size(&self) -> usize {
		if self.six { 2 * self.align } else { 2048 }
	}
	fn resident_offset(&self) -> usize {
		self.align + 512
	}
	fn word(&self) -> usize {
		if self.six { 8 } else { 4 }
	}
	fn pointer_page(&self) -> usize {
		if self.six {
			self.align.max(65536)
		} else {
			4096
		}
	}

	fn load_resource(&mut self, kind: usize, address: u32) -> Result<()> {
		let inode = self.system_inode(address)?;
		let mut buf = [0u8; 88];
		self.read_inode(&inode, 0, &mut buf, 0, &mut Pointers::default())?;
		let meta = Resource {
			inode,
			items: u64::from(le32(&buf, 0)),
			clusters: u64::from(le32(&buf, 4)),
			groups: u64::from(le32(&buf, 0x18)),
			base: u64::from(le32(&buf, 8)),
			group_size: u64::from(le32(&buf, 0x10)),
			item_size: u64::from(le32(&buf, 0xc)),
		};
		ensure(
			(!self.six || le32(&buf, 0x20) == 0x7266_6d64)
				&& (1..=4096).contains(&meta.clusters)
				&& meta.items <= 4096
				&& (512..=262144).contains(&meta.item_size),
			tr!("VMFS kaynak dosyası üst verisi geçersiz"),
		)?;
		self.resources[kind] = Some(meta);
		Ok(())
	}

	fn system_inode(&self, address: u32) -> Result<Inode> {
		let (cluster, item) = fd_address(address);
		ensure(
			cluster == 0 && address & 7 == 4,
			tr!("Geçersiz VMFS sistem dosyası adresi"),
		)?;
		let base = if self.six {
			(((self.align as u64) << 10) + 0x3f_ffff) & !0xf_ffff
		} else {
			self.file_block * ((self.file_block + 0x3f_ffff) / self.file_block)
		};
		let at = if !self.six && !self.dense && address == self.pb2_address {
			self.pb2_start
		} else {
			base + self.cg_offset
				+ self.cg_clusters * 2 * self.align as u64
				+ item * self.inode_size() as u64
		};
		let inode = self.read_fd(address, at)?;
		ensure(
			inode.kind == SYSTEM && inode.block == self.file_block,
			tr!("VMFS sistem dosyası doğrulanamadı"),
		)?;
		Ok(inode)
	}

	fn read_fd(&self, address: u32, offset: u64) -> Result<Inode> {
		let mut bytes = vec![0u8; self.inode_size()];
		self.volume.read(offset, &mut bytes)?;
		let m = &bytes[self.align..];
		let signature = le32(m, 0x64);
		let kind = le32(m, 0xc);
		let zla = le32(m, 0x44);
		let size = le64(m, 0x14);
		let block = le64(m, 0x1c);
		ensure(
			le32(m, 0) == address
				&& (signature == 0x6664_6d64 || (!self.six && signature == 0))
				&& (1..=6).contains(&kind)
				&& block.is_power_of_two()
				&& (512..=self.large_block).contains(&block)
				&& m[0x89] as u32 == block.trailing_zeros(),
			tr!(
				"VMFS dosya tanımlayıcısı geçersiz: {address:#x}",
				address = address
			),
		)?;
		Ok(Inode {
			address,
			generation: le32(m, 4),
			kind,
			zla,
			size,
			block,
			tbz_shift: le32(m, 0x6c),
			offset,
			bytes,
		})
	}

	fn inode(&self, address: u32, cache: &mut Pointers) -> Result<Inode> {
		ensure(
			address & 7 == 4,
			tr!("Geçersiz VMFS dosya tanımlayıcı adresi"),
		)?;
		let (cluster, item) = fd_address(address);
		let (resource, entry) = self.resource_entry(4, cluster, item)?;
		ensure(
			resource.item_size == self.inode_size() as u64,
			tr!("VMFS dosya tanımlayıcı boyutu uyuşmuyor"),
		)?;
		let (at, available) = self.resolve(&resource.inode, entry, 0, cache)?;
		let at = at
			.filter(|_| available >= resource.item_size)
			.ok_or_else(|| Error(tr!("VMFS dosya tanımlayıcısı ayrılmamış veya bölünmüş")))?;
		self.read_fd(address, at)
	}

	fn resource_entry(&self, kind: usize, cluster: u64, item: u64) -> Result<(&Resource, u64)> {
		let r = self.resources[kind]
			.as_ref()
			.ok_or_else(|| Error(tr!("VMFS kaynak dosyası bulunamadı")))?;
		let group = cluster / r.clusters;
		ensure(
			group < r.groups && item < r.items,
			tr!("VMFS kaynak adresi sınır dışında"),
		)?;
		let within_group = r.clusters * 2 * self.align as u64
			+ ((cluster % r.clusters) * r.items + item) * r.item_size;
		let entry = group
			.checked_mul(r.group_size)
			.and_then(|n| n.checked_add(r.base + within_group))
			.ok_or_else(|| Error(tr!("VMFS kaynak adresi taştı")))?;
		ensure(
			within_group + r.item_size <= r.group_size
				&& entry
					.checked_add(r.item_size)
					.is_some_and(|n| n <= r.inode.size),
			tr!("VMFS kaynak grubu sınırı geçersiz"),
		)?;
		Ok((r, entry))
	}

	fn disk_address(
		&self,
		addr: u64,
		kind: usize,
		depth: u8,
		cache: &mut Pointers,
	) -> Result<PhysicalBlock> {
		match kind {
			1 | 7 => {
				ensure(
					kind != 7 || self.six,
					tr!("VMFS5 büyük dosya bloğu adresi geçersiz"),
				)?;
				let (block, size, tbz) = if !self.six {
					(
						addr >> 6,
						self.file_block,
						if addr & 0x20 != 0 { 255 } else { 0 },
					)
				} else if kind == 7 {
					(
						(addr >> 15) & 0x7fff_ffff,
						self.large_block,
						((addr >> 7) & 0xff) as u8,
					)
				} else {
					let cluster = (addr >> 15) & 0x7fff_ffff;
					let item = addr >> 51;
					ensure(
						item < self.sfb_per_cluster,
						tr!("VMFS6 küçük dosya bloğu küme dışında"),
					)?;
					(
						cluster * self.sfb_per_cluster + item,
						self.file_block,
						((addr >> 7) & 0xff) as u8,
					)
				};
				let offset = block
					.checked_mul(size)
					.filter(|at| {
						at.checked_add(size)
							.is_some_and(|end| end <= self.volume.size)
					})
					.ok_or_else(|| Error(tr!("VMFS veri bloğu birim sınırı dışında")))?;
				Ok(PhysicalBlock { offset, size, tbz })
			}
			2 | 3 | 5 => {
				let (cluster, item) = if self.six {
					((addr >> 6) & 0xf_ffff_ffff, addr >> 56)
				} else {
					let dense = if kind == 2 && self.dense {
						(addr & 0x18) << 1
					} else {
						0
					};
					((addr >> 6) & 0x3f_ffff, (addr >> 28) | dense)
				};
				let (r, offset) = self.resource_entry(kind, cluster, item)?;
				let (at, available) = self.resolve(&r.inode, offset, depth + 1, cache)?;
				let offset = at
					.filter(|_| available >= r.item_size)
					.ok_or_else(|| Error(tr!("VMFS kaynak bloğu ayrılmamış veya bölünmüş")))?;
				Ok(PhysicalBlock {
					offset,
					size: r.item_size,
					tbz: 0,
				})
			}
			_ => Err(Error(tr!("VMFS blok adres türü desteklenmiyor: {}", kind))),
		}
	}

	fn pointer(&self, addr: u64, index: u64, depth: u8, cache: &mut Pointers) -> Result<u64> {
		let page_size = self.pointer_page();
		if !cache.pages.contains_key(&addr) {
			let kind = (addr & 7) as usize;
			let block = self.disk_address(addr, kind, depth, cache)?;
			ensure(
				block.size >= page_size as u64,
				tr!("VMFS dolaylı işaretçi sayfası eksik"),
			)?;
			ensure(
				block.tbz == 0,
				tr!("VMFS dolaylı işaretçi sayfası sıfır bloğa başvuruyor"),
			)?;
			let mut page = vec![0u8; page_size].into_boxed_slice();
			self.volume.read(block.offset, &mut page)?;
			if cache.bytes + page_size > IO_STEP {
				cache.pages.clear();
				cache.bytes = 0;
			}
			cache.pages.insert(addr, page);
			cache.bytes += page_size;
		}
		self.word_at(&cache.pages[&addr], index)
	}

	fn word_at(&self, data: &[u8], index: u64) -> Result<u64> {
		let width = self.word();
		ensure(
			index < (data.len() / width) as u64,
			tr!("VMFS dosya işaretçisi dizi dışında"),
		)?;
		let offset = index as usize * width;
		Ok(if self.six {
			le64(data, offset)
		} else {
			u64::from(le32(data, offset))
		})
	}

	fn block_address(
		&self,
		inode: &Inode,
		index: u64,
		depth: u8,
		cache: &mut Pointers,
	) -> Result<(u64, u64)> {
		let ptrs = (self.pointer_page() / self.word()) as u64;
		let start = if !self.six {
			1024
		} else {
			self.inode_size()
				- if self.align == 4096 {
					2560
				} else {
					self.align / 2
				}
		};
		let (width, levels) = match inode.zla {
			1 | 2 => (1, 0),
			3 | 5 => (ptrs, 1),
			DOUBLE => (ptrs * ptrs, 2),
			_ => {
				return Err(Error(tr!(
					"VMFS dosya yerleşimi desteklenmiyor: {zla:#x}",
					zla = inode.zla
				)));
			}
		};
		let mut addr = self.word_at(&inode.bytes[start..], index / width)?;
		let mut i = index % width;
		if addr == 0 {
			return Ok((0, width - i));
		}
		if levels == 2 {
			addr = self.pointer(addr, i / ptrs, depth, cache)?;
			i %= ptrs;
			if addr == 0 {
				return Ok((0, ptrs - i));
			}
		}
		if levels > 0 {
			addr = self.pointer(addr, i, depth, cache)?;
		}
		Ok((addr, 1))
	}

	fn resolve(
		&self,
		inode: &Inode,
		offset: u64,
		depth: u8,
		cache: &mut Pointers,
	) -> Result<(Option<u64>, u64)> {
		ensure(
			depth < 12 && offset < inode.size,
			tr!("VMFS dosya adresi döngülü veya sınır dışında"),
		)?;
		if inode.zla == RESIDENT {
			ensure(
				inode.size <= (self.inode_size() - self.resident_offset()) as u64,
				tr!("VMFS yerleşik veri boyutu geçersiz"),
			)?;
			return Ok((
				Some(inode.offset + self.resident_offset() as u64 + offset),
				inode.size - offset,
			));
		}
		let logical = inode.block;
		let logical_skip = offset % logical;
		let (addr, count) = self.block_address(inode, offset / logical, depth, cache)?;
		if addr == 0 {
			let span = count.saturating_mul(logical) - logical_skip;
			return Ok((None, span.min(inode.size - offset)));
		}
		let kind = (addr & 7) as usize;
		ensure(
			matches!(kind, 1 | 2 | 7),
			tr!("VMFS dosya veri işaretçisi türü geçersiz"),
		)?;
		let block = self.disk_address(addr, kind, depth, cache)?;
		let physical = block.size;
		// VMFS6 regular files can use small-block slots to address large blocks.
		// Select the slot with the inode's size, then use the addressed block's size
		// for the offset on disk. Stop at the next slot and resolve its own pointer.
		let geometry_matches = match kind {
			2 => physical == logical && physical == self.sub_block,
			7 if self.six && inode.kind == FILE => {
				physical == logical || logical == self.file_block
			}
			_ => physical == logical,
		};
		ensure(
			geometry_matches,
			tr!(
				"VMFS dosya veri bloğu geometrisi uyuşmuyor (inode={inode:#x}, düzen={layout:#x}, ofset={offset}, adres={address:#x}, mantıksal blok={logical}, fiziksel blok={physical})",
				inode = inode.address,
				layout = inode.zla,
				offset = offset,
				address = addr,
				logical = logical,
				physical = physical
			),
		)?;
		// A single TBZ unit the size of the logical slot uses only bit zero.
		// In a large physical block, adjacent slots can have different TBZ states.
		let single_tbz_unit =
			self.six && inode.kind == FILE && inode.tbz_shift == logical.trailing_zeros();
		ensure(
			matches!(block.tbz, 0 | 0xff) || (block.tbz == 1 && single_tbz_unit),
			tr!(
				"VMFS6 kısmi sıfırlama (TBZ) maskesi desteklenmiyor: {tbz:#x} (inode={inode:#x}, ofset={offset}, mantıksal blok={logical}, TBZ kaydırması={shift})",
				tbz = block.tbz,
				inode = inode.address,
				offset = offset,
				logical = logical,
				shift = inode.tbz_shift
			),
		)?;
		let physical_skip = offset % physical;
		Ok((
			(block.tbz == 0).then_some(block.offset + physical_skip),
			(logical - logical_skip)
				.min(physical - physical_skip)
				.min(inode.size - offset),
		))
	}

	fn read_inode(
		&self,
		inode: &Inode,
		mut offset: u64,
		mut buf: &mut [u8],
		depth: u8,
		cache: &mut Pointers,
	) -> Result<()> {
		ensure(
			offset
				.checked_add(buf.len() as u64)
				.is_some_and(|end| end <= inode.size),
			tr!("VMFS üst veri dosyası sınırı dışında okuma"),
		)?;
		while !buf.is_empty() {
			let (at, left) = self.resolve(inode, offset, depth, cache)?;
			let at = at.ok_or_else(|| Error(tr!("VMFS üst veri dosyasında ayrılmamış blok")))?;
			let len = left.min(buf.len() as u64) as usize;
			self.volume.read(at, &mut buf[..len])?;
			buf = &mut buf[len..];
			offset += len as u64;
		}
		Ok(())
	}

	fn lookup(&self, dir: &Inode, name: &str, cache: &mut Pointers) -> Result<Inode> {
		ensure(
			dir.kind == DIRECTORY,
			tr!("VMFS yol öğesi dizin değil: {}", name),
		)?;
		let mut found = None;
		let mut consider = |entry: &[u8], name_start: usize, name_size: usize| {
			let address = le32(entry, 4);
			if address != 0
				&& c_string(&entry[name_start..name_start + name_size]) == name.as_bytes()
			{
				ensure(
					found.is_none(),
					tr!("VMFS dizininde yinelenen dosya adı: {}", name),
				)?;
				found = Some((address, le32(entry, 8)));
			}
			Ok(())
		};
		if self.six {
			self.dir6(dir, cache, |entry| consider(entry, 24, 256))?;
		} else {
			ensure(
				dir.size.is_multiple_of(140) && dir.size <= 64 * 1024 * 1024,
				tr!("VMFS5 dizin boyutu geçersiz"),
			)?;
			// Toplu okuma, bir dizin girdisi başına FC isteğini önler.
			let mut position = 0;
			let mut buf = vec![0; 140 * 1024];
			while position < dir.size {
				let count = (dir.size - position).min(buf.len() as u64) as usize;
				self.read_inode(dir, position, &mut buf[..count], 0, cache)?;
				for entry in buf[..count].chunks_exact(140) {
					consider(entry, 12, 128)?;
				}
				position += count as u64;
			}
		}
		let (address, generation) =
			found.ok_or_else(|| Error(tr!("VMFS dosyası bulunamadı: {}", name)))?;
		let inode = self.inode(address, cache)?;
		ensure(
			inode.generation == generation,
			tr!("VMFS dosya nesli dizin girdisiyle uyuşmuyor: {}", name),
		)?;
		Ok(inode)
	}

	fn dir6(
		&self,
		dir: &Inode,
		cache: &mut Pointers,
		mut visit: impl FnMut(&[u8]) -> Result<()>,
	) -> Result<()> {
		const HEADER: u64 = 65536;
		const BLOCK_HEADER: usize = 64;
		const ENTRY: usize = 288;
		let mut header = [0u8; 528];
		self.read_inode(dir, 0, &mut header, 0, cache)?;
		let groups = le32(&header, 12) as usize;
		ensure(
			matches!(le32(&header, 0), 0xf5_0001 | 0xfd_c001)
				&& groups <= 128
				&& dir.size >= HEADER,
			tr!("VMFS6 dizin başlığı geçersiz"),
		)?;
		let mut map = vec![0u8; self.align];
		let mut block = vec![0u8; self.align];
		let mut seen = BTreeSet::new();
		let mut traversed = 0;
		for i in 0..groups {
			let page = u64::from(le32(&header, 16 + 4 * i));
			ensure(
				seen.insert(page),
				tr!("VMFS6 dizin ayırma haritası yinelenmiş"),
			)?;
			self.read_inode(dir, HEADER + page * self.align as u64, &mut map, 0, cache)?;
			ensure(
				le16(&map, 2) == 3,
				tr!("VMFS6 dizin ayırma haritası geçersiz"),
			)?;
			for (slot, code) in map[BLOCK_HEADER..]
				.iter()
				.flat_map(|b| [b >> 4, b & 15])
				.enumerate()
			{
				// Bit 2 marks available entry slots, even in a populated block.
				if code & 3 != 1 || code & 8 != 0 {
					continue;
				}
				traversed += 1;
				ensure(
					traversed <= 16384,
					tr!("VMFS6 dizin taraması sınırı aşıldı"),
				)?;
				let block_index = i * 2 * (self.align - BLOCK_HEADER) + slot;
				self.read_inode(
					dir,
					HEADER + block_index as u64 * self.align as u64,
					&mut block,
					0,
					cache,
				)?;
				let slots = le16(&block, 4) as usize;
				ensure(
					le16(&block, 2) == 1
						&& slots <= 448 && BLOCK_HEADER + slots * ENTRY <= block.len(),
					tr!("VMFS6 dizin girdisi bloğu geçersiz"),
				)?;
				for n in 0..slots {
					if block[8 + n / 8] & (1 << (n % 8)) == 0 {
						let offset = BLOCK_HEADER + n * ENTRY;
						visit(&block[offset..offset + ENTRY])?;
					}
				}
			}
		}
		Ok(())
	}

	pub fn open_file(&self, path: &str) -> Result<FileView> {
		let mut cache = Pointers::default();
		let mut inode = self.inode(ROOT, &mut cache)?;
		let mut path_ids = vec![(inode.address, inode.generation)];
		for (i, part) in path.split('/').enumerate() {
			ensure(
				i < 64 && !matches!(part, "" | "." | ".."),
				tr!("VMFS dosya yolu geçersiz"),
			)?;
			inode = self.lookup(&inode, part, &mut cache)?;
			path_ids.push((inode.address, inode.generation));
		}
		ensure(
			inode.kind == FILE && inode.size > 0,
			tr!("VMFS tekil normal dosya bekleniyor: {}", path),
		)?;
		let mut digest = Sha256::new();
		digest.update(self.volume.identity.as_bytes());
		for (address, generation) in path_ids {
			digest.update(&address.to_le_bytes());
			digest.update(&generation.to_le_bytes());
		}
		digest.update(&inode.size.to_le_bytes());
		digest.update(&inode.bytes[self.align + 0x2c..self.align + 0x34]); // mtime, ctime
		if inode.zla == RESIDENT {
			digest.update(&inode.bytes[self.resident_offset()..]);
		}
		let mut runs: Vec<Run> = Vec::new();
		let mut offset = 0;
		while offset < inode.size {
			let (at, length) = self.resolve(&inode, offset, 0, &mut cache)?;
			let merged = runs
				.last_mut()
				.filter(|last| last.at.map(|a| a + last.length) == at);
			if let Some(previous) = merged {
				previous.length += length;
			} else {
				ensure(
					runs.len() < MAX_MAP_RUNS,
					tr!("VMFS dosya blok haritası çok parçalı"),
				)?;
				runs.push(Run {
					start: offset,
					length,
					at,
				});
			}
			offset += length;
		}
		for run in &runs {
			digest.update(&run.start.to_le_bytes());
			digest.update(&run.length.to_le_bytes());
			digest.update(&run.at.unwrap_or(u64::MAX).to_le_bytes());
		}
		Ok(FileView {
			volume: self.volume.clone(),
			size: inode.size,
			fingerprint: digest.hex(),
			runs,
		})
	}
}

fn fd_address(a: u32) -> (u64, u64) {
	(u64::from((a >> 6) & 0xffff), u64::from(a >> 22))
}
