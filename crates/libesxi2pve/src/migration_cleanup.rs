use super::*;

impl<E: CommandExecutor> Engine<E> {
	pub(super) fn finish(&mut self, transfer: Result<()>) -> Result<()> {
		let result = if self.cfg.execute {
			self.finish_migration(transfer)
		} else {
			self.finish_plan(transfer)
		};
		result.map_err(|error| {
			let message = tr!(
				"{error}. Kurtarma: {}",
				self.journal.dir.join("RECOVERY.txt").display(),
				error = error
			);
			let _ = self.journal.log("ERROR", &message);
			let _ = self.save_state();
			Error(message)
		})
	}

	fn finish_plan(&mut self, plan: Result<()>) -> Result<()> {
		self.restore_san();
		self.cleanup_result(plan)?;
		self.phase("planned")?;
		self.journal.log(
			"INFO",
			&tr!("Plan tamamlandı; kaynak/hedef VM değiştirilmedi"),
		)
	}

	fn finish_migration(&mut self, transfer: Result<()>) -> Result<()> {
		self.transfer_verified = transfer.is_ok();
		if self.transfer_verified {
			self.cleanup_step(|engine| engine.phase("cleanup"));
		} else if self.create_attempted {
			let _ = self
				.journal
				.log("INFO", &tr!("Başarısız aktarım temizleniyor"));
			self.cleanup_step(Self::destroy_target);
			if self.target_destroyed {
				for volume in self.allocated_volumes.clone() {
					self.cleanup_step(|engine| engine.free_target_volume(&volume));
				}
			}
		}

		let mirror_needs_source = self.cfg.method == Method::LiveMirror
			&& self.start_attempted
			&& !self.target_destroyed
			&& !self.journal.dir.join("mirror-local.verified").is_file();
		if !mirror_needs_source && self.close_source_readers() {
			self.cleanup_step(Self::unmount);
			if !self.snapshots.is_empty() {
				if self.cfg.remove_snapshots {
					self.cleanup_step(Self::remove_snapshots);
				} else {
					self.cleanup_step(Self::keep_snapshots);
				}
			}
		}
		// SAN'ın işlem içi NBD sunucuları aktarım işlevlerinden dönüşte kapanır.
		self.restore_san();
		// Önceki bir temizlik hatası kaynağın bu işe ait kilidini bırakmayı engellemez.
		if self.source_lock_held && !self.source_lock_release_attempted {
			self.cleanup_step(Self::release_source_lock);
		}
		if self.ssh_connected && !self.mount_established && !mirror_needs_source {
			self.cleanup_step(Self::disconnect);
		}

		self.cleanup_result(transfer)?;
		self.phase("completed")?;
		self.journal
			.log("INFO", &tr!("Aktarım doğrulandı ve temizlik tamamlandı"))
	}

	fn cleanup_result(&self, operation: Result<()>) -> Result<()> {
		if self.cleanup_errors.is_empty() {
			operation
		} else {
			let details = self.cleanup_errors.join(" | ");
			Err(Error(match operation {
				Ok(()) if !self.cfg.execute => tr!(
					"Plan denetlendi; temizlik tamamlanamadı: {details}",
					details = details
				),
				Ok(()) => tr!(
					"Aktarım doğrulandı; temizlik tamamlanamadı: {details}",
					details = details
				),
				Err(error) => tr!(
					"{error}. Temizlik tamamlanamadı: {details}",
					error = error,
					details = details
				),
			}))
		}
	}

	fn restore_san(&mut self) {
		if let Some(san) = self.san.take() {
			for result in san.restore(&mut self.journal) {
				self.cleanup_step(|_| result);
			}
		}
	}

	fn close_source_readers(&mut self) -> bool {
		if let Some(socket) = self.nbd_start_pending.clone() {
			self.cleanup_step(|engine| {
				engine.register_nbd(socket).map(|_| ()).map_err(|error| {
					Error(tr!(
						"Kaynak NBD okuyucusunun kapandığı doğrulanamadı: {error}",
						error = error
					))
				})
			});
		}
		let mut closed = self.nbd_start_pending.is_none();
		for i in 0..self.nbds.len() {
			closed &= self.cleanup_step(|engine| engine.stop_nbd(i));
		}
		closed
	}

	fn cleanup_step(&mut self, operation: impl FnOnce(&mut Self) -> Result<()>) -> bool {
		if let Err(error) = operation(self) {
			let _ = self
				.journal
				.log("WARN", &tr!("Temizlik hatası: {error}", error = error));
			self.cleanup_errors.push(error.0);
			let _ = self.save_state();
			false
		} else {
			true
		}
	}

	fn release_source_lock(&mut self) -> Result<()> {
		self.source_lock_release_attempted = true;
		self.save_state()?;
		let path = self.source_lock.clone();
		self.remote(&["rmdir", &path])?;
		self.source_lock_held = false;
		self.save_state()?;
		self.journal.resource("source-lock-released", &[&path])?;
		self.journal
			.log("INFO", &tr!("Kaynak kilidi bırakıldı: {}", path))
	}

	fn wait_for_idle(
		&mut self,
		mut busy: impl FnMut(&mut Self) -> Result<bool>,
		message: String,
	) -> Result<()> {
		let started = Instant::now();
		while busy(self)? {
			let remaining = self.cfg.command_timeout.saturating_sub(started.elapsed());
			ensure(!remaining.is_zero(), &message)?;
			thread::sleep(remaining.min(Duration::from_secs(2)));
		}
		Ok(())
	}

	fn wait_snapshot_tasks(&mut self) -> Result<()> {
		self.wait_for_idle(
			|engine| {
				let tasks = engine.remote(&[
					"vim-cmd",
					"vmsvc/get.tasklist",
					&engine.cfg.esxi_vmid.to_string(),
				])?;
				let refs = tasks
					.trim()
					.strip_prefix("(ManagedObjectReference)")
					.and_then(|text| text.trim().strip_prefix('['))
					.and_then(|text| text.strip_suffix(']'))
					.ok_or_else(|| Error(tr!("ESXi görev listesi geçersiz")))?;
				Ok(!refs.trim().is_empty())
			},
			tr!("ESXi VM görevleri bitmeden zaman aşımı oluştu"),
		)
	}

	/// `--remove-snapshots` verilmediğinde snapshotlara dokunmaz; yalnız kaydeder.
	fn keep_snapshots(&mut self) -> Result<()> {
		for (name, id) in self.snapshots.clone() {
			let id = id.map(|id| id.to_string()).unwrap_or_default();
			self.journal.resource("snapshot-kept", &[&id, &name])?;
			self.journal.log(
				"WARN",
				&tr!(
					"Snapshot ESXi'de bırakıldı: {name} (id={id})",
					name = name,
					id = id
				),
			)?;
		}
		Ok(())
	}

	fn remove_snapshots(&mut self) -> Result<()> {
		ensure(
			self.source_vmx("cleanup-source-config.txt")? == self.vmx,
			tr!("Snapshot temizliği için kaynak VM kimliği doğrulanamadı"),
		)?;
		self.wait_snapshot_tasks()?;
		let mut text = self.snapshot_text()?;
		let vmid = self.cfg.esxi_vmid.to_string();
		let mut cleaned = true;
		for (name, recorded) in self.snapshots.clone().into_iter().rev() {
			let snapshots = vmware::snapshot_inventory(&text)?;
			let mut matching = snapshots.iter().filter(|(present, _)| *present == name);
			let Some((_, id)) = matching.next() else {
				ensure(
					!snapshots.iter().any(|(_, id)| Some(*id) == recorded),
					tr!("Snapshot kimliği artık işin kaydıyla eşleşmiyor: {}", name),
				)?;
				continue;
			};
			ensure(
				matching.next().is_none() && recorded.is_none_or(|n| n == *id),
				tr!("Snapshot kimliği artık işin kaydıyla eşleşmiyor: {}", name),
			)?;
			let id = id.to_string();
			self.journal
				.resource("snapshot-remove-intent", &[&id, &name])?;
			self.journal.log(
				"INFO",
				&tr!(
					"Snapshot birleştiriliyor: {name} (id={id})",
					name = name,
					id = id
				),
			)?;
			let remove = self.remote(&["vim-cmd", "vmsvc/snapshot.remove", &vmid, &id, "0"]);
			self.wait_snapshot_tasks()?;
			text = self.snapshot_text()?;
			if vmware::snapshot_inventory(&text)?
				.iter()
				.any(|(present, _)| *present == name)
			{
				self.cleanup_step(|_| {
					remove?;
					Err(Error(tr!("Snapshot silindiği doğrulanamadı: {}", name)))
				});
				cleaned = false;
				continue;
			}
			self.journal.resource("snapshot-removed", &[&id, &name])?;
		}
		if cleaned && vmware::snapshot_inventory(&text)?.is_empty() {
			self.refresh("after-snapshot-cleanup")?;
			for path in self.paths() {
				let text = self.remote(&["cat", &path])?;
				let descriptor = vmware::parse_descriptor(&text)?;
				ensure(
					descriptor.parent.is_none()
						&& descriptor.parent_cid.is_none_or(|cid| cid == u32::MAX),
					tr!(
						"Snapshot listesi boş ama kaynak disk hâlâ bir üst diske bağlı: {}",
						path
					),
				)?;
			}
		}
		self.snapshots_cleaned = cleaned;
		self.save_state()
	}

	pub(super) fn target_marker(&self) -> String {
		format!("esxi2pve-{}", self.job)
	}

	pub(super) fn target_exists(&mut self) -> Result<bool> {
		let list = self.journal.run("qm", ["list"])?;
		let mut rows = list.lines().filter(|line| !line.trim().is_empty());
		let Some(header) = rows.next() else {
			return Ok(false);
		};
		ensure(
			header.split_whitespace().next() == Some("VMID"),
			tr!("PVE VM listesi geçersiz"),
		)?;
		let mut exists = false;
		for row in rows {
			let id = row
				.split_whitespace()
				.next()
				.and_then(|id| id.parse::<u32>().ok())
				.ok_or_else(|| Error(tr!("PVE VM listesi geçersiz")))?;
			exists |= id == self.cfg.vmid;
		}
		Ok(exists)
	}

	fn owned_target_config(&mut self, vmid: &str) -> Result<String> {
		let config = self.journal.run("qm", ["config", vmid, "--current", "1"])?;
		let mut descriptions = config
			.lines()
			.filter_map(|line| line.strip_prefix("description:").map(str::trim));
		ensure(
			descriptions.next() == Some(self.target_marker().as_str())
				&& descriptions.next().is_none(),
			tr!("PVE hedefi bu işe ait olarak doğrulanamadı: {}", vmid),
		)?;
		Ok(config)
	}

	fn wait_target_tasks(&mut self) -> Result<()> {
		self.wait_for_idle(
			|engine| {
				let list = engine.journal.run(
					"pvenode",
					[
						"task",
						"list",
						"--source",
						"active",
						"--vmid",
						&engine.vmid(),
						"--output-format",
						"json",
					],
				)?;
				for task in json::parse(&list)?.array()? {
					let status = task.get("status")?.string()?;
					if status.eq_ignore_ascii_case("RUNNING") {
						return Ok(true);
					}
					ensure(
						!status.eq_ignore_ascii_case("UNKNOWN"),
						tr!("PVE hedef görevinin durumu doğrulanamadı"),
					)?;
				}
				Ok(false)
			},
			tr!("PVE hedef görevleri bitmeden zaman aşımı oluştu"),
		)
	}

	fn destroy_target(&mut self) -> Result<()> {
		self.wait_target_tasks()?;
		let vmid = self.vmid();
		if !self.target_exists()? {
			return ensure(
				!self.created,
				tr!(
					"Oluşturulan PVE hedefi yerel envanterde doğrulanamadı: {}",
					vmid
				),
			);
		}
		let config = self.owned_target_config(&vmid)?;
		self.created = true;
		self.journal
			.resource("target-destroy-intent", &[&vmid, &self.target_marker()])?;
		let locks: Vec<_> = config
			.lines()
			.filter_map(|line| line.strip_prefix("lock:").map(str::trim))
			.collect();
		match locks.as_slice() {
			[] => {}
			["migrate"] => {
				self.journal.run("qm", ["unlock", &vmid])?;
			}
			_ => {
				return Err(Error(tr!(
					"PVE hedefinin migrate dışındaki kilidi temizliği engelliyor: {}",
					vmid
				)));
			}
		}
		let status = self.journal.run("qm", ["status", &vmid])?;
		match status.trim() {
			"status: stopped" => {}
			"status: running" => {
				let stop = self.journal.run("qm", ["stop", &vmid]);
				self.wait_target_tasks()?;
				if self.journal.run("qm", ["status", &vmid])?.trim() != "status: stopped" {
					stop?;
					return Err(Error(tr!("PVE hedefinin durduğu doğrulanamadı: {}", vmid)));
				}
			}
			_ => return Err(Error(tr!("PVE hedefinin güç durumu belirsiz: {}", vmid))),
		}
		self.owned_target_config(&vmid)?;
		let destroy = self.journal.run(
			"qm",
			["destroy", &vmid, "--destroy-unreferenced-disks", "0"],
		);
		self.wait_target_tasks()?;
		if self.target_exists()? {
			destroy?;
			return Err(Error(tr!(
				"PVE hedefinin silindiği doğrulanamadı: {}",
				vmid
			)));
		}
		self.target_destroyed = true;
		self.save_state()?;
		self.journal.resource("target-destroyed", &[&vmid])?;
		self.journal
			.log("INFO", &tr!("Bu işin PVE hedefi silindi: {}", vmid))
	}

	fn target_volume_exists(&mut self, volume: &str) -> Result<bool> {
		let (store, _) = volume
			.split_once(':')
			.ok_or_else(|| Error(tr!("Hedef birim kimliği geçersiz: {}", volume)))?;
		let list = self
			.journal
			.run("pvesm", ["list", store, "--vmid", &self.vmid()])?;
		let mut lines = list.lines();
		ensure(
			lines.next().and_then(|line| line.split_whitespace().next()) == Some("Volid"),
			tr!("PVE depolama listesi geçersiz: {}", store),
		)?;
		Ok(lines.any(|line| line.split_whitespace().next() == Some(volume)))
	}

	fn free_target_volume(&mut self, volume: &str) -> Result<()> {
		if self.target_volume_exists(volume)? {
			self.journal.resource("volume-free-intent", &[volume])?;
			self.journal
				.run("pvesm", ["free", volume, "--delay", "30"])?;
			ensure(
				!self.target_volume_exists(volume)?,
				tr!("PVE hedef biriminin silindiği doğrulanamadı: {}", volume),
			)?;
		}
		self.journal.resource("volume-deleted", &[volume])
	}
}
