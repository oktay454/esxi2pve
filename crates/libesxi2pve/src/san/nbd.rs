//! Private fixed-newstyle NBD export of immutable VMFS file mappings, or of
//! one natively resolved VMDK chain under the default (empty) export name.
use super::{
	image::SourceFile,
	sparse::{Disk, Source},
};
use crate::{Error, Result, ensure};
use std::{
	fs,
	io::{self, Read, Write},
	net::Shutdown,
	os::unix::net::{UnixListener, UnixStream},
	path::{Path, PathBuf},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	thread::{self, JoinHandle},
	time::Duration,
};

const OPTION_MAGIC: u64 = 0x4948_4156_454f_5054;
const OPTION_REPLY_MAGIC: u64 = 0x0003_e889_0455_65a9;
const REQUEST_MAGIC: u32 = 0x2560_9513;
const REPLY_MAGIC: u32 = 0x6744_6698;
const EXPORT_FLAGS: u16 = 3; // HAS_FLAGS | READ_ONLY
const MAX_READ: usize = 4 * 1024 * 1024;
pub(super) const MAX_FILES: usize = 32;
/// Her paralel QEMU okuyucusu zincirdeki her dosya için ayrı bağlantı açar.
const MAX_CLIENTS: usize = MAX_FILES * crate::transfer::MAX_SOURCE_READERS + 4;

pub(super) enum Exports {
	/// QEMU çapraz denetimi için `e0..eN` adlı ham dosyalar.
	#[cfg_attr(not(test), allow(dead_code))]
	Files(Vec<SourceFile>),
	/// Yerel çözümlenmiş sanal disk; adı zincirin üst descriptor yoludur.
	Disk(Disk<Box<dyn Source>>, String),
}
#[derive(Clone, Copy)]
enum Export<'a> {
	File(&'a SourceFile),
	Disk(&'a Disk<Box<dyn Source>>, &'a str),
}
impl Export<'_> {
	fn size(self) -> u64 {
		match self {
			Export::File(file) => file.file.size,
			Export::Disk(disk, _) => disk.size,
		}
	}
	fn read(self, offset: u64, buf: &mut [u8]) -> Result<()> {
		match self {
			Export::File(file) => file.file.read(offset, buf),
			Export::Disk(disk, _) => disk.read(offset, buf),
		}
	}
	fn name(&self) -> &str {
		match self {
			Export::File(file) => &file.remote,
			Export::Disk(_, name) => name,
		}
	}
}
impl Exports {
	fn find(&self, name: &[u8]) -> Option<Export<'_>> {
		match self {
			Exports::Files(files) => {
				let value = std::str::from_utf8(name).ok()?.strip_prefix('e')?;
				files.get(value.parse::<usize>().ok()?).map(Export::File)
			}
			Exports::Disk(disk, label) => name.is_empty().then_some(Export::Disk(disk, label)),
		}
	}
}

pub(super) struct Server {
	socket: PathBuf,
	stop: Arc<AtomicBool>,
	error: Arc<Mutex<Option<Error>>>,
	worker: Option<JoinHandle<()>>,
}
impl Server {
	pub fn start(socket: &Path, exports: Exports) -> Result<Self> {
		if let Exports::Files(files) = &exports {
			ensure(
				(1..=MAX_FILES).contains(&files.len()),
				tr!("SAN NBD dosya sayısı sınır dışında"),
			)?;
		}
		let listener = UnixListener::bind(socket)?;
		let stop = Arc::new(AtomicBool::new(false));
		let error = Arc::new(Mutex::new(None));
		let lang = crate::i18n::current_language();
		let worker_stop = Arc::clone(&stop);
		let worker_error = Arc::clone(&error);
		let spawn = thread::Builder::new()
			.name("san-nbd".into())
			.spawn(move || {
				crate::i18n::with_language(lang, || {
					if let Err(e) = serve(listener, exports, &worker_stop, &worker_error) {
						remember(&worker_error, e);
					}
				});
			});
		match spawn {
			Ok(worker) => Ok(Self {
				socket: socket.into(),
				stop,
				error,
				worker: Some(worker),
			}),
			Err(e) => {
				let _ = fs::remove_file(socket);
				Err(e.into())
			}
		}
	}

	pub fn close(&mut self) -> Result<()> {
		self.stop.store(true, Ordering::Release);
		if let Some(worker) = self.worker.take() {
			let joined = worker.join();
			let unlinked = fs::remove_file(&self.socket);
			ensure(
				joined.is_ok(),
				tr!("SAN NBD sunucusu beklenmedik biçimde sonlandı"),
			)?;
			unlinked?;
		}
		let mut error = self
			.error
			.lock()
			.map_err(|_| Error(tr!("SAN NBD sunucusu beklenmedik biçimde sonlandı")))?;
		error.take().map_or(Ok(()), Err)
	}
}
impl Drop for Server {
	fn drop(&mut self) {
		let _ = self.close();
	}
}

fn remember(error: &Mutex<Option<Error>>, cause: Error) {
	if let Ok(mut slot) = error.lock()
		&& slot.is_none()
	{
		*slot = Some(cause);
	}
}

fn serve(
	listener: UnixListener,
	exports: Exports,
	stop: &AtomicBool,
	error: &Arc<Mutex<Option<Error>>>,
) -> Result<()> {
	listener.set_nonblocking(true)?;
	let files = Arc::new(exports);
	let lang = crate::i18n::current_language();
	let mut clients: Vec<(UnixStream, JoinHandle<()>)> = Vec::new();
	let result = loop {
		for i in (0..clients.len()).rev() {
			if clients[i].1.is_finished() && clients.swap_remove(i).1.join().is_err() {
				remember(
					error,
					Error(tr!("SAN NBD bağlantısı beklenmedik biçimde sonlandı")),
				);
			}
		}
		if stop.load(Ordering::Acquire) {
			break Ok(());
		}
		match listener.accept() {
			Ok((stream, _)) => {
				if clients.len() >= MAX_CLIENTS {
					continue;
				}
				let control = match stream.try_clone() {
					Ok(control) => control,
					Err(e) => break Err(e.into()),
				};
				let files = Arc::clone(&files);
				let errors = Arc::clone(error);
				match thread::Builder::new()
					.name("san-nbd-io".into())
					.spawn(move || {
						crate::i18n::with_language(lang, || {
							// qemu-img ve qemu-nbd bir dosyayı kapatıp yeniden açabilir.
							// Yalnızca kaynak G/Ç hataları aktarımın ayrıntısına eklenir.
							let _ = session(stream, &files, &errors);
						});
					}) {
					Ok(worker) => clients.push((control, worker)),
					Err(e) => break Err(e.into()),
				}
			}
			Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
				thread::sleep(Duration::from_millis(5))
			}
			Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
			Err(e) => break Err(e.into()),
		}
	};
	for (control, _) in &clients {
		let _ = control.shutdown(Shutdown::Both);
	}
	for (_, worker) in clients {
		if worker.join().is_err() {
			remember(
				error,
				Error(tr!("SAN NBD bağlantısı beklenmedik biçimde sonlandı")),
			);
		}
	}
	result
}

fn session(
	mut stream: UnixStream,
	files: &Exports,
	errors: &Mutex<Option<Error>>,
) -> io::Result<()> {
	stream.set_read_timeout(Some(Duration::from_secs(10)))?;
	stream.set_write_timeout(Some(Duration::from_secs(30)))?;
	let Some(file) = negotiate(&mut stream, files)? else {
		return Ok(());
	};
	stream.set_read_timeout(None)?;
	let mut data = Vec::new();
	let mut request = [0u8; 28];
	loop {
		stream.read_exact(&mut request)?;
		let command = be16(&request, 6);
		if be32(&request, 0) != REQUEST_MAGIC || command != 0 {
			// DISC veya yazma isteği. Bu bağlantının aygıta yazma yolu yoktur.
			return Ok(());
		}
		let start = be64(&request, 16);
		let len = be32(&request, 24) as usize;
		let status = if be16(&request, 4) != 0
			|| !(1..=MAX_READ).contains(&len)
			|| start
				.checked_add(len as u64)
				.is_none_or(|end| end > file.size())
		{
			22u32 // EINVAL
		} else {
			data.resize(len, 0);
			match file.read(start, &mut data) {
				Ok(()) => 0,
				Err(e) => {
					remember(
						errors,
						Error(tr!(
							"SAN NBD okuma hatası: {} @ {start}: {e}",
							file.name(),
							start = start,
							e = e
						)),
					);
					5 // EIO
				}
			}
		};
		let mut reply = [0u8; 16];
		reply[..4].copy_from_slice(&REPLY_MAGIC.to_be_bytes());
		reply[4..8].copy_from_slice(&status.to_be_bytes());
		reply[8..].copy_from_slice(&request[8..16]);
		stream.write_all(&reply)?;
		if status == 0 {
			stream.write_all(&data)?;
		}
	}
}

fn negotiate<'a>(stream: &mut UnixStream, files: &'a Exports) -> io::Result<Option<Export<'a>>> {
	let mut hello = [0u8; 18];
	hello[..8].copy_from_slice(b"NBDMAGIC");
	hello[8..16].copy_from_slice(&OPTION_MAGIC.to_be_bytes());
	hello[16..].copy_from_slice(&3u16.to_be_bytes()); // FIXED_NEWSTYLE | NO_ZEROES
	stream.write_all(&hello)?;
	let mut flags = [0u8; 4];
	stream.read_exact(&mut flags)?;
	let flags = be32(&flags, 0);
	if flags & 1 == 0 || flags & !3 != 0 {
		return Ok(None);
	}
	let mut request = [0u8; 16];
	let mut payload = [0u8; 4096];
	for _ in 0..32 {
		stream.read_exact(&mut request)?;
		let option = be32(&request, 8);
		let len = be32(&request, 12) as usize;
		if be64(&request, 0) != OPTION_MAGIC || len > payload.len() {
			return Ok(None);
		}
		let data = &mut payload[..len];
		stream.read_exact(data)?;
		match option {
			1 => {
				// EXPORT_NAME
				let Some(file) = files.find(data) else {
					return Ok(None);
				};
				stream.write_all(&export_info(file))?;
				if flags & 2 == 0 {
					stream.write_all(&[0; 124])?;
				}
				return Ok(Some(file));
			}
			2 if len == 0 => {
				// ABORT
				option_reply(stream, option, 1, &[])?;
				return Ok(None);
			}
			6 | 7 if len >= 6 => {
				// INFO, GO
				let name_len = be32(data, 0) as usize;
				if name_len > len - 6 {
					option_reply(stream, option, 0x8000_0003, &[])?;
					continue;
				}
				let name_end = 4 + name_len;
				let items = be16(data, name_end) as usize;
				if name_end + 2 + items * 2 != len {
					option_reply(stream, option, 0x8000_0003, &[])?;
					continue;
				}
				if let Some(file) = files.find(&data[4..name_end]) {
					let mut info = [0u8; 12];
					info[2..].copy_from_slice(&export_info(file)); // NBD_INFO_EXPORT
					option_reply(stream, option, 3, &info)?;
					if data[name_end + 2..].chunks_exact(2).any(|i| i == [0, 3]) {
						let mut sizes = [0u8; 14];
						sizes[..2].copy_from_slice(&3u16.to_be_bytes()); // NBD_INFO_BLOCK_SIZE
						sizes[2..6].copy_from_slice(&1u32.to_be_bytes());
						sizes[6..10].copy_from_slice(&4096u32.to_be_bytes());
						sizes[10..14].copy_from_slice(&(MAX_READ as u32).to_be_bytes());
						option_reply(stream, option, 3, &sizes)?;
					}
					option_reply(stream, option, 1, &[])?;
					if option == 7 {
						return Ok(Some(file));
					}
				} else {
					option_reply(stream, option, 0x8000_0006, &[])?;
				}
			}
			_ => option_reply(stream, option, 0x8000_0001, &[])?,
		}
	}
	Ok(None)
}

fn export_info(file: Export<'_>) -> [u8; 10] {
	let mut bytes = [0u8; 10];
	bytes[..8].copy_from_slice(&file.size().to_be_bytes());
	bytes[8..].copy_from_slice(&EXPORT_FLAGS.to_be_bytes());
	bytes
}
fn option_reply(stream: &mut UnixStream, option: u32, code: u32, data: &[u8]) -> io::Result<()> {
	let mut header = [0u8; 20];
	header[..8].copy_from_slice(&OPTION_REPLY_MAGIC.to_be_bytes());
	header[8..12].copy_from_slice(&option.to_be_bytes());
	header[12..16].copy_from_slice(&code.to_be_bytes());
	header[16..20].copy_from_slice(&(data.len() as u32).to_be_bytes());
	stream.write_all(&header)?;
	stream.write_all(data)
}
fn be16(b: &[u8], i: usize) -> u16 {
	u16::from_be_bytes(b[i..i + 2].try_into().expect("NBD u16 field"))
}
fn be32(b: &[u8], i: usize) -> u32 {
	u32::from_be_bytes(b[i..i + 4].try_into().expect("NBD u32 field"))
}
fn be64(b: &[u8], i: usize) -> u64 {
	u64::from_be_bytes(b[i..i + 8].try_into().expect("NBD u64 field"))
}
