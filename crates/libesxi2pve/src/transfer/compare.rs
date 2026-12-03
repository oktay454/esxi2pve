//! Son mantıksal karşılaştırma: donmuş kaynağı ve hedefi bayt bayt karşılaştırır.
//!
//! Parça doğrulaması yalnız planlanan aralıkları kapsar. Bu tarama fark
//! haritasının atladığı bölgeleri de bulur. Hedef okuması aktarımdaki
//! doğrulama yöntemini (`O_DIRECT` veya açıkça seçilmiş önbellekli) kullanır.
use super::{CHUNK_BYTES, LocalTarget, MAX_SOURCE_READERS, Target, Verification};
use crate::{
	Error, Result,
	disk::{self, NbdReader, Range},
	ensure,
};
use std::{
	path::{Path, PathBuf},
	sync::{
		Mutex,
		atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
	},
	thread,
	time::{Duration, Instant},
};

#[derive(Clone, Debug, Default)]
pub struct CompareReport {
	pub planned_bytes: u64,
	pub compared_bytes: u64,
	pub mismatched_bytes: u64,
	pub elapsed_seconds: f64,
}

fn blocks(ranges: &[Range]) -> Vec<Range> {
	let mut out = Vec::new();
	for range in ranges {
		let mut start = range.start;
		let end = range.start + range.length;
		while start < end {
			let length = (end - start).min(CHUNK_BYTES as u64);
			out.push(Range { start, length });
			start += length;
		}
	}
	out
}

/// Bitişik bölgeleri birleştirir; girdi sıralı olmalıdır.
fn merge(mut ranges: Vec<Range>) -> Vec<Range> {
	ranges.sort_unstable_by_key(|r| r.start);
	let mut out: Vec<Range> = Vec::new();
	for range in ranges {
		if let Some(last) = out
			.last_mut()
			.filter(|last| last.start + last.length == range.start)
		{
			last.length += range.length;
		} else {
			out.push(range);
		}
	}
	out
}

fn remember(slot: &Mutex<Option<Error>>, error: Error) {
	slot.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
		.get_or_insert(error);
}

/// `ranges` içindeki her baytı kaynak NBD ve hedefte karşılaştırır; uyuşmayan
/// bölgeleri sıralı ve birleştirilmiş olarak döndürür. Her soket için tek bir
/// işçi ve tek bir NBD bağlantısı açılır. Herhangi bir okuma hatası taramayı
/// durdurur; eksik tarama başarı sayılmaz.
pub fn compare_ranges(
	sockets: &[PathBuf],
	target: &Path,
	ranges: &[Range],
	size: u64,
	verification: Verification,
	mut observe: impl FnMut(&CompareReport) -> Result<()>,
) -> Result<(Vec<Range>, CompareReport)> {
	ensure(
		(1..=MAX_SOURCE_READERS).contains(&sockets.len()),
		tr!(
			"Kaynak okuma yolu sayısı 1..{max} olmalı",
			max = MAX_SOURCE_READERS
		),
	)?;
	disk::validate_ranges(ranges, size)?;
	super::probe_target(target, size, verification)?;
	let work = blocks(ranges);
	let planned: u64 = work.iter().map(|r| r.length).sum();
	let next = AtomicUsize::new(0);
	let compared = AtomicU64::new(0);
	let mismatched = AtomicU64::new(0);
	let stop = AtomicBool::new(false);
	let mismatches = Mutex::new(Vec::new());
	let failure = Mutex::new(None);
	let started = Instant::now();
	let language = crate::i18n::current_language();
	let report = |done: u64, bad: u64| CompareReport {
		planned_bytes: planned,
		compared_bytes: done,
		mismatched_bytes: bad,
		elapsed_seconds: started.elapsed().as_secs_f64(),
	};
	thread::scope(|scope| {
		let workers: Vec<_> = sockets
			.iter()
			.map(|socket| {
				let (work, next, compared, mismatched, stop, mismatches, failure) = (
					&work,
					&next,
					&compared,
					&mismatched,
					&stop,
					&mismatches,
					&failure,
				);
				scope.spawn(move || {
					let _language = crate::i18n::enter_language(language);
					let result = (|| -> Result<()> {
						let mut source = NbdReader::connect(socket)?;
						ensure(source.size == size, tr!("NBD kapasitesi değişti"))?;
						let local = LocalTarget::open(target, verification)?;
						loop {
							if stop.load(Ordering::Acquire) {
								return Ok(());
							}
							let index = next.fetch_add(1, Ordering::Relaxed);
							let Some(block) = work.get(index) else {
								return Ok(());
							};
							let length = block.length as usize;
							let expected = source.read(block.start, length)?;
							let actual = local.read(block.start, length)?;
							if expected != actual {
								mismatched.fetch_add(block.length, Ordering::Relaxed);
								mismatches
									.lock()
									.unwrap_or_else(|poisoned| poisoned.into_inner())
									.push(*block);
							}
							compared.fetch_add(block.length, Ordering::Relaxed);
						}
					})();
					if let Err(error) = result {
						stop.store(true, Ordering::Release);
						remember(failure, error);
					}
				})
			})
			.collect();
		let mut sampled = Instant::now();
		while !workers.iter().all(|worker| worker.is_finished()) {
			thread::sleep(Duration::from_millis(100));
			if sampled.elapsed() >= Duration::from_secs(1) {
				sampled = Instant::now();
				let current = report(
					compared.load(Ordering::Relaxed),
					mismatched.load(Ordering::Relaxed),
				);
				if let Err(error) = observe(&current) {
					stop.store(true, Ordering::Release);
					remember(&failure, error);
				}
			}
		}
		for worker in workers {
			if worker.join().is_err() {
				remember(
					&failure,
					Error(tr!("Aktarım G/Ç işçisi beklenmedik şekilde durdu")),
				);
			}
		}
	});
	if let Some(error) = failure
		.into_inner()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
	{
		return Err(error);
	}
	let done = compared.into_inner();
	ensure(
		done == planned && next.into_inner() >= work.len(),
		tr!("Karşılaştırma kapsamı tamamlanmadı"),
	)?;
	let found = merge(
		mismatches
			.into_inner()
			.unwrap_or_else(|poisoned| poisoned.into_inner()),
	);
	let last = report(done, mismatched.into_inner());
	observe(&last)?;
	Ok((found, last))
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn blocks_split_at_chunk_size_and_merge_rejoins_neighbours() {
		let ranges = [Range {
			start: 512,
			length: CHUNK_BYTES as u64 * 2 + 512,
		}];
		let split = blocks(&ranges);
		assert_eq!(split.len(), 3);
		assert_eq!(
			split.iter().map(|r| r.length).sum::<u64>(),
			ranges[0].length
		);
		let mut shuffled = split.clone();
		shuffled.reverse();
		assert_eq!(merge(shuffled), ranges.to_vec());
		let apart = vec![
			Range {
				start: 8192,
				length: 512,
			},
			Range {
				start: 0,
				length: 512,
			},
		];
		assert_eq!(merge(apart).len(), 2);
	}
}
