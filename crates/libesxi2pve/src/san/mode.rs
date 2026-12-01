use super::device::Device;
use crate::{
	Error, Result, ensure,
	process::{CommandExecutor, Journal},
};
use std::{
	fs::{File, OpenOptions},
	os::unix::fs::OpenOptionsExt,
	path::Path,
	sync::Arc,
};

pub(super) struct DeviceMode {
	device: Arc<Device>,
	wwid: String,
	initial_ro: bool,
}

pub(super) fn lock_wwid(root: &Path, wwid: &str) -> Result<File> {
	let lock = OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(false)
		.mode(0o600)
		.open(root.join(wwid))?;
	lock.try_lock().map_err(|error| {
		Error(tr!(
			"SAN WWID kilidi alınamadı: {wwid} ({error})",
			wwid = wwid,
			error = error
		))
	})?;
	Ok(lock)
}

impl DeviceMode {
	pub(super) fn capture<E: CommandExecutor>(
		device: Arc<Device>,
		wwid: &str,
		journal: &mut Journal<E>,
	) -> Result<Self> {
		let initial_ro = read_only(&device, journal)?;
		if !initial_ro {
			device.check_idle(journal)?;
		}
		journal.resource(
			"san-ro-initial",
			&[wwid, &device.path().to_string_lossy(), flag(initial_ro)],
		)?;
		Ok(Self {
			device,
			wwid: wwid.into(),
			initial_ro,
		})
	}

	pub(super) fn protect<E: CommandExecutor>(&self, journal: &mut Journal<E>) -> Result<()> {
		if !self.initial_ro {
			set_read_only(&self.device, journal, true)?;
			journal.resource(
				"san-ro-enabled",
				&[&self.wwid, &self.device.path().to_string_lossy()],
			)?;
			journal.log(
				"INFO",
				&tr!(
					"SAN kaynağı geçici olarak salt okunur yapıldı: {}",
					self.device.path().display()
				),
			)?;
		}
		Ok(())
	}

	pub(super) fn restore<E: CommandExecutor>(&self, journal: &mut Journal<E>) -> Result<()> {
		let outcome = (|| {
			if read_only(&self.device, journal)? != self.initial_ro {
				if self.initial_ro {
					self.device.check_idle(journal)?;
				}
				set_read_only(&self.device, journal, self.initial_ro)?;
			}
			Ok(())
		})()
		.map_err(|error: Error| {
			Error(tr!(
				"SAN aygıtının başlangıç durumu geri yüklenemedi: {path} (ro={mode}): {error}",
				path = self.device.path().display(),
				mode = flag(self.initial_ro),
				error = error
			))
		});
		outcome?;
		journal.resource(
			"san-ro-restored",
			&[
				&self.wwid,
				&self.device.path().to_string_lossy(),
				flag(self.initial_ro),
			],
		)?;
		journal.log(
			"INFO",
			&tr!(
				"SAN aygıtının başlangıç durumu doğrulandı: {} (ro={})",
				self.device.path().display(),
				flag(self.initial_ro)
			),
		)
	}
}

fn flag(read_only: bool) -> &'static str {
	if read_only { "1" } else { "0" }
}

fn read_only<E: CommandExecutor>(device: &Device, journal: &mut Journal<E>) -> Result<bool> {
	device.check_pinned()?;
	let output = journal.run("blockdev", ["--getro", &device.blockdev_path()])?;
	match output.trim() {
		"0" => Ok(false),
		"1" => Ok(true),
		_ => Err(Error(tr!(
			"blockdev salt okunur durumunu doğrulayamadı: {}",
			device.path().display()
		))),
	}
}

fn set_read_only<E: CommandExecutor>(
	device: &Device,
	journal: &mut Journal<E>,
	value: bool,
) -> Result<()> {
	device.check_pinned()?;
	let option = if value { "--setro" } else { "--setrw" };
	journal.run("blockdev", [option, &device.blockdev_path()])?;
	ensure(
		read_only(device, journal)? == value,
		tr!(
			"SAN aygıtının erişim durumu doğrulanamadı: {} (beklenen ro={})",
			device.path().display(),
			flag(value)
		),
	)
}
