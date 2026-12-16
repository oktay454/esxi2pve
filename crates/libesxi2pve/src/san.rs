//! Salt okunur SAN kaynak erişimi. ESXi kontrol işlemleri SSH üzerinden yürütülür.
mod device;
mod image;
mod lvm;
mod mode;
mod nbd;
mod sparse;
mod vmfs;

use crate::{
	Error, Result,
	config::san_wwid,
	ensure,
	process::{self, CommandExecutor, Journal},
	vmware,
};
use device::Device;
use mode::DeviceMode;
use std::{
	collections::{BTreeMap, BTreeSet},
	fs::File,
	path::Path,
	sync::Arc,
};
use vmfs::Vmfs;

#[cfg(test)]
pub(crate) use image::Image;
use image::SourceFile;
pub(crate) use image::{Chain, FileKind, Served};

fn le16(b: &[u8], i: usize) -> u16 {
	u16::from_le_bytes(b[i..i + 2].try_into().expect("VMFS u16 field"))
}
fn le32(b: &[u8], i: usize) -> u32 {
	u32::from_le_bytes(b[i..i + 4].try_into().expect("VMFS u32 field"))
}
fn le64(b: &[u8], i: usize) -> u64 {
	u64::from_le_bytes(b[i..i + 8].try_into().expect("VMFS u64 field"))
}
fn c_string(bytes: &[u8]) -> &[u8] {
	bytes.split(|&b| b == 0).next().unwrap_or_default()
}
fn uuid(bytes: &[u8]) -> String {
	let mac: String = bytes[10..16].iter().map(|b| format!("{b:02x}")).collect();
	format!(
		"{:08x}-{:08x}-{:04x}-{mac}",
		le32(bytes, 0),
		le32(bytes, 4),
		le16(bytes, 8)
	)
}
fn is_uuid(s: &str) -> bool {
	s.len() == 35
		&& s.bytes().enumerate().all(|(i, b)| {
			if matches!(i, 8 | 17 | 22) {
				b == b'-'
			} else {
				b.is_ascii_hexdigit()
			}
		})
}
fn datastore(path: &str) -> Result<(&str, &str)> {
	vmware::safe_remote(path)?;
	let (key, rest) = path
		.strip_prefix("/vmfs/volumes/")
		.and_then(|s| s.split_once('/'))
		.filter(|(key, rest)| is_uuid(key) && !rest.is_empty())
		.ok_or_else(|| {
			Error(tr!(
				"SAN için ESXi kanonik VMFS UUID yolu gerekli: {}",
				path
			))
		})?;
	Ok((key, rest))
}
fn esxi_wwid(name: &str) -> Option<String> {
	let (kind, hex) = name.split_once('.')?;
	let prefix = match kind.to_ascii_lowercase().as_str() {
		"naa" => "3",
		"eui" => "2",
		_ => return None,
	};
	san_wwid(&format!("{prefix}{hex}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Extent {
	ordinal: u32,
	wwid: String,
	partition: u32,
}
type Layout = BTreeMap<String, Vec<Extent>>;

fn esxi_layout(csv: &str, paths: &[String], supplied: &[String]) -> Result<Layout> {
	let mut layout: Layout = paths
		.iter()
		.map(|p| Ok((datastore(p)?.0.to_ascii_lowercase(), Vec::new())))
		.collect::<Result<_>>()?;
	let rows = vmware::csv(csv)?;
	let header = rows
		.first()
		.ok_or_else(|| Error(tr!("ESXi VMFS extent listesi boş")))?;
	let mut columns = Vec::new();
	for wanted in ["vmfsuuid", "extentnumber", "devicename", "partition"] {
		let col = header
			.iter()
			.position(|name| {
				name.chars()
					.filter(|c| !c.is_ascii_whitespace())
					.collect::<String>()
					.eq_ignore_ascii_case(wanted)
			})
			.ok_or_else(|| Error(tr!("ESXi VMFS extent CSV sütunu eksik: {}", wanted)))?;
		columns.push(col);
	}
	let mut used = BTreeSet::new();
	let mut partitions = BTreeSet::new();
	for row in &rows[1..] {
		if row.iter().all(|cell| cell.trim().is_empty()) {
			continue;
		}
		let [Some(id), Some(ordinal), Some(device), Some(partition)] =
			[columns[0], columns[1], columns[2], columns[3]].map(|i| row.get(i).map(|s| s.trim()))
		else {
			return Err(Error(tr!("Eksik ESXi VMFS extent CSV satırı")));
		};
		if let Some(extents) = layout.get_mut(&id.to_ascii_lowercase()) {
			let wwid = esxi_wwid(device)
				.ok_or_else(|| Error(tr!("Desteklenmeyen ESXi SAN aygıt adı: {}", device)))?;
			let ordinal: u32 = ordinal
				.parse()
				.map_err(|_| Error(tr!("Geçersiz ESXi VMFS extent numarası")))?;
			let partition: u32 = partition
				.parse()
				.map_err(|_| Error(tr!("Geçersiz ESXi VMFS bölüm numarası")))?;
			ensure(
				partition > 0 && partitions.insert((wwid.clone(), partition)),
				tr!(
					"ESXi VMFS bölüm eşleşmesi eksik veya yinelenmiş: {}",
					device
				),
			)?;
			used.insert(wwid.clone());
			extents.push(Extent {
				ordinal,
				wwid,
				partition,
			});
		}
	}
	for (id, extents) in &mut layout {
		extents.sort_unstable_by_key(|e| e.ordinal);
		ensure(
			(1..=32).contains(&extents.len())
				&& extents
					.iter()
					.enumerate()
					.all(|(i, e)| e.ordinal == i as u32),
			tr!("ESXi VMFS extent dizisi eksik veya belirsiz: {}", id),
		)?;
	}
	let supplied: BTreeSet<_> = supplied.iter().filter_map(|id| san_wwid(id)).collect();
	ensure(
		used == supplied,
		tr!(
			"SAN WWID listesi VM'nin VMFS bölümleriyle eşleşmiyor; eksik: {}; fazla: {}",
			used.difference(&supplied)
				.cloned()
				.collect::<Vec<_>>()
				.join(", "),
			supplied
				.difference(&used)
				.cloned()
				.collect::<Vec<_>>()
				.join(", ")
		),
	)?;
	Ok(layout)
}

pub(crate) struct San {
	layout: Layout,
	devices: BTreeMap<String, Arc<Device>>,
	filesystems: BTreeMap<String, Vmfs>,
	modes: Vec<DeviceMode>,
	_locks: Vec<File>,
}
impl San {
	pub fn discover(
		csv: &str,
		paths: &[String],
		wwids: &[String],
		lock_root: &Path,
	) -> Result<Self> {
		let layout = esxi_layout(csv, paths, wwids)?;
		let locks = lock_devices(
			lock_root,
			layout.values().flatten().map(|extent| extent.wwid.as_str()),
		)?;
		let devices = Device::discover(wwids)?;
		Ok(Self {
			layout,
			devices,
			filesystems: BTreeMap::new(),
			modes: Vec::new(),
			_locks: locks,
		})
	}

	pub fn protect<E: CommandExecutor>(&mut self, journal: &mut Journal<E>) -> Result<()> {
		for (wwid, device) in &self.devices {
			let mode = DeviceMode::capture(Arc::clone(device), wwid, journal)?;
			self.modes.push(mode);
			// Komut bayrağı değiştirip hata döndürse de ilk durumu hatırla.
			self.modes
				.last()
				.expect("recorded SAN device mode")
				.protect(journal)?;
		}
		Ok(())
	}

	pub fn restore<E: CommandExecutor>(mut self, journal: &mut Journal<E>) -> Vec<Result<()>> {
		self.filesystems.clear();
		self.modes
			.into_iter()
			.rev()
			.map(|mode| mode.restore(journal))
			.collect()
	}

	pub fn refresh(&mut self, csv: &str, paths: &[String], wwids: &[String]) -> Result<()> {
		ensure(
			esxi_layout(csv, paths, wwids)? == self.layout,
			tr!("ESXi SAN extent eşleşmesi değişti"),
		)?;
		self.load()
	}

	pub fn load(&mut self) -> Result<()> {
		for device in self.devices.values() {
			device.recheck()?;
		}
		let mut filesystems = BTreeMap::new();
		for (id, expected) in &self.layout {
			let mut parts = Vec::new();
			for item in expected {
				let dev = self
					.devices
					.get(&item.wwid)
					.ok_or_else(|| Error(tr!("SAN WWID bulunamadı: {}", item.wwid)))?;
				parts.push(dev.partition(item.partition)?);
			}
			let vmfs = Vmfs::open(Arc::new(lvm::Volume::open(parts, Some(expected))?))?;
			ensure(
				vmfs.uuid == *id,
				tr!("SAN VMFS UUID uyuşmuyor; ESXi={}, disk={}", id, vmfs.uuid),
			)?;
			ensure(
				self.filesystems
					.get(id)
					.is_none_or(|previous| previous.identity() == vmfs.identity()),
				tr!("SAN VMware LVM aygıt düzeni değişti: {}", id),
			)?;
			filesystems.insert(id.clone(), vmfs);
		}
		self.filesystems = filesystems;
		Ok(())
	}

	pub fn file(&self, remote: &str) -> Result<SourceFile> {
		let (key, name) = datastore(remote)?;
		let fs = self
			.filesystems
			.get(&key.to_ascii_lowercase())
			.ok_or_else(|| Error(tr!("SAN üzerinde VMFS bulunamadı: {}", key)))?;
		let file = fs.open_file(name).map_err(|error| {
			Error(tr!(
				"SAN VMFS dosyası açılamadı: {path}: {error}",
				path = remote,
				error = error
			))
		})?;
		Ok(SourceFile {
			remote: remote.into(),
			file,
		})
	}

	pub fn inventory(&self) -> impl Iterator<Item = (u8, &str, u32, &str, u32, &Path)> {
		self.layout.iter().flat_map(move |(id, extents)| {
			extents.iter().map(move |e| {
				(
					self.filesystems[id].version(),
					id.as_str(),
					e.ordinal,
					e.wwid.as_str(),
					e.partition,
					self.devices[&e.wwid].path(),
				)
			})
		})
	}

	pub fn check_target(&self, path: &Path) -> Result<()> {
		device::check_target(path, self.devices.values())
	}

	#[cfg(test)]
	pub(crate) fn mode_fixture(path: &Path, wwid: &str, lock_root: &Path) -> Result<Self> {
		Ok(Self {
			layout: BTreeMap::new(),
			devices: BTreeMap::from([(wwid.into(), Device::fixture(path, 512)?)]),
			filesystems: BTreeMap::new(),
			modes: Vec::new(),
			_locks: lock_devices(lock_root, [wwid])?,
		})
	}
}

fn lock_devices<'a>(root: &Path, wwids: impl IntoIterator<Item = &'a str>) -> Result<Vec<File>> {
	process::private_dir(root)?;
	wwids
		.into_iter()
		.collect::<BTreeSet<_>>()
		.into_iter()
		.map(|wwid| mode::lock_wwid(root, wwid))
		.collect()
}

#[cfg(test)]
mod tests;
