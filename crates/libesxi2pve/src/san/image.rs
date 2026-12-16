//! Verify ESXi descriptors read over FC and resolve the chain natively into one
//! private NBD export. A QEMU graph of the same chain is built only by tests to
//! cross-check the native reader; VMFS paths never become QEMU options.
use super::{
	datastore, le32, le64,
	nbd::{Exports, MAX_FILES, Server},
	sparse::{self, Disk, ExtentKind, LayerExtent},
	vmfs::FileView,
};
use crate::{Error, Result, ensure, sha256::Sha256, vmware};
#[cfg(test)]
use crate::{
	json::{self, Value},
	process,
};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::{fs, os::unix::fs::DirBuilderExt};

const MAX_DESCRIPTOR: usize = 128 * 1024;
const MAX_LAYERS: usize = 19;

pub(crate) struct SourceFile {
	pub remote: String,
	pub(super) file: FileView,
}
impl SourceFile {
	pub fn size(&self) -> u64 {
		self.file.size
	}
}
impl sparse::Source for SourceFile {
	fn size(&self) -> u64 {
		self.file.size
	}
	fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
		self.file.read(offset, buf)
	}
}

#[derive(Clone, Copy)]
pub(crate) enum FileKind {
	Descriptor,
	Extent,
}

struct Extent {
	sectors: u64,
	kind: String,
	flat_offset: Option<u64>,
	file: SourceFile,
}
struct Layer {
	// QEMU çapraz denetim grafiği için tutulur.
	#[cfg_attr(not(test), allow(dead_code))]
	create_type: String,
	#[cfg_attr(not(test), allow(dead_code))]
	cid: u32,
	parent_cid: u32,
	extents: Vec<Extent>,
	digest: String,
}

pub(crate) struct Chain {
	layers: Vec<Layer>, // top to base
	pub fingerprint: String,
	pub parent_fingerprint: Option<String>,
}
impl Chain {
	pub fn load(
		source: &str,
		size: u64,
		parent: Option<&str>,
		mut fetch: impl FnMut(&str, FileKind) -> Result<(SourceFile, Option<String>)>,
	) -> Result<Self> {
		let mut path = source.to_string();
		let mut layers: Vec<Layer> = Vec::new();
		let mut seen = std::collections::BTreeSet::new();
		let mut total_extents = 0;
		loop {
			ensure(
				layers.len() < MAX_LAYERS && seen.insert(path.clone()),
				tr!("SAN VMDK zinciri döngülü veya çok uzun"),
			)?;
			datastore(&path)?;
			let (file, reference) = fetch(&path, FileKind::Descriptor)?;
			ensure(
				(1..=MAX_DESCRIPTOR as u64).contains(&file.size()),
				tr!("SAN VMDK descriptor boyutu geçersiz"),
			)?;
			let mut bytes = vec![0u8; file.size() as usize];
			file.file.read(0, &mut bytes)?;
			let text =
				std::str::from_utf8(&bytes).map_err(|_| Error(tr!("Descriptor UTF-8 değil")))?;
			ensure(
				reference.as_deref().is_none_or(|r| r == text),
				tr!("FC ve SSH VMDK descriptor içerikleri uyuşmuyor: {}", path),
			)?;
			let descriptor = vmware::parse_descriptor(text)?;
			ensure(descriptor.size == size, tr!("Kaynak kapasitesi değişti"))?;
			let cid = descriptor
				.cid
				.ok_or_else(|| Error(tr!("SAN VMDK CID veya parentCID eksik")))?;
			let parent_cid = descriptor
				.parent_cid
				.ok_or_else(|| Error(tr!("SAN VMDK CID veya parentCID eksik")))?;
			ensure(
				layers.last().is_none_or(|child| child.parent_cid == cid)
					&& (descriptor.parent.is_none() == (parent_cid == u32::MAX)),
				tr!("VMDK parentCID/CID veya kapasite uyuşmuyor"),
			)?;
			let parent_dir = path
				.rsplit_once('/')
				.ok_or_else(|| Error(tr!("Disk üst dizini yok")))?
				.0;
			let next_path = descriptor
				.parent
				.as_deref()
				.map(|name| format!("{parent_dir}/{name}"));
			if layers.is_empty() {
				ensure(
					next_path.as_deref() == parent,
					tr!("Son uygulanan parent/CID ile snapshot zinciri uyuşmuyor"),
				)?;
			}
			let mut create_type = None;
			let mut seen_keys = std::collections::BTreeSet::new();
			let mut digest = Sha256::new();
			digest.update(path.as_bytes());
			digest.update(file.file.fingerprint.as_bytes());
			digest.update(&bytes);
			let mut extents = Vec::new();
			for line in text.lines() {
				let line = line.trim();
				if let Some((key, value)) = vmware::assignment(line)
					&& matches!(
						key,
						"version" | "CID" | "parentCID" | "createType" | "parentFileNameHint"
					) {
					ensure(
						seen_keys.insert(key),
						tr!("Yinelenen VMDK descriptor anahtarı: {}", key),
					)?;
					if key == "createType" {
						create_type = Some(vmware::unquoted(value)?);
					}
					if key == "version" {
						ensure(
							value == "1",
							tr!("SAN VMDK descriptor sürümü desteklenmiyor"),
						)?;
					}
				}
				let mut fields = line.split_whitespace();
				if !matches!(fields.next(), Some("RW" | "RDONLY")) {
					continue;
				}
				let sectors = fields
					.next()
					.and_then(|s| s.parse::<u64>().ok())
					.ok_or_else(|| Error(tr!("Extent kapasitesi geçersiz")))?;
				let (kind, name) = descriptor
					.extents
					.get(extents.len())
					.ok_or_else(|| Error(tr!("Eksik extent tanımı")))?;
				let (_, tail) = line
					.split_once('"')
					.and_then(|(_, rest)| rest.split_once('"'))
					.ok_or_else(|| Error(tr!("Extent tırnağı yok")))?;
				let flat_offset = if kind == "FLAT" {
					Some(
						tail.trim()
							.parse::<u64>()
							.map_err(|_| Error(tr!("SAN FLAT extent ofseti geçersiz")))?,
					)
				} else {
					ensure(
						tail.trim().is_empty(),
						tr!("SAN VMDK extent satırı geçersiz"),
					)?;
					None
				};
				total_extents += 1;
				ensure(
					total_extents <= MAX_FILES,
					tr!("SAN NBD dosya sayısı sınır dışında"),
				)?;
				let extent_path = format!("{parent_dir}/{name}");
				let (file, reference) = fetch(&extent_path, FileKind::Extent)?;
				ensure(
					file.size() % 512 == 0
						&& reference
							.as_deref()
							.is_none_or(|r| r.trim().parse::<u64>().ok() == Some(file.size())),
					tr!(
						"FC ve SSH VMDK extent boyutu uyuşmuyor veya hizasız: {}",
						extent_path
					),
				)?;
				if matches!(kind.as_str(), "VMFS" | "FLAT") {
					ensure(
						flat_offset
							.unwrap_or(0)
							.checked_add(sectors)
							.and_then(|s| s.checked_mul(512))
							.is_some_and(|end| end <= file.size()),
						tr!("SAN ham VMDK extent dosyası kısa: {}", extent_path),
					)?;
				} else {
					let mut header = [0u8; 512];
					file.file.read(0, &mut header)?;
					let supported = match kind.as_str() {
						"VMFSSPARSE" => {
							&header[..4] == b"COWD" && u64::from(le32(&header, 12)) == sectors
						}
						"SESPARSE" => {
							le64(&header, 0) == 0xcafe_babe && le64(&header, 16) == sectors
						}
						_ => false,
					};
					ensure(
						supported,
						tr!(
							"SAN VMDK sparse başlığı veya kapasitesi geçersiz: {}",
							extent_path
						),
					)?;
					digest.update(&header);
				}
				digest.update(file.file.fingerprint.as_bytes());
				extents.push(Extent {
					sectors,
					kind: kind.clone(),
					flat_offset,
					file,
				});
			}
			let create_type = create_type
				.filter(|t| {
					extents.iter().all(|e| {
						matches!(
							(*t, e.kind.as_str()),
							("vmfs", "VMFS")
								| ("vmfsSparse", "VMFSSPARSE")
								| ("seSparse", "SESPARSE")
								| ("monolithicFlat" | "twoGbMaxExtentFlat", "FLAT")
						)
					})
				})
				.ok_or_else(|| Error(tr!("SAN VMDK createType desteklenmiyor")))?;
			ensure(
				extents.len() == descriptor.extents.len() && !extents.is_empty(),
				tr!("Disk extent yok"),
			)?;
			layers.push(Layer {
				create_type: create_type.into(),
				cid,
				parent_cid,
				extents,
				digest: digest.hex(),
			});
			match next_path {
				Some(p) => path = p,
				None => break,
			}
		}
		let mut fingerprint = String::new();
		let mut parent_fingerprint = None;
		for (i, layer) in layers.iter().enumerate().rev() {
			if i == 1 {
				parent_fingerprint = Some(layer_digest(&layer.digest, &fingerprint));
			}
			fingerprint = layer_digest(&layer.digest, &fingerprint);
		}
		Ok(Self {
			layers,
			fingerprint,
			parent_fingerprint,
		})
	}

	/// Zinciri QEMU kullanmadan tek sanal diske çözer. Dosya numaraları
	/// `expose` ile aynı sıradadır: tabandan üste, katman içinde extent sırası.
	pub fn disk(self, size: u64) -> Result<Disk<SourceFile>> {
		let layers = self.layers.len();
		let mut runs = Vec::with_capacity(layers);
		let mut file = self.layers.iter().map(|l| l.extents.len()).sum::<usize>();
		for layer in &self.layers {
			file -= layer.extents.len();
			let extents: Vec<_> = layer
				.extents
				.iter()
				.enumerate()
				.map(|(n, extent)| {
					let kind = match extent.kind.as_str() {
						"VMFS" | "FLAT" => ExtentKind::Flat {
							offset: extent.flat_offset.unwrap_or(0),
						},
						"VMFSSPARSE" => ExtentKind::VmfsSparse,
						"SESPARSE" => ExtentKind::SeSparse,
						_ => return Err(Error(tr!("SAN VMDK createType desteklenmiyor"))),
					};
					Ok(LayerExtent {
						kind,
						sectors: extent.sectors,
						file: file + n,
						source: &extent.file,
					})
				})
				.collect::<Result<_>>()?;
			runs.push(sparse::layer_runs(&extents, size)?);
		}
		ensure(
			self.layers.last().is_some_and(|base| {
				base.extents
					.iter()
					.all(|e| matches!(e.kind.as_str(), "VMFS" | "FLAT"))
			}),
			tr!("Yerel VMDK haritası tabanı kapsamıyor"),
		)?;
		let runs = sparse::resolve(runs, size)?;
		let files = self
			.layers
			.into_iter()
			.rev()
			.flat_map(|layer| layer.extents.into_iter().map(|e| e.file))
			.collect();
		Ok(Disk { size, runs, files })
	}

	/// Zinciri yerel olarak çözer ve tek sanal disk olarak özel NBD
	/// soketinde sunar. Aktarım ve karşılaştırma bu soketten okur.
	pub fn serve(self, size: u64, socket: &Path, name: &str) -> Result<Served> {
		Served::start(self.disk(size)?.boxed(), socket, name)
	}

	/// QEMU vmdk sürücüsüne aynı zinciri açan grafik; yalnız çapraz denetim
	/// testlerinde kullanılır.
	#[cfg(test)]
	pub fn expose(self, directory: PathBuf, socket: &Path) -> Result<Image> {
		fs::DirBuilder::new().mode(0o700).create(&directory)?;
		let socket_name = uri_path(socket);
		let mut files = Vec::new();
		let mut backing = Value::Null;
		let mut parent = None;
		for (index, layer) in self.layers.into_iter().rev().enumerate() {
			let name = format!("d{index}.vmdk");
			let mut descriptor = format!(
				"# Disk DescriptorFile\nversion=1\nCID={:08x}\nparentCID={:08x}\ncreateType=\"{}\"\n",
				layer.cid, layer.parent_cid, layer.create_type
			);
			if let Some(parent) = parent {
				descriptor.push_str(&format!("parentFileNameHint=\"{parent}\"\n"));
			}
			descriptor.push_str("# Extent description\n");
			let mut options = Vec::new();
			for extent in layer.extents {
				let id = files.len();
				let offset = extent
					.flat_offset
					.map(|n| format!(" {n}"))
					.unwrap_or_default();
				descriptor.push_str(&format!(
					"RW {} {} \"nbd+unix:///e{id}?socket={socket_name}\"{offset}\n",
					extent.sectors, extent.kind
				));
				files.push(extent.file);
				// VMDK opens an extent filename with protocol parsing disabled.
				// A raw child delegates the same URI to a primary protocol child.
				options.push(json::object([
					("driver", json::text("raw")),
					("file", json::object([("driver", json::text("nbd"))])),
				]));
			}
			process::write_private(&directory.join(&name), descriptor)?;
			backing = json::object([
				("driver", json::text("vmdk")),
				("read-only", Value::Bool(true)),
				(
					"file",
					json::object([
						("driver", json::text("file")),
						("filename", json::text(&name)),
					]),
				),
				("extents", Value::Array(options)),
				("backing", backing),
			]);
			// The descriptor must be opened by its basename in this directory.
			// Then QEMU does not prepend a local directory to the extent URI.
			parent = Some(name);
		}
		let server = Server::start(socket, Exports::Files(files))?;
		Ok(Image {
			directory,
			spec: format!("json:{}", backing.encode()),
			server,
		})
	}
}

fn layer_digest(layer: &str, parent: &str) -> String {
	let mut digest = Sha256::new();
	digest.update(layer.as_bytes());
	digest.update(parent.as_bytes());
	digest.hex()
}

#[cfg(test)]
fn uri_path(socket: &Path) -> String {
	let mut encoded = String::new();
	for &byte in socket.as_os_str().as_encoded_bytes() {
		if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
			encoded.push(char::from(byte));
		} else {
			encoded.push_str(&format!("%{byte:02X}"));
		}
	}
	encoded
}

/// Yerel çözülmüş, sunulan zincir.
pub(crate) struct Served {
	pub socket: PathBuf,
	/// Üst katmanın değiştirdiği aralıklar.
	pub ranges: Vec<crate::disk::Range>,
	/// Çözülmüş haritanın SHA-256 özeti; işlem sonunda yeniden hesaplanır.
	pub digest: String,
	/// Kayıt için çözülmüş harita (JSON).
	pub map: String,
	server: Server,
}
impl Served {
	pub(super) fn start(
		disk: Disk<Box<dyn sparse::Source>>,
		socket: &Path,
		name: &str,
	) -> Result<Self> {
		let ranges = disk.top_ranges();
		let digest = disk.digest();
		let map = disk.encode();
		let server = Server::start(socket, Exports::Disk(disk, name.into()))?;
		Ok(Self {
			socket: socket.into(),
			ranges,
			digest,
			map,
			server,
		})
	}
	pub fn close(mut self) -> Result<()> {
		self.server.close()
	}
}

#[cfg(test)]
pub(crate) struct Image {
	pub directory: PathBuf,
	pub spec: String,
	server: Server,
}
#[cfg(test)]
impl Image {
	pub fn close(mut self) -> Result<()> {
		self.server.close()
	}
}
