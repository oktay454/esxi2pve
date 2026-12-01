//! Disk kopyalama araçlarının kalıcı komut çıktısından terminal ilerlemesi.
use crate::{Error, Result, ensure, json, presentation::Console, process::epoch};
use std::{
	fs::File,
	io::{Read, Seek, SeekFrom},
	path::Path,
	time::{Duration, Instant},
};

const MIB: f64 = 1024.0 * 1024.0;
const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];

pub(crate) fn format_bytes(mut bytes: f64) -> String {
	for unit in &UNITS[..UNITS.len() - 1] {
		if bytes < 1024.0 {
			return format!("{bytes:.2} {unit}");
		}
		bytes /= 1024.0;
	}
	format!("{bytes:.2} PiB")
}

/// QEMU'nun sparse dönüşümünde veri olarak işleyeceği bölge tahmini.
pub(crate) fn estimated_copy_bytes(text: &str, size: u64) -> Result<u64> {
	let mut end = 0u64;
	let mut bytes = 0u64;
	for entry in json::parse(text)?.array()? {
		let start = entry.get("start")?.integer()?;
		let length = entry.get("length")?.integer()?;
		ensure(
			start == end && length > 0,
			tr!("QEMU haritası sıralı ve tam kapsamlı değil"),
		)?;
		end = start
			.checked_add(length)
			.ok_or_else(|| Error(tr!("Harita taşması")))?;
		if !entry.get("zero")?.is_true() {
			bytes += length;
		}
	}
	ensure(end == size, tr!("Harita/disk kapasitesi uyuşmuyor"))?;
	Ok(bytes)
}

#[derive(Clone, Copy)]
pub(crate) enum CopyTool {
	Convert(Option<u64>),
	Mirror(u64),
}

#[derive(Clone, Copy, PartialEq)]
struct Sample {
	percent: f64,
	bytes: Option<(f64, f64)>,
}

impl CopyTool {
	fn sample(self, line: &str) -> Option<Sample> {
		match self {
			Self::Convert(total) => {
				let text = line.trim().strip_prefix('(')?.strip_suffix("/100%)")?;
				let percent = decimal(text.trim())?;
				(0.0..=100.0)
					.contains(&percent)
					.then(|| percent_sample(percent, total))
			}
			Self::Mirror(_) => mirror_sample(line),
		}
	}
	fn initial_total(self) -> Option<u64> {
		match self {
			Self::Convert(total) => total,
			Self::Mirror(size) => Some(size),
		}
	}
}

fn decimal(text: &str) -> Option<f64> {
	let number = text.replace(',', ".").parse::<f64>().ok()?;
	(number.is_finite() && number >= 0.0).then_some(number)
}

fn percent_sample(percent: f64, total: Option<u64>) -> Sample {
	Sample {
		percent,
		bytes: total.map(|n| (n as f64 * percent / 100.0, n as f64)),
	}
}

fn mirror_sample(line: &str) -> Option<Sample> {
	let (_, report) = line.split_once("transferred ")?;
	let mut fields = report.split_whitespace();
	let copied = size_field(&mut fields)?;
	if fields.next()? != "of" {
		return None;
	}
	let total = size_field(&mut fields)?;
	let percent = decimal(fields.next()?.strip_prefix('(')?.strip_suffix("%)")?)?;
	(total > 0.0 && total.is_finite() && copied.is_finite() && percent <= 100.0).then_some(Sample {
		percent,
		bytes: Some((copied.min(total), total)),
	})
}

fn size_field(fields: &mut std::str::SplitWhitespace<'_>) -> Option<f64> {
	let value = decimal(fields.next()?)?;
	let unit = fields.next()?;
	let exponent = UNITS.iter().position(|name| *name == unit)?;
	Some(value * 1024f64.powi(exponent as i32))
}

fn last_sample(path: &Path, tool: CopyTool) -> Option<Sample> {
	const TAIL: u64 = 8192;
	let mut file = File::open(path).ok()?;
	let length = file.metadata().ok()?.len();
	file.seek(SeekFrom::Start(length.saturating_sub(TAIL)))
		.ok()?;
	let mut buffer = Vec::new();
	file.take(TAIL).read_to_end(&mut buffer).ok()?;
	let text = String::from_utf8_lossy(&buffer);
	let (complete, _) = text.rsplit_once(['\r', '\n'])?;
	complete
		.rsplit(['\r', '\n'])
		.find_map(|line| tool.sample(line))
}

pub(crate) struct CopyProgress {
	disk: usize,
	tool: CopyTool,
	started: Instant,
	next_poll: Instant,
	last: Option<Sample>,
}

impl CopyProgress {
	pub(crate) fn new(disk: usize, tool: CopyTool) -> Self {
		let now = Instant::now();
		Self {
			disk,
			tool,
			started: now,
			next_poll: now,
			last: None,
		}
	}
	pub(crate) fn start(&mut self, console: &mut Console, phase: &str) {
		self.started = Instant::now();
		self.show(
			console,
			phase,
			percent_sample(0.0, self.tool.initial_total()),
		);
	}
	pub(crate) fn poll(&mut self, console: &mut Console, phase: &str, out: &Path, err: &Path) {
		let now = Instant::now();
		if now < self.next_poll {
			return;
		}
		self.next_poll = now + Duration::from_secs(1);
		if let Some(sample) = last_sample(out, self.tool).or_else(|| last_sample(err, self.tool))
			&& sample.percent < 100.0
			&& self.last != Some(sample)
		{
			self.last = Some(sample);
			self.show(console, phase, sample);
		}
	}
	pub(crate) fn complete(&self, console: &mut Console, phase: &str, out: &Path, err: &Path) {
		let latest = last_sample(out, self.tool).or_else(|| last_sample(err, self.tool));
		let sample = latest.and_then(|sample| sample.bytes).map_or_else(
			|| percent_sample(100.0, self.tool.initial_total()),
			|(_, total)| Sample {
				percent: 100.0,
				bytes: Some((total, total)),
			},
		);
		self.show(console, phase, sample);
	}
	fn show(&self, console: &mut Console, phase: &str, sample: Sample) {
		let disk = self.disk;
		let label = match self.tool {
			CopyTool::Convert(_) => tr!("tam kopya"),
			CopyTool::Mirror(_) => tr!("aynalama"),
		};
		let message = if let Some((copied, total)) = sample.bytes {
			tr!(
				"Disk {disk} {label}: yaklaşık {done} / {total}; ortalama {rate:.2} MiB/sn",
				disk = disk,
				label = label,
				done = format_bytes(copied),
				total = format_bytes(total),
				rate = copied / MIB / self.started.elapsed().as_secs_f64().max(0.001)
			)
		} else {
			tr!(
				"Disk {disk} {label}: QEMU ilerlemesi",
				disk = disk,
				label = label
			)
		};
		console.copy_progress(epoch(), phase, sample.percent, &message);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sparse_plan_and_qemu_progress_use_data_bytes() {
		let map = r#"[{"start":0,"length":1048576,"zero":true},{"start":1048576,"length":1048576,"zero":false}]"#;
		let bytes = estimated_copy_bytes(map, 2 * 1048576).unwrap();
		assert_eq!(bytes, 1048576);
		let progress = CopyTool::Convert(Some(bytes));
		assert_eq!(
			progress.sample("    (12,50/100%)").unwrap().bytes,
			Some((131072.0, 1048576.0))
		);
		assert!(progress.sample("(NaN/100%)").is_none());
		assert!(estimated_copy_bytes(map, 3 * 1048576).is_err());
	}

	#[test]
	fn mirror_progress_reads_current_total_and_copied_units() {
		let sample =
			mirror_sample("mirror-scsi0: transferred 512.0 MiB of 2.0 GiB (25.00%) in 5s").unwrap();
		assert_eq!(sample.bytes, Some((512.0 * MIB, 2048.0 * MIB)));
		assert_eq!(sample.percent, 25.0);
		assert!(mirror_sample("no mirror job").is_none());
	}
}
