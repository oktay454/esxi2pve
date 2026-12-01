//! VMFS volume management. A partition may hold several physical allocation records.
use super::{Extent, c_string, device::Partition, esxi_wwid, le32, le64};
use crate::{Error, Result, ensure, sha256::Sha256};
use std::collections::BTreeSet;

const HEADER: u64 = 0x10_0000;
const MAGIC: u32 = 0xc001_d00d;
const PE_BYTES: u64 = 256 * 1024 * 1024;
const PE_PER_TABLE: usize = 8192;
const PE_RECORD: usize = 128;
const METADATA_RESERVE: u64 = 1024 * 512;

struct Member {
	index: usize,
	partition: Partition,
	version: u32,
	device_id: [u8; 16],
	volume_id: [u8; 20],
	slot: u32,
	generation: u64,
	size: u64,
	first: u64,
	last: u64,
	devices: u32,
	alignment: u64,
	entries: usize,
	maps: usize,
	data_start: u64,
	more: u64,
}
impl Member {
	fn read(index: usize, partition: Partition) -> Result<Self> {
		let mut header = [0; 512];
		partition.read(HEADER, &mut header)?;
		let version = le32(&header, 4);
		ensure(
			le32(&header, 0) == MAGIC && matches!(version, 5 | 6) && le32(&header, 0x66) == 1,
			tr!("Tek mantıksal birimli VMware LVM5/LVM6 bekleniyor"),
		)?;
		ensure(
			le32(&header, 0xd2) & 1 == 0,
			tr!("VMFS-L kaynak olarak desteklenmiyor"),
		)?;
		let alignment = if version == 5 {
			512
		} else {
			u64::from(le32(&header, 0xca))
		};
		ensure(
			(512..=65536).contains(&alignment) && alignment.is_power_of_two(),
			tr!("VMware LVM üst veri hizalaması geçersiz"),
		)?;
		let mut lv = [0; 512];
		partition.read(HEADER + alignment, &mut lv)?;
		let size = le64(&lv, 0);
		let first = le64(&lv, 0x78);
		let last = le64(&lv, 0x80);
		let devices = le32(&lv, 0x90);
		let entries = le32(&header, 0x6a) as usize;
		ensure(
			le32(&lv, 0x10) == 1
				&& size > 0 && size.is_multiple_of(PE_BYTES)
				&& first <= last
				&& last < size / PE_BYTES
				&& (1..=32).contains(&devices)
				&& (1..=262_144).contains(&entries),
			tr!("VMware LVM birim durumu veya extent aralığı geçersiz"),
		)?;
		Ok(Self {
			index,
			partition,
			version,
			device_id: header[0x82..0x92].try_into().expect("device UUID field"),
			volume_id: lv[0x54..0x68].try_into().expect("volume ID field"),
			slot: le32(&lv, 0x70),
			generation: le64(&lv, 8),
			size,
			first,
			last,
			devices,
			alignment,
			entries,
			maps: (le32(&header, 0xbe) as usize).max(1),
			data_start: le64(&header, 0x7a),
			more: le64(&header, 0xc2),
		})
	}

	fn check_names(&self, extents: &[Extent]) -> Result<()> {
		let mut table = vec![0; extents.len() * 256];
		self.partition.read(
			HEADER + self.alignment + METADATA_RESERVE - 32 * 256,
			&mut table,
		)?;
		for (entry, expected) in table.chunks_exact(256).zip(extents) {
			let identity = std::str::from_utf8(c_string(entry))
				.ok()
				.and_then(|s| s.rsplit_once(':'))
				.and_then(|(name, part)| Some((esxi_wwid(name)?, part.parse::<u32>().ok()?)));
			ensure(
				identity.as_ref().is_some_and(|(wwid, part)| {
					wwid == &expected.wwid && *part == expected.partition
				}),
				tr!(
					"VMware LVM aygıt tablosu ESXi extent {ordinal} ile uyuşmuyor",
					ordinal = expected.ordinal
				),
			)?;
		}
		Ok(())
	}

	fn records(&self, disk: usize) -> Result<Vec<Run>> {
		let mut remaining = self.entries;
		let mut base = HEADER;
		let mut maps = self.maps;
		let mut data_start = self.data_start;
		let mut next = self.more;
		let mut seen = BTreeSet::new();
		let mut out = Vec::new();
		let bitmap = self.alignment.max(1024);
		while remaining > 0 {
			ensure(
				(1..=8).contains(&maps) && seen.insert(base) && seen.len() <= 64,
				tr!("VMware LVM extent tablosu döngülü veya geçersiz"),
			)?;
			for table in 0..maps {
				let count = remaining.min(PE_PER_TABLE);
				let start = base
					.checked_add(
						self.alignment
							+ METADATA_RESERVE + bitmap
							+ table as u64 * (bitmap + (PE_PER_TABLE * PE_RECORD) as u64),
					)
					.ok_or_else(|| Error(tr!("VMware LVM extent tablosu sınırı taştı")))?;
				let mut records = vec![0u8; count * PE_RECORD];
				self.partition.read(start, &mut records)?;
				for record in records.chunks_exact(PE_RECORD) {
					ensure(record[0] <= 1, tr!("VMware LVM extent durumu geçersiz"))?;
					if record[0] == 0 || le32(record, 5) != self.slot {
						continue;
					}
					let physical = le64(record, 9);
					let logical = le64(record, 17);
					let length = le64(record, 25);
					ensure(
						le32(record, 33) == 1
							&& length > 0 && length.is_multiple_of(PE_BYTES)
							&& logical.is_multiple_of(PE_BYTES)
							&& physical.is_multiple_of(512)
							&& physical >= data_start
							&& physical
								.checked_add(length)
								.is_some_and(|end| end <= self.partition.size)
							&& logical >= self.first * PE_BYTES
							&& logical
								.checked_add(length)
								.is_some_and(|end| end <= (self.last + 1) * PE_BYTES),
						tr!("VMware LVM fiziksel extent sınırı veya biçimi geçersiz"),
					)?;
					out.push(Run {
						logical,
						physical,
						length,
						disk,
					});
				}
				remaining -= count;
				if remaining == 0 {
					break;
				}
			}
			if remaining > 0 {
				ensure(
					self.version == 6 && next != 0,
					tr!("VMware LVM extent tablosu eksik"),
				)?;
				let mut extended = [0u8; 24];
				self.partition.read(next, &mut extended)?;
				ensure(
					le32(&extended, 0) == MAGIC,
					tr!("Genişletilmiş VMware LVM başlığı geçersiz"),
				)?;
				base = next;
				maps = le32(&extended, 4) as usize;
				data_start = le64(&extended, 8);
				next = le64(&extended, 16);
			}
		}
		out.sort_unstable_by_key(|e| e.physical);
		ensure(
			out.windows(2)
				.all(|pair| pair[0].physical + pair[0].length <= pair[1].physical),
			tr!("VMware LVM fiziksel extent aralığı çakışıyor"),
		)?;
		Ok(out)
	}
}

#[derive(Debug)]
struct Run {
	logical: u64,
	physical: u64,
	length: u64,
	disk: usize,
}

pub(super) struct Volume {
	pub size: u64,
	pub version: u32,
	pub identity: String,
	partitions: Vec<Partition>,
	runs: Vec<Run>,
}
impl Volume {
	pub fn open(parts: Vec<Partition>, expected: Option<&[Extent]>) -> Result<Self> {
		let mut members = parts
			.into_iter()
			.enumerate()
			.map(|(i, p)| Member::read(i, p))
			.collect::<Result<Vec<_>>>()?;
		members.sort_unstable_by_key(|member| member.first);
		let head = members
			.first()
			.ok_or_else(|| Error(tr!("VMware LVM aygıtı yok")))?;
		let size = head.size;
		let version = head.version;
		let mut devices = BTreeSet::new();
		let mut next = 0;
		for (index, member) in members.iter().enumerate() {
			ensure(
				member.size == size
					&& member.version == version
					&& member.volume_id == head.volume_id
					&& member.generation == head.generation
					&& member.devices as usize == members.len()
					&& member.first == next
					&& devices.insert(member.device_id)
					&& (expected.is_none() || member.index == index),
				tr!("VMware LVM UUID, aygıt sayısı veya extent sırası ESXi ile uyuşmuyor"),
			)?;
			next = member.last + 1;
		}
		if let Some(extents) = expected {
			ensure(
				extents.len() == members.len(),
				tr!("VMware LVM extent sayısı uyuşmuyor"),
			)?;
			head.check_names(extents)?;
		}
		let mut digest = Sha256::new();
		digest.update(&head.volume_id);
		digest.update(&head.generation.to_le_bytes());
		let mut runs: Vec<Run> = Vec::new();
		let mut partitions = Vec::new();
		for (disk, member) in members.into_iter().enumerate() {
			digest.update(&member.device_id);
			digest.update(&member.partition.start.to_le_bytes());
			digest.update(&member.partition.size.to_le_bytes());
			let mut records = member.records(disk)?;
			records.sort_unstable_by_key(|e| e.logical);
			for run in records {
				let next = runs.last().map_or(0, |r| r.logical + r.length);
				ensure(
					run.logical == next,
					tr!("VMware LVM mantıksal extent dizisi boşluklu veya çakışıyor"),
				)?;
				digest.update(&run.logical.to_le_bytes());
				digest.update(&run.length.to_le_bytes());
				digest.update(&run.physical.to_le_bytes());
				if let Some(last) = runs.last_mut()
					&& run.disk == last.disk
					&& last.physical + last.length == run.physical
				{
					last.length += run.length;
				} else {
					runs.push(run);
				}
			}
			partitions.push(member.partition);
		}
		ensure(
			runs.last().is_some_and(|r| r.logical + r.length == size),
			tr!("VMware LVM kapsaması eksik"),
		)?;
		Ok(Self {
			size,
			version,
			identity: digest.hex(),
			partitions,
			runs,
		})
	}

	pub fn read(&self, mut offset: u64, mut bytes: &mut [u8]) -> Result<()> {
		ensure(
			offset
				.checked_add(bytes.len() as u64)
				.is_some_and(|end| end <= self.size),
			tr!("VMware LVM birimi dışında okuma"),
		)?;
		while !bytes.is_empty() {
			let index = self
				.runs
				.partition_point(|r| r.logical + r.length <= offset);
			let run = &self.runs[index];
			let skip = offset - run.logical;
			let len = (run.length - skip).min(bytes.len() as u64) as usize;
			self.partitions[run.disk].read(run.physical + skip, &mut bytes[..len])?;
			bytes = &mut bytes[len..];
			offset += len as u64;
		}
		Ok(())
	}
}
