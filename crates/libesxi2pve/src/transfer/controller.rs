//! Dengeli denetim; gecikme penceresi, yavaş artırma ve hızlı azaltma.
use std::{
	collections::VecDeque,
	fs,
	os::unix::fs::MetadataExt,
	path::{Path, PathBuf},
};
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Pressure {
	pub queue: Option<u64>,
	pub stall: Option<f64>,
}
pub(super) struct Probe {
	path: PathBuf,
	previous: Option<u64>,
}
impl Probe {
	pub fn new(target: &Path) -> Self {
		let device = fs::metadata(target)
			.map(|m| {
				use std::os::unix::fs::FileTypeExt;
				if m.file_type().is_block_device() {
					m.rdev()
				} else {
					m.dev()
				}
			})
			.unwrap_or(0);
		let major = (device >> 8 & 0xfff) | (device >> 32 & 0xfffff000);
		let minor = (device & 0xff) | (device >> 12 & 0xffffff00);
		Self {
			path: format!("/sys/dev/block/{major}:{minor}/stat").into(),
			previous: None,
		}
	}
	pub fn sample(&mut self, seconds: f64) -> Pressure {
		let queue = fs::read_to_string(&self.path)
			.ok()
			.and_then(|s| s.split_whitespace().nth(8).and_then(|s| s.parse().ok()));
		let total = fs::read_to_string("/proc/pressure/io")
			.ok()
			.and_then(|text| {
				text.lines()
					.find(|line| line.starts_with("full "))
					.and_then(|line| {
						line.split_whitespace()
							.find_map(|field| field.strip_prefix("total=")?.parse::<u64>().ok())
					})
			});
		let stall = total
			.zip(self.previous)
			.filter(|(now, before)| now >= before)
			.map(|(now, before)| {
				((now - before) as f64 / (seconds.max(0.001) * 1_000_000.0)).min(1.0)
			});
		self.previous = total;
		Pressure { queue, stall }
	}
}
#[derive(Default)]
pub(super) struct Samples(VecDeque<f64>);
impl Samples {
	pub fn push(&mut self, ms: f64) {
		if self.0.len() == 128 {
			self.0.pop_front();
		}
		self.0.push_back(ms);
	}
	pub fn p95(&self) -> f64 {
		let mut values: Vec<_> = self.0.iter().copied().collect();
		values.sort_by(f64::total_cmp);
		if values.is_empty() {
			0.0
		} else {
			values[(values.len() - 1) * 95 / 100]
		}
	}
	pub fn clear(&mut self) {
		self.0.clear();
	}
}
/// Hedef depolamayı yoran işaretlerin eşikleri.
///
/// PSI tüm düğümü ölçer ve aracın kendi kaynak/geri okuma beklemelerini de
/// içerir. Bu yüzden tek başına kısma nedeni değildir; yalnız hedef gecikmesi
/// veya aygıt kuyruğu da yükselmişse baskıyı doğrular.
const TARGET_P95_MS: f64 = 100.0;
const FLUSH_P95_MS: f64 = 1000.0;
const QUEUE_LIMIT: u64 = 32;
const STALL_LIMIT: f64 = 0.10;
const CORROBORATING_P95_MS: f64 = 25.0;
const CORROBORATING_QUEUE: u64 = 8;
pub(super) struct Controller {
	pub depth: usize,
	/// 4 MiB'lık okuma başına gönderim gecikmesi; küçük parçalarda orantılı uygulanır.
	pub delay: std::time::Duration,
	max: usize,
	stable: u8,
	bad: u8,
	best_rate: f64,
	trial: Option<(usize, f64)>,
}
impl Controller {
	pub fn new(max: usize, initial: usize) -> Self {
		Self {
			depth: initial.clamp(1, max),
			delay: std::time::Duration::ZERO,
			max,
			stable: 0,
			bad: 0,
			best_rate: 0.0,
			trial: None,
		}
	}
	/// Bir parçanın gönderiminden sonra beklenecek süre.
	pub fn issue_delay(&self, bytes: usize) -> std::time::Duration {
		self.delay
			.mul_f64(bytes.min(super::CHUNK_BYTES) as f64 / super::CHUNK_BYTES as f64)
	}
	/// `backlog`, yazma/doğrulama tarafının geride kaldığını gösterir. Bellek
	/// bütçesi bunu zaten sınırlar; derinlik artışını durdurur ama kısma yapmaz.
	pub fn update(
		&mut self,
		rate: f64,
		target_p95: f64,
		flush_p95: f64,
		pressure: Pressure,
		backlog: bool,
		saturated: bool,
	) {
		let stalled = pressure.stall.is_some_and(|s| s > STALL_LIMIT)
			&& (target_p95 > CORROBORATING_P95_MS
				|| pressure.queue.is_some_and(|q| q > CORROBORATING_QUEUE));
		let busy = target_p95 > TARGET_P95_MS
			|| flush_p95 > FLUSH_P95_MS
			|| pressure.queue.is_some_and(|q| q > QUEUE_LIMIT)
			|| stalled;
		if busy {
			self.bad += 1;
			self.stable = 0;
			if self.bad < 2 {
				return;
			}
			self.bad = 0;
			self.depth = (self.depth / 2).max(1);
			self.delay =
				std::time::Duration::from_millis((self.delay.as_millis() as u64 * 2).clamp(5, 100));
			self.stable = 0;
			self.trial = None;
			return;
		}
		self.bad = 0;
		if backlog || !saturated || rate <= 0.0 {
			self.stable = 0;
			return;
		}
		self.stable += 1;
		if self.stable < 3 {
			return;
		}
		self.stable = 0;
		if !self.delay.is_zero() {
			self.delay /= 2;
			if self.delay < std::time::Duration::from_millis(1) {
				self.delay = std::time::Duration::ZERO;
			}
			return;
		}
		if let Some((previous, baseline)) = self.trial.take()
			&& rate < baseline * 1.05
		{
			self.depth = previous;
			self.best_rate = self.best_rate.max(rate);
			return;
		}
		self.best_rate = self.best_rate.max(rate);
		if self.depth < self.max && rate >= self.best_rate * 0.90 {
			self.trial = Some((self.depth, rate));
			self.depth += 1;
		}
	}
}
#[cfg(test)]
mod tests {
	use super::*;
	use std::time::Duration;
	#[test]
	fn balanced_depth_increases_slowly_and_halves_under_pressure() {
		let mut c = Controller::new(16, 2);
		for _ in 0..3 {
			c.update(10.0, 1.0, 5.0, Pressure::default(), false, true);
		}
		assert_eq!(c.depth, 3);
		for _ in 0..3 {
			c.update(10.0, 1.0, 5.0, Pressure::default(), false, true);
		}
		assert_eq!(c.depth, 2);
		c.depth = 8;
		c.update(10.0, 200.0, 5.0, Pressure::default(), false, true);
		assert_eq!(c.depth, 8);
		c.update(10.0, 200.0, 5.0, Pressure::default(), false, true);
		assert_eq!(c.depth, 4);
		for _ in 0..8 {
			c.update(10.0, 1.0, 1500.0, Pressure::default(), false, true);
		}
		assert_eq!(c.depth, 1);
	}
	#[test]
	fn own_io_stall_without_target_symptoms_does_not_throttle() {
		// Sınama ortamındaki kayıtlarda boşta bir düğümde PSI full %60-80 iken
		// hedef kuyruğu 0 idi; bu durum kısma nedeni olmamalı.
		let own = Pressure {
			queue: Some(0),
			stall: Some(0.8),
		};
		let mut c = Controller::new(16, 4);
		for _ in 0..10 {
			c.update(10.0, 2.0, 300.0, own, false, true);
		}
		assert!(c.depth >= 4);
		assert!(c.delay.is_zero());
		let loaded = Pressure {
			queue: Some(12),
			stall: Some(0.8),
		};
		c.update(10.0, 2.0, 300.0, loaded, false, true);
		c.update(10.0, 2.0, 300.0, loaded, false, true);
		assert!(c.depth < 4);
		assert_eq!(c.delay, Duration::from_millis(5));
	}
	#[test]
	fn writer_backlog_blocks_growth_without_throttling_reads() {
		let mut c = Controller::new(16, 4);
		for _ in 0..12 {
			c.update(10.0, 1.0, 5.0, Pressure::default(), true, true);
		}
		assert_eq!(c.depth, 4);
		assert!(c.delay.is_zero());
	}
	#[test]
	fn issue_delay_scales_with_request_size() {
		let mut c = Controller::new(16, 1);
		c.delay = Duration::from_millis(100);
		assert_eq!(
			c.issue_delay(super::super::CHUNK_BYTES),
			Duration::from_millis(100)
		);
		assert!(c.issue_delay(4096) < Duration::from_micros(100));
	}
}
