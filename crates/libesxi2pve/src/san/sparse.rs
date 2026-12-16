//! VMDK zincirinin QEMU'dan bağımsız yerel çözümleyicisi. VMFS/FLAT taban ile
//! VMFSSPARSE (COWD) ve SESPARSE katmanlarının ayırma tablolarını okur; zinciri
//! tek bir sanal disk haritasına indirger. Kurallar QEMU vmdk sürücüsünün
//! okuma anlamını izler: ayrılmamış grain alt katmana düşer, sıfır grain alt
//! katmanı örter. Tanınmayan her alan veya sınır dışı başvuru hatadır.
use super::{le32, le64};
use crate::{Error, Result, ensure};

const SECTOR: u64 = 512;
const SESPARSE_MAGIC: u64 = 0xcafe_babe;
const SESPARSE_VERSION: u64 = 0x2_0000_0001;
const SESPARSE_VOLATILE_MAGIC: u64 = 0xcafe_cafe;
const SESPARSE_GRAIN_SECTORS: u64 = 8;
const SESPARSE_TABLE_SECTORS: u64 = 64;
const TABLE_ENTRIES: u64 = 4096;
const COWD_MAX_GRAIN_SECTORS: u64 = 0x20_0000;
/// Bellek sınırı: bir zincirin çözülmüş harita parçası sayısı.
pub(crate) const MAX_RUNS: usize = 16 * 1024 * 1024;

/// Konuma göre okunabilen, boyutu sabit kaynak dosya.
pub(crate) trait Source: Send + Sync {
	fn size(&self) -> u64;
	fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
}

impl Source for Box<dyn Source> {
	fn size(&self) -> u64 {
		(**self).size()
	}
	fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
		(**self).read_at(offset, buf)
	}
}

impl<S: Source + 'static> Disk<S> {
	/// Dosya türünü silerek NBD sunucusuna verilebilir hale getirir.
	pub fn boxed(self) -> Disk<Box<dyn Source>> {
		Disk {
			size: self.size,
			runs: self.runs,
			files: self
				.files
				.into_iter()
				.map(|f| Box::new(f) as Box<dyn Source>)
				.collect(),
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
	Zero,
	Data { file: usize, offset: u64 },
}

/// Sanal diskte `[start, start + length)` aralığı. `depth` 0 en üst katmandır.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Run {
	pub start: u64,
	pub length: u64,
	pub place: Place,
	pub depth: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtentKind {
	Flat { offset: u64 },
	VmfsSparse,
	SeSparse,
}

/// Bir katmandaki sıralı extentler: tür, sektör sayısı ve zincir dosya numarası.
pub(crate) struct LayerExtent<'a> {
	pub kind: ExtentKind,
	pub sectors: u64,
	pub file: usize,
	pub source: &'a dyn Source,
}

fn push(out: &mut Vec<Run>, run: Run) -> Result<()> {
	if run.length == 0 {
		return Ok(());
	}
	if let Some(last) = out.last_mut()
		&& last.start + last.length == run.start
		&& last.depth == run.depth
	{
		let joined = match (last.place, run.place) {
			(Place::Zero, Place::Zero) => true,
			(Place::Data { file: a, offset: x }, Place::Data { file: b, offset: y }) => {
				a == b && x + last.length == y
			}
			_ => false,
		};
		if joined {
			last.length += run.length;
			return Ok(());
		}
	}
	ensure(
		out.len() < MAX_RUNS,
		tr!("Yerel VMDK haritası bellek sınırını aşıyor"),
	)?;
	out.push(run);
	Ok(())
}

fn read_vec(source: &dyn Source, offset: u64, length: u64) -> Result<Vec<u8>> {
	ensure(
		offset
			.checked_add(length)
			.is_some_and(|end| end <= source.size())
			&& length <= 64 * 1024 * 1024,
		tr!("Sparse VMDK meta verisi dosya sınırı dışında"),
	)?;
	let mut bytes = vec![0; length as usize];
	source.read_at(offset, &mut bytes)?;
	Ok(bytes)
}

fn sectors_to_bytes(sectors: u64) -> Result<u64> {
	sectors
		.checked_mul(SECTOR)
		.ok_or_else(|| Error(tr!("Sparse VMDK alanı taştı")))
}

/// Bir SESPARSE extentindeki ayrılmış ve sıfır grainleri döndürür.
fn sesparse(
	source: &dyn Source,
	file: usize,
	base: u64,
	sectors: u64,
	out: &mut Vec<Run>,
) -> Result<()> {
	let header = read_vec(source, 0, SECTOR)?;
	let field = |i: usize| le64(&header, i * 8);
	let invalid = || Error(tr!("SESPARSE başlığı desteklenmiyor veya bozuk"));
	if field(0) != SESPARSE_MAGIC
		|| field(1) != SESPARSE_VERSION
		|| field(2) != sectors
		|| field(3) != SESPARSE_GRAIN_SECTORS
		|| field(4) != SESPARSE_TABLE_SECTORS
		|| field(5) != 0
	{
		return Err(invalid());
	}
	ensure(
		header[208..].iter().all(|&b| b == 0),
		tr!("SESPARSE başlığı desteklenmiyor veya bozuk"),
	)?;
	ensure(
		matches!(field(6), 0 | 0x200) && (7..10).all(|i| field(i) == 0),
		tr!(
			"SESPARSE ayrılmış başlık alanları sıfır değil: {:#x} {:#x} {:#x} {:#x}",
			field(6),
			field(7),
			field(8),
			field(9)
		),
	)?;
	// Uçucu başlık, günlük başlığı, günlük, dizin, tablolar, boş bitmap,
	// geri harita ve grain alanı: her biri boş olmayan ve dosyada kalan alan.
	let size = source.size();
	for pair in (10..26).step_by(2) {
		let (offset, length) = (field(pair), field(pair + 1));
		let end = offset
			.checked_add(length)
			.and_then(|end| end.checked_mul(SECTOR));
		ensure(
			offset > 0 && length > 0 && end.is_some(),
			tr!("SESPARSE başlığı desteklenmiyor veya bozuk"),
		)?;
		// Grain alanı dosyada seyrek olabilir; ayrılan grain ayrıca sınanır.
		if pair != 24 {
			ensure(
				end.is_some_and(|end| end <= size),
				tr!("Sparse VMDK meta verisi dosya sınırı dışında"),
			)?;
		}
	}
	let volatile = read_vec(source, sectors_to_bytes(field(10))?, SECTOR)?;
	ensure(
		le64(&volatile, 0) == SESPARSE_VOLATILE_MAGIC && le64(&volatile, 24) == 0,
		tr!("SESPARSE uçucu başlığı geçersiz veya günlük yeniden oynatılmamış"),
	)?;
	let (gd_offset, gd_sectors) = (field(16), field(17));
	let (gt_offset, gt_sectors) = (field(18), field(19));
	let (grains_offset, grains_sectors) = (field(24), field(25));
	let table_grains = TABLE_ENTRIES;
	let grains = sectors.div_ceil(SESPARSE_GRAIN_SECTORS);
	let tables = grains.div_ceil(table_grains);
	ensure(
		tables <= gd_sectors * SECTOR / 8,
		tr!("SESPARSE grain dizini kapasiteyi kapsamıyor"),
	)?;
	let directory = read_vec(source, sectors_to_bytes(gd_offset)?, tables * 8)?;
	let capacity = sectors_to_bytes(sectors)?;
	for table in 0..tables {
		let entry = le64(&directory, table as usize * 8);
		if entry == 0 {
			continue;
		}
		ensure(
			entry >> 32 == 0x1000_0000,
			tr!("SESPARSE grain dizini girdisi geçersiz: {:#x}", entry),
		)?;
		let index = entry & 0xffff_ffff;
		ensure(
			(index + 1) * SESPARSE_TABLE_SECTORS <= gt_sectors,
			tr!("SESPARSE grain tablosu alan dışında"),
		)?;
		let bytes = read_vec(
			source,
			sectors_to_bytes(gt_offset + index * SESPARSE_TABLE_SECTORS)?,
			table_grains * 8,
		)?;
		for slot in 0..table_grains {
			let grain = table * table_grains + slot;
			if grain >= grains {
				break;
			}
			let value = le64(&bytes, slot as usize * 8);
			let start = grain * SESPARSE_GRAIN_SECTORS * SECTOR;
			let length = (SESPARSE_GRAIN_SECTORS * SECTOR).min(capacity - start);
			let place = match value >> 60 {
				0 => {
					ensure(
						value == 0,
						tr!("SESPARSE grain girdisi geçersiz: {:#x}", value),
					)?;
					continue;
				}
				// 1: SCSI UNMAP ile boşaltılmış, 2: sıfır grain.
				1 | 2 => Place::Zero,
				3 => {
					let cluster = ((value & 0x0fff_0000_0000_0000) >> 48)
						| ((value & 0x0000_ffff_ffff_ffff) << 12);
					let offset = cluster
						.checked_mul(SESPARSE_GRAIN_SECTORS)
						.filter(|s| s + SESPARSE_GRAIN_SECTORS <= grains_sectors)
						.and_then(|s| s.checked_add(grains_offset))
						.and_then(|s| s.checked_mul(SECTOR))
						.filter(|offset| offset + length <= size)
						.ok_or_else(|| Error(tr!("SESPARSE grain verisi dosya dışında")))?;
					Place::Data { file, offset }
				}
				_ => {
					return Err(Error(tr!("SESPARSE grain girdisi geçersiz: {:#x}", value)));
				}
			};
			push(
				out,
				Run {
					start: base + start,
					length,
					place,
					depth: 0,
				},
			)?;
		}
	}
	Ok(())
}

/// Bir VMFSSPARSE (COWD) extentindeki ayrılmış grainleri döndürür.
fn vmfs_sparse(
	source: &dyn Source,
	file: usize,
	base: u64,
	sectors: u64,
	out: &mut Vec<Run>,
) -> Result<()> {
	let header = read_vec(source, 0, SECTOR)?;
	let grain_sectors = u64::from(le32(&header, 16));
	let gd_offset = u64::from(le32(&header, 20));
	let gd_entries = u64::from(le32(&header, 24));
	ensure(
		&header[..4] == b"COWD"
			&& u64::from(le32(&header, 12)) == sectors
			&& (1..=COWD_MAX_GRAIN_SECTORS).contains(&grain_sectors)
			&& gd_offset > 0,
		tr!("VMFSSPARSE başlığı desteklenmiyor veya bozuk"),
	)?;
	let table_sectors = TABLE_ENTRIES * grain_sectors;
	let tables = sectors.div_ceil(table_sectors);
	ensure(
		tables <= gd_entries,
		tr!("VMFSSPARSE grain dizini kapasiteyi kapsamıyor"),
	)?;
	let directory = read_vec(source, sectors_to_bytes(gd_offset)?, tables * 4)?;
	let size = source.size();
	let capacity = sectors_to_bytes(sectors)?;
	let grain_bytes = grain_sectors * SECTOR;
	for table in 0..tables {
		let entry = u64::from(le32(&directory, table as usize * 4));
		if entry == 0 {
			continue;
		}
		let bytes = read_vec(source, sectors_to_bytes(entry)?, TABLE_ENTRIES * 4)?;
		for slot in 0..TABLE_ENTRIES {
			let start = (table * TABLE_ENTRIES + slot) * grain_bytes;
			if start >= capacity {
				break;
			}
			let value = u64::from(le32(&bytes, slot as usize * 4));
			if value == 0 {
				continue;
			}
			let length = grain_bytes.min(capacity - start);
			let offset = value * SECTOR;
			ensure(
				offset + length <= size,
				tr!("VMFSSPARSE grain verisi dosya dışında"),
			)?;
			push(
				out,
				Run {
					start: base + start,
					length,
					place: Place::Data { file, offset },
					depth: 0,
				},
			)?;
		}
	}
	Ok(())
}

/// Bir katmanın ayırma haritası. Taban katman tümüyle dolu olmalıdır.
pub(crate) fn layer_runs(extents: &[LayerExtent<'_>], size: u64) -> Result<Vec<Run>> {
	let mut out = Vec::new();
	let mut base = 0u64;
	for extent in extents {
		let length = sectors_to_bytes(extent.sectors)?;
		match extent.kind {
			ExtentKind::Flat { offset } => {
				let offset = sectors_to_bytes(offset)?;
				ensure(
					offset
						.checked_add(length)
						.is_some_and(|end| end <= extent.source.size()),
					tr!("Ham VMDK extent dosyası kısa"),
				)?;
				push(
					&mut out,
					Run {
						start: base,
						length,
						place: Place::Data {
							file: extent.file,
							offset,
						},
						depth: 0,
					},
				)?;
			}
			ExtentKind::VmfsSparse => {
				vmfs_sparse(extent.source, extent.file, base, extent.sectors, &mut out)?
			}
			ExtentKind::SeSparse => {
				sesparse(extent.source, extent.file, base, extent.sectors, &mut out)?
			}
		}
		base = base
			.checked_add(length)
			.ok_or_else(|| Error(tr!("Sparse VMDK alanı taştı")))?;
	}
	ensure(base == size, tr!("Kaynak kapasitesi değişti"))?;
	Ok(out)
}

/// Üst katmanın ayrılmış parçaları alttaki çözülmüş haritayı örter.
fn overlay(upper: &[Run], lower: &[Run]) -> Result<Vec<Run>> {
	let mut out = Vec::with_capacity(lower.len() + upper.len());
	let mut below = lower.iter().copied().peekable();
	let mut cursor = 0u64;
	// Alt haritadan [cursor, end) aralığını aktarır.
	let mut fill = |out: &mut Vec<Run>, cursor: u64, end: u64| -> Result<()> {
		while let Some(run) = below.peek().copied() {
			let run_end = run.start + run.length;
			if run_end <= cursor {
				below.next();
				continue;
			}
			if run.start >= end {
				break;
			}
			let from = run.start.max(cursor);
			let to = run_end.min(end);
			let skip = from - run.start;
			let place = match run.place {
				Place::Zero => Place::Zero,
				Place::Data { file, offset } => Place::Data {
					file,
					offset: offset + skip,
				},
			};
			push(
				out,
				Run {
					start: from,
					length: to - from,
					place,
					depth: run.depth + 1,
				},
			)?;
			if run_end <= end {
				below.next();
			} else {
				break;
			}
		}
		Ok(())
	};
	for run in upper {
		fill(&mut out, cursor, run.start)?;
		push(&mut out, *run)?;
		cursor = run.start + run.length;
	}
	fill(&mut out, cursor, u64::MAX)?;
	Ok(out)
}

/// Katmanları (üstten tabana) tek haritaya indirger; boşluk kalmamalıdır.
pub(crate) fn resolve(layers: Vec<Vec<Run>>, size: u64) -> Result<Vec<Run>> {
	let mut resolved: Option<Vec<Run>> = None;
	for upper in layers.into_iter().rev() {
		resolved = Some(match resolved {
			None => upper,
			Some(lower) => overlay(&upper, &lower)?,
		});
	}
	let runs = resolved.unwrap_or_default();
	let mut end = 0u64;
	for run in &runs {
		ensure(
			run.start == end,
			tr!("Yerel VMDK haritası tabanı kapsamıyor"),
		)?;
		end += run.length;
	}
	ensure(end == size, tr!("Yerel VMDK haritası tabanı kapsamıyor"))?;
	Ok(runs)
}

/// Çözülmüş harita ve okunacak dosyalar.
pub(crate) struct Disk<S> {
	pub size: u64,
	pub runs: Vec<Run>,
	pub files: Vec<S>,
}
impl<S: Source> Disk<S> {
	/// Üst katmanın değiştirdiği aralıklar: QEMU haritasının `depth=0`
	/// veri/sıfır girdileriyle aynı anlam.
	pub fn top_ranges(&self) -> Vec<crate::disk::Range> {
		let mut ranges: Vec<crate::disk::Range> = Vec::new();
		for run in self.runs.iter().filter(|r| r.depth == 0) {
			match ranges.last_mut() {
				Some(last) if last.start + last.length == run.start => last.length += run.length,
				_ => ranges.push(crate::disk::Range {
					start: run.start,
					length: run.length,
				}),
			}
		}
		ranges
	}

	/// Çözülmüş haritanın özeti: aynı zincir ve tablolar aynı özeti verir.
	pub fn digest(&self) -> String {
		let mut digest = crate::sha256::Sha256::new();
		digest.update(&self.size.to_le_bytes());
		for run in &self.runs {
			let (file, offset) = match run.place {
				Place::Zero => (u64::MAX, 0),
				Place::Data { file, offset } => (file as u64, offset),
			};
			for value in [run.start, run.length, run.depth as u64, file, offset] {
				digest.update(&value.to_le_bytes());
			}
		}
		digest.hex()
	}

	/// Kayıt için harita: `[[başlangıç, uzunluk, derinlik, dosya|null, ofset], ...]`.
	pub fn encode(&self) -> String {
		use crate::json::{self, Value};
		Value::Array(
			self.runs
				.iter()
				.map(|run| {
					let (file, offset) = match run.place {
						Place::Zero => (Value::Null, 0),
						Place::Data { file, offset } => (json::number(file as u64), offset),
					};
					Value::Array(vec![
						json::number(run.start),
						json::number(run.length),
						json::number(run.depth as u64),
						file,
						json::number(offset),
					])
				})
				.collect(),
		)
		.encode()
	}

	pub fn read(&self, mut offset: u64, mut buf: &mut [u8]) -> Result<()> {
		ensure(
			offset
				.checked_add(buf.len() as u64)
				.is_some_and(|end| end <= self.size),
			tr!("Sanal disk sınırı dışında okuma"),
		)?;
		let mut i = self.runs.partition_point(|r| r.start + r.length <= offset);
		while !buf.is_empty() {
			let run = &self.runs[i];
			let skip = offset - run.start;
			let len = (run.length - skip).min(buf.len() as u64) as usize;
			match run.place {
				Place::Zero => buf[..len].fill(0),
				Place::Data { file, offset } => {
					self.files[file].read_at(offset + skip, &mut buf[..len])?
				}
			}
			buf = &mut buf[len..];
			offset += len as u64;
			i += 1;
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests;
