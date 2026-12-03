use super::*;
use crate::i18n::{Language, enter_language};
use std::process::Command;

#[test]
fn confirmation_accepts_corrected_input_in_both_languages() {
	for (language, input, prompt, attempts) in [
		(Language::English, &b"Y\nYES\n"[..], "[type YES]", 2),
		(
			Language::Turkish,
			&b"\xff\n\n EVET \r\n"[..],
			"[EVET yazın]",
			3,
		),
	] {
		let _language = enter_language(language);
		let mut output = Vec::new();
		prompt_confirmation("?", input, &mut output).unwrap();
		assert_eq!(
			str::from_utf8(&output).unwrap().matches(prompt).count(),
			attempts
		);
	}
}

#[test]
fn confirmation_rejects_three_incorrect_answers() {
	let _language = enter_language(Language::English);
	let mut input = &b"Y\n\nYes\nYES\n"[..];
	let mut output = Vec::new();
	let error = prompt_confirmation("Continue?", &mut input, &mut output).unwrap_err();
	assert!(error.to_string().contains("after 3 attempts"));
	assert_eq!(input, b"YES\n");
	let output = str::from_utf8(&output).unwrap();
	assert_eq!(output.matches("[type YES]").count(), 3);
	assert!(output.contains("(2 remaining)"));
	assert!(output.contains("(1 remaining)"));
}

#[test]
fn confirmation_cancels_immediately_at_eof() {
	let _language = enter_language(Language::English);
	let mut output = Vec::new();
	let error = prompt_confirmation("Continue?", io::empty(), &mut output).unwrap_err();
	assert_eq!(error.to_string(), "Operation cancelled by the operator");
	assert_eq!(output, b"Continue? [type YES]: ");
}

struct FakeEsxi {
	mount: PathBuf,
	target: PathBuf,
	vmx: String,
	current: String,
	power: bool,
	snapshots: Vec<(u32, String)>,
	target_marker: Option<String>,
	target_locked: bool,
	target_running: bool,
	target_attached: bool,
	san_read_only: bool,
	fail: String,
	cleanup_fail: String,
	fail_timed_out: bool,
	seen: Vec<String>,
}
impl FakeEsxi {
	fn actual(&self, remote: &str) -> PathBuf {
		self.mount
			.join(remote.strip_prefix("/vmfs/volumes/").unwrap())
	}
	fn quoted(command: &str) -> Vec<String> {
		command
			.trim_matches('\'')
			.split("' '")
			.map(str::to_string)
			.collect()
	}
	fn qemu(args: &[&str]) -> Result<String> {
		let o = Command::new("qemu-img").args(args).output()?;
		ensure(
			o.status.success(),
			String::from_utf8_lossy(&o.stderr).into_owned(),
		)?;
		Ok(String::from_utf8_lossy(&o.stdout).into_owned())
	}
	fn reply(
		&self,
		path: &Path,
		error: &Path,
		text: &str,
		code: i32,
	) -> Result<process::CommandOutput> {
		process::write_private(path, text)?;
		process::write_private(
			error,
			if code == 0 {
				""
			} else {
				"injected test failure"
			},
		)?;
		Ok(process::CommandOutput {
			code,
			timed_out: code == 124,
		})
	}
}
impl CommandExecutor for FakeEsxi {
	fn execute(
		&mut self,
		spec: &CommandSpec,
		stdout: &Path,
		stderr: &Path,
	) -> Result<process::CommandOutput> {
		let command = format!("{} {}", spec.program, spec.args.join(" "));
		self.seen.push(command.clone());
		if (!self.fail.is_empty() && command.contains(&self.fail))
			|| (!self.cleanup_fail.is_empty() && command.contains(&self.cleanup_fail))
		{
			let code = if self.fail_timed_out { 124 } else { 70 };
			return self.reply(stdout, stderr, "", code);
		}
		if spec.program == "qemu-img" || spec.program == "qemu-nbd" || spec.program == "kill" {
			return ProcessExecutor.execute(spec, stdout, stderr);
		}
		if spec.program == "blockdev" {
			assert!(fs::read_link(&spec.args[1])?.ends_with("fake-san.img"));
			let output = match spec.args[0].as_str() {
				"--getro" => {
					if self.san_read_only {
						"1\n"
					} else {
						"0\n"
					}
				}
				"--setro" => {
					self.san_read_only = true;
					""
				}
				"--setrw" => {
					self.san_read_only = false;
					""
				}
				option => panic!("unexpected blockdev invocation: {option}"),
			};
			return self.reply(stdout, stderr, output, 0);
		}
		if spec.program == "pvesm" {
			match spec.args[0].as_str() {
			"status"=>return self.reply(stdout,stderr,"Name Type Status Total Used Available %\nlocal-lvm lvmthin active 999999999 0 999999999 0\nlocal dir active 999999999 0 999999999 0\n",0),
			"alloc"=>{File::create(&self.target)?.set_len(8*1024*1024)?;return self.reply(stdout,stderr,"successfully created 'local-lvm:vm-100-disk-0'\n",0);},
			"path"=>return self.reply(stdout,stderr,&self.target.to_string_lossy(),0),
			"list" => {
				let mut list = String::from("Volid Format Type Size VMID\n");
				if self.target.is_file() { list.push_str("local-lvm:vm-100-disk-0 raw images 8388608 100\n"); }
				return self.reply(stdout, stderr, &list, 0);
			}
			"free" => {
				assert_eq!(spec.args[1], "local-lvm:vm-100-disk-0");
				fs::remove_file(&self.target)?;
				return self.reply(stdout, stderr, "", 0);
			}
			_=>{}
		}
		}
		if spec.program == "pvenode" {
			assert_eq!(&spec.args[..2], ["task", "list"]);
			return self.reply(stdout, stderr, "[]", 0);
		}
		if spec.program == "qm" {
			let output = match spec.args[0].as_str() {
				"create" => {
					assert!(self.target_marker.is_none());
					let desc = spec
						.args
						.windows(2)
						.find(|pair| pair[0] == "--description")
						.unwrap();
					self.target_marker = Some(desc[1].clone());
					String::new()
				}
				"list" if self.target_marker.is_some() => {
					"VMID NAME STATUS\n100 guest stopped\n".into()
				}
				"config" => {
					let desc = self.target_marker.as_deref().unwrap();
					let lock = if self.target_locked {
						"lock: migrate\n"
					} else {
						""
					};
					format!("description: {desc}\n{lock}")
				}
				"set" => {
					self.target_locked |= spec.args.iter().any(|arg| arg == "--lock");
					self.target_attached |= spec.args.iter().any(|arg| arg == "--scsi0");
					String::new()
				}
				"unlock" => {
					self.target_locked = false;
					String::new()
				}
				"start" => {
					self.target_running = true;
					String::new()
				}
				"stop" => {
					assert!(!self.target_locked);
					self.target_running = false;
					String::new()
				}
				"status" if self.target_running => "status: running\n".into(),
				"status" => "status: stopped\n".into(),
				"destroy" => {
					assert!(
						self.target_marker.is_some() && !self.target_locked && !self.target_running
					);
					assert!(!spec.args.iter().any(|arg| arg == "--skiplock"));
					self.target_marker = None;
					if self.target_attached && self.target.is_file() {
						fs::remove_file(&self.target)?;
					}
					String::new()
				}
				_ => String::new(),
			};
			return self.reply(stdout, stderr, &output, 0);
		}
		if spec.program == "sshfs" || spec.program == "fusermount3" {
			return self.reply(stdout, stderr, "", 0);
		}
		if spec.program == "ssh" {
			if spec.args.iter().any(|s| s == "-O") {
				return self.reply(stdout, stderr, "", 0);
			}
			let remote = spec.args.last().unwrap();
			let a = Self::quoted(remote);
			let text = match a.first().map(String::as_str) {
				Some("vim-cmd") => match a[1].as_str() {
					"vmsvc/get.config" => "vmPathName = \"[ds] vm/guest.vmx\",\n".into(),
					"vmsvc/power.getstate" => {
						if self.power {
							"Retrieved runtime info\nPowered on\n".into()
						} else {
							"Powered off\n".into()
						}
					}
					"vmsvc/power.shutdown" => {
						self.power = false;
						String::new()
					}
					"vmsvc/get.tasklist" => "(ManagedObjectReference) []\n".into(),
					"vmsvc/snapshot.get" => {
						let rows = self
							.snapshots
							.iter()
							.map(|(id, name)| {
								format!("--Snapshot Name : {name}\n--Snapshot Id : {id}\n")
							})
							.collect::<String>();
						format!("Get Snapshot:\n{rows}")
					}
					"vmsvc/snapshot.create" => {
						self.snapshots
							.push((self.snapshots.len() as u32 + 1, a[3].clone()));
						let parent = self.actual(&self.current);
						let relative = format!("snap{}.vmdk", self.snapshots.len());
						let child = parent.parent().unwrap().join(&relative);
						Self::qemu(&[
							"create",
							"-f",
							"vmdk",
							"-F",
							"vmdk",
							"-b",
							parent.file_name().unwrap().to_str().unwrap(),
							"-o",
							"subformat=twoGbMaxExtentSparse",
							child.to_str().unwrap(),
						])?;
						let output = Command::new("qemu-io")
							.args([
								"-f",
								"vmdk",
								"-c",
								&format!("write -P {} 1M 64K", self.snapshots.len() + 32),
								child.to_str().unwrap(),
							])
							.output()?;
						ensure(output.status.success(), "qemu-io failed")?;
						self.current = format!("/vmfs/volumes/ds/vm/{relative}");
						let vmx = vmx_text(&relative);
						fs::write(self.actual(&self.vmx), vmx)?;
						String::new()
					}
					"vmsvc/snapshot.remove" => {
						assert_eq!(a[4], "0");
						let id = a[3].parse().unwrap();
						let i = self
							.snapshots
							.iter()
							.position(|(existing, _)| *existing == id)
							.unwrap();
						self.snapshots.remove(i);
						if self.snapshots.is_empty() {
							self.current = "/vmfs/volumes/ds/vm/base.vmdk".into();
							fs::write(self.actual(&self.vmx), vmx_text("base.vmdk"))?;
						}
						String::new()
					}
					_ => return Err(Error(format!("Sahte ESXi komutu eksik: {a:?}"))),
				},
				Some("mkdir" | "rmdir") => {
					let path = self.actual(&a[1]);
					let result = if a[0] == "mkdir" {
						fs::create_dir(path)
					} else {
						fs::remove_dir(path)
					};
					return self.reply(stdout, stderr, "", i32::from(result.is_err()));
				}
				Some("cat") => fs::read_to_string(self.actual(&a[1]))?,
				Some("readlink") => a[2].clone(),
				Some("esxcli") => {
					"MountPoint,VolumeName,UUID,Free\n/vmfs/volumes/ds,ds,ds,1099511627776\n".into()
				}
				Some("vmkfstools") => {
					if a[1] == "-i" {
						let from = self.actual(&a[2]);
						let to = self.actual(&a[3]);
						Self::qemu(&[
							"convert",
							"-f",
							"vmdk",
							"-O",
							"vmdk",
							"-o",
							"subformat=monolithicFlat",
							from.to_str().unwrap(),
							to.to_str().unwrap(),
						])?;
					}
					String::new()
				}
				Some("stat") => fs::metadata(self.actual(&a[3]))?.len().to_string(),
				_ if remote.starts_with("set -eu") => {
					let name = remote
						.split("dd if='")
						.nth(1)
						.and_then(|s| s.split('\'').next())
						.ok_or_else(|| Error("hash command".into()))?;
					let data = fs::read(self.actual(name))?;
					format!("{}  -\n", crate::sha256::digest(&data))
				}
				_ => return Err(Error(format!("Beklenmeyen sahte SSH: {remote}"))),
			};
			return self.reply(stdout, stderr, &text, 0);
		}
		Err(Error(format!("Beklenmeyen sahte komut: {command}")))
	}
}
fn vmx_text(file: &str) -> String {
	format!(
		"memSize = \"512\"\nnumvcpus = \"1\"\nscsi0.virtualDev = \"lsilogic\"\nscsi0:0.fileName = \"{file}\"\n"
	)
}
struct Fixture {
	_language: crate::i18n::LanguageScope,
	engine: Engine<FakeEsxi>,
	root: PathBuf,
}
impl Fixture {
	fn new(method: Method) -> Self {
		let language = crate::i18n::enter_language(crate::i18n::Language::Turkish);
		let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("target/flows")
			.join(format!(
				"{}-{}",
				std::process::id(),
				SystemTime::now()
					.duration_since(UNIX_EPOCH)
					.unwrap()
					.as_nanos()
			));
		let cfg = Config {
			method,
			esxi: "192.0.2.10".into(),
			esxi_vmid: 1,
			vmid: 100,
			storage: "local-lvm".into(),
			execute: true,
			yes: true,
			remove_snapshots: true,
			iterations: 0,
			log_root: root.join("log"),
			state_root: root.join("state"),
			run_root: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
				.parent()
				.unwrap()
				.parent()
				.unwrap()
				.join(".r"),
			..Config::default()
		};
		let fake = FakeEsxi {
			mount: PathBuf::new(),
			target: root.join("target.raw"),
			vmx: "/vmfs/volumes/ds/vm/guest.vmx".into(),
			current: "/vmfs/volumes/ds/vm/base.vmdk".into(),
			power: method != Method::Offline,
			snapshots: Vec::new(),
			target_marker: None,
			target_locked: false,
			target_running: false,
			target_attached: false,
			san_read_only: false,
			fail: String::new(),
			cleanup_fail: String::new(),
			fail_timed_out: false,
			seen: Vec::new(),
		};
		let mut e = Engine::new(cfg, fake, None).unwrap();
		let source = e.mount.join("ds/vm");
		fs::create_dir_all(&source).unwrap();
		e.journal.executor.mount = e.mount.clone();
		e.vmx = "/vmfs/volumes/ds/vm/guest.vmx".into();
		FakeEsxi::qemu(&[
			"create",
			"-f",
			"vmdk",
			"-o",
			"subformat=twoGbMaxExtentSparse",
			source.join("base.vmdk").to_str().unwrap(),
			"8M",
		])
		.unwrap();
		fs::write(source.join("guest.vmx"), vmx_text("base.vmdk")).unwrap();
		e.refresh("fixture").unwrap();
		e.initial = e.current.clone();
		e.sizes = vec![8 * 1024 * 1024];
		e.cfg.disk_bus = "scsi".into();
		e.cfg.scsi_hw = Some("lsi".into());
		e.cfg.bios = "seabios".into();
		Self {
			engine: e,
			root,
			_language: language,
		}
	}
	fn perform_connected(&mut self) -> Result<()> {
		let result = self.engine.perform_connected();
		self.engine.finish(result)
	}
	fn source_lock_dir(&self) -> PathBuf {
		self.engine.journal.executor.actual(&format!(
			"{}/.esxi2pve.lock",
			self.engine.vmx.rsplit_once('/').unwrap().0
		))
	}
	fn compare(&mut self) {
		let source = self.engine.local(&self.engine.paths()[0]).unwrap();
		FakeEsxi::qemu(&[
			"compare",
			"-f",
			"vmdk",
			"-F",
			"raw",
			source.to_str().unwrap(),
			self.engine.targets[0].path.to_str().unwrap(),
		])
		.unwrap();
	}
}
impl Drop for Fixture {
	fn drop(&mut self) {
		for i in 0..self.engine.nbds.len() {
			let _ = self.engine.stop_nbd(i);
		}
		let _ = fs::remove_dir_all(&self.engine.run);
		let _ = fs::remove_dir_all(&self.root);
	}
}
#[test]
fn offline_full_copy_verified_before_attach() {
	let mut f = Fixture::new(Method::Offline);
	f.engine.offline().unwrap();
	f.compare();
	let seen = &f.engine.journal.executor.seen;
	let compare = seen
		.iter()
		.position(|s| s.contains("qemu-img compare"))
		.unwrap();
	let attach = seen.iter().position(|s| s.contains("--scsi0")).unwrap();
	assert!(compare < attach);
	assert!(!seen.iter().any(|s| s.starts_with("qm start")));
}
#[test]
fn snapshot_zero_iterations_final_delta() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	f.engine.snapshot_iterative().unwrap();
	f.compare();
	assert_eq!(f.engine.journal.executor.snapshots.len(), 1);
	// QEMU fark motoru klon taban özetlerini kullanmaz; tam tarama yapılmaz.
	assert!(!f.engine.journal.dir.join("target-0.sha256").exists());
	// Son fark aynı donmuş zincir için paralel okuma yollarıyla uygulanır.
	let readers = f
		.engine
		.journal
		.executor
		.seen
		.iter()
		.filter(|s| s.starts_with("qemu-nbd "))
		.count();
	assert_eq!(readers, f.engine.cfg.transfer.source_readers);
	assert!(f.engine.nbds.iter().all(|n| n.stopped));
	assert!(
		f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.contains("qemu-img map"))
	);
}
#[test]
fn final_compare_matches_after_a_clean_final_delta() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	f.engine.cfg.final_compare = true;
	f.engine.snapshot_iterative().unwrap();
	f.compare();
	assert_eq!(f.engine.final_repaired, Some(0));
	let record = f.engine.journal.dir.join("final-compare-0.json");
	assert_eq!(process::read_text(&record).unwrap().trim(), "[]");
	assert!(
		!f.engine
			.journal
			.dir
			.join("final-repair-0.verified.jsonl")
			.exists()
	);
	let state = json::parse(&process::read_text(&f.engine.journal.dir.join("state.json")).unwrap())
		.unwrap();
	assert_eq!(
		state
			.get("final_compare_repaired_bytes")
			.unwrap()
			.integer()
			.unwrap(),
		0
	);
	assert!(f.engine.nbds.iter().all(|n| n.stopped));
}
#[test]
fn final_compare_repairs_only_the_damaged_block_and_records_it() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	f.engine.snapshot_iterative().unwrap();
	// Parça doğrulamasının göremeyeceği, plan dışı bir hedef hasarı.
	let target = f.engine.targets[0].path.clone();
	let mut bytes = fs::read(&target).unwrap();
	bytes[6 * 1024 * 1024 + 3] ^= 0x5a;
	fs::write(&target, &bytes).unwrap();
	f.engine.final_compare().unwrap();
	f.compare();
	let block = 4 * 1024 * 1024u64;
	assert_eq!(f.engine.final_repaired, Some(block));
	let record = process::read_text(&f.engine.journal.dir.join("final-compare-0.json")).unwrap();
	assert_eq!(
		disk::encode_ranges(&[disk::Range {
			start: block,
			length: block,
		}]),
		record
	);
	let repaired =
		process::read_text(&f.engine.journal.dir.join("final-repair-0.verified.jsonl")).unwrap();
	assert_eq!(repaired.lines().count(), 1);
	let resources = process::read_text(&f.engine.journal.dir.join("resources.jsonl")).unwrap();
	assert!(resources.contains("final-compare-repaired"));
}
#[test]
fn final_compare_is_rejected_where_it_cannot_apply() {
	for (method, engine) in [
		(Method::Offline, DeltaEngine::Qemu),
		(Method::LiveClone, DeltaEngine::Qemu),
		(Method::SnapshotIterative, DeltaEngine::Clone),
	] {
		let cfg = Config {
			method,
			delta_engine: engine,
			final_compare: true,
			esxi: "192.0.2.10".into(),
			esxi_vmid: 1,
			vmid: 100,
			..Config::default()
		};
		assert!(cfg.validate().is_err());
	}
	assert_eq!(super::repair_limit(8 * 1024 * 1024), 64 * 1024 * 1024);
	assert_eq!(super::repair_limit(200 << 30), 2 << 30);
}
#[test]
fn snapshot_iteration_chain() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	f.engine.cfg.iterations = 2;
	f.engine.snapshot_iterative().unwrap();
	f.compare();
	assert_eq!(f.engine.journal.executor.snapshots.len(), 2);
}
#[test]
fn live_clone_final_hash_verification() {
	let mut f = Fixture::new(Method::LiveClone);
	f.engine.live_clone().unwrap();
	f.compare();
	assert!(f.engine.journal.dir.join("target-0.sha256").exists());
	assert!(
		f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.contains("sha256sum"))
	);
}
#[test]
fn graceful_shutdown_failure_never_copies_or_starts() {
	let mut f = Fixture::new(Method::Offline);
	f.engine.journal.executor.power = true;
	f.engine.journal.executor.fail = "vmsvc/power.shutdown".into();
	assert!(f.engine.offline().is_err());
	assert!(
		!f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.contains("qemu-img convert") || s.starts_with("qm start"))
	);
}
#[test]
fn initial_clone_failure_leaves_source_running() {
	let mut f = Fixture::new(Method::LiveClone);
	f.engine.journal.executor.fail = "'vmkfstools' '-i'".into();
	assert!(f.engine.live_clone().is_err());
	assert!(f.engine.journal.executor.power);
	assert!(
		!f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.contains("power.shutdown"))
	);
}
#[test]
fn delta_map_failure_no_target_start_or_fallback() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	f.engine.journal.executor.fail = "qemu-img map".into();
	assert!(f.engine.snapshot_iterative().is_err());
	assert!(!f.engine.journal.executor.power);
	assert!(
		!f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.starts_with("qm start"))
	);
	let clone_calls = f
		.engine
		.journal
		.executor
		.seen
		.iter()
		.filter(|s| s.contains("'vmkfstools' '-i'"))
		.count();
	assert_eq!(clone_calls, 1);
}
#[test]
fn compare_failure_no_attach() {
	let mut f = Fixture::new(Method::Offline);
	f.engine.journal.executor.fail = "qemu-img compare".into();
	assert!(f.engine.offline().is_err());
	assert!(
		!f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.contains("--scsi0"))
	);
}
#[test]
fn source_state_ssh_failure_not_treated_as_off() {
	let mut f = Fixture::new(Method::Offline);
	f.engine.journal.executor.fail = "power.getstate".into();
	assert!(f.engine.require_source_off().is_err());
}
#[test]
fn mirror_space_failure_precedes_shutdown() {
	let mut f = Fixture::new(Method::LiveMirror);
	f.engine.cfg.staging_storage = Some("missing".into());
	assert!(f.engine.live_mirror().is_err());
	assert!(
		!f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.contains("power.shutdown") || s.starts_with("qm start"))
	);
}
#[test]
fn wrong_nbd_pid_not_killed() {
	let mut f = Fixture::new(Method::Offline);
	f.engine.nbds.push(Nbd {
		pid: std::process::id(),
		socket: f.engine.run.join("not-ours.sock"),
		stopped: false,
	});
	assert!(f.engine.stop_nbd(0).is_err());
	f.engine.nbds[0].stopped = true;
	assert!(
		!f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.starts_with("kill "))
	);
}

#[test]
fn source_secure_boot_disabled_stays_disabled() {
	let mut f = Fixture::new(Method::Offline);
	f.engine.cfg.bios = "ovmf".into();
	f.engine.offline().unwrap();
	assert!(
		f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.contains("pre-enrolled-keys=0"))
	);
}
#[test]
fn secure_boot_cannot_be_silently_downgraded() {
	let mut f = Fixture::new(Method::Offline);
	f.engine.initial.as_mut().unwrap().secure_boot = true;
	f.engine.cfg.bios = "seabios".into();
	assert!(f.engine.configure().is_err());
	assert!(
		!f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.starts_with("qm create"))
	);
}

#[test]
fn sshfs_failure_precedes_any_source_lock_or_target_creation() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	f.engine.journal.executor.fail = "sshfs ".into();
	let error = f.engine.perform_connected().unwrap_err();
	assert!(error.to_string().contains("injected test failure"));
	assert_eq!(f.engine.journal.phase, "source_mount");
	assert!(!f.engine.create_attempted);
	assert!(!f.engine.created);
	assert!(!f.engine.source_lock_held);
	assert!(!f.engine.shutdown_attempted);
	assert!(f.engine.mount_attempted);
	assert!(!f.engine.mount_established);
	let seen = &f.engine.journal.executor.seen;
	assert!(!seen.iter().any(|s| s.starts_with("qm create")
		|| s.contains("'mkdir'")
		|| s.contains("snapshot.create")
		|| s.contains("power.shutdown")));
	let note = process::read_text(&f.engine.journal.dir.join("RECOVERY.txt")).unwrap();
	assert!(note.contains("Hedef oluşturma komutu denendi: HAYIR"));
	assert!(!note.contains("Live Mirror henüz"));
}
#[test]
fn plan_checks_transport_then_unmounts_without_changing_vm() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	f.engine.cfg.execute = false;
	f.perform_connected().unwrap();
	assert_eq!(f.engine.journal.phase, "planned");
	assert!(f.engine.mount_attempted);
	assert!(!f.engine.mount_established);
	let seen = &f.engine.journal.executor.seen;
	let mount = seen.iter().position(|s| s.starts_with("sshfs ")).unwrap();
	let unmount = seen
		.iter()
		.position(|s| s.starts_with("fusermount3 "))
		.unwrap();
	assert!(mount < unmount);
	assert!(!seen.iter().any(|s| s.starts_with("qm create")
		|| s.contains("snapshot.create")
		|| s.contains("power.shutdown")
		|| s.contains("'mkdir'")));
}

#[test]
fn plan_and_migrate_restore_san_mode_on_success_and_failure() {
	for (execute, success) in [(false, true), (false, false), (true, true), (true, false)] {
		let mut f = Fixture::new(Method::SnapshotIterative);
		let path = f.root.join("fake-san.img");
		File::create(&path).unwrap();
		f.engine.cfg.execute = execute;
		f.engine.cfg.source_backend = SourceBackend::San;
		f.engine.san = Some(
			San::mode_fixture(
				&path,
				"3600000000000000000000000000000a1",
				&f.root.join("san-locks"),
			)
			.unwrap(),
		);
		f.engine
			.san
			.as_mut()
			.unwrap()
			.protect(&mut f.engine.journal)
			.unwrap();
		assert!(f.engine.journal.executor.san_read_only);
		let transfer = if success {
			Ok(())
		} else {
			Err(Error("injected transfer failure".into()))
		};
		assert_eq!(f.engine.finish(transfer).is_ok(), success);
		assert!(!f.engine.journal.executor.san_read_only);
		assert!(f.engine.san.is_none());
	}
}
#[test]
fn failed_target_create_releases_source_lock_and_records_attempt() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	f.engine.journal.executor.fail = "qm create ".into();
	let error = f.perform_connected().unwrap_err();
	assert!(error.to_string().contains("injected test failure"));
	assert_eq!(f.engine.journal.phase, "target_creation");
	assert!(f.engine.create_attempted && !f.engine.mount_established);
	assert!(!f.source_lock_dir().exists());
	assert!(!f.engine.created && !f.engine.start_attempted);
	let note = process::read_text(&f.engine.journal.dir.join("RECOVERY.txt")).unwrap();
	assert!(note.contains("Hedef oluşturma komutu denendi: EVET"));
	assert!(note.contains("Kaynak kilidini bırakma komutu denendi: EVET"));
	assert!(!note.contains("hedef VM oluşturma aşamasına ulaşmadı"));
	let state = json::parse(&process::read_text(&f.engine.journal.dir.join("state.json")).unwrap())
		.unwrap();
	assert!(matches!(
		state.get("source_lock_held"),
		Ok(Value::Bool(false))
	));
	let resources = process::read_text(&f.engine.journal.dir.join("resources.jsonl")).unwrap();
	assert!(
		resources.contains("source-lock-acquired") && resources.contains("source-lock-released")
	);
}

#[test]
fn existing_source_lock_is_not_released_by_the_job_that_failed_to_acquire_it() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	let lock = f.source_lock_dir();
	fs::create_dir(&lock).unwrap();
	assert!(f.perform_connected().is_err());
	assert_eq!(f.engine.journal.phase, "source_lock");
	assert!(!f.engine.source_lock_held && !f.engine.create_attempted);
	assert!(lock.is_dir());
	assert!(
		!f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.contains("'rmdir'"))
	);
}

#[test]
fn copy_failure_removes_snapshot_and_target_disks_then_releases_source_lock() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	f.engine.journal.executor.fail = "qemu-img convert ".into();
	assert!(f.perform_connected().is_err());
	assert_eq!(f.engine.journal.phase, "online_precopy");
	assert!(f.engine.journal.executor.power);
	assert!(f.engine.journal.executor.snapshots.is_empty());
	assert!(f.engine.journal.executor.target_marker.is_none());
	assert!(!f.engine.journal.executor.target.exists());
	assert!(!f.source_lock_dir().exists());
	let commands = &f.engine.journal.executor.seen;
	let unlock = commands
		.iter()
		.position(|s| s.starts_with("qm unlock"))
		.unwrap();
	let destroy = commands
		.iter()
		.position(|s| s.starts_with("qm destroy"))
		.unwrap();
	let snapshot = commands
		.iter()
		.position(|s| s.contains("vmsvc/snapshot.remove"))
		.unwrap();
	let release = commands.iter().position(|s| s.contains("'rmdir'")).unwrap();
	assert!(unlock < destroy && destroy < snapshot && snapshot < release);
}

#[test]
fn uncertain_source_changes_and_nbd_start_still_release_source_lock() {
	for (method, command, phase) in [
		(
			Method::SnapshotIterative,
			"vmsvc/snapshot.create",
			"target_creation",
		),
		(
			Method::SnapshotIterative,
			"'vmkfstools' '-i'",
			"online_precopy",
		),
		(Method::Offline, "vmsvc/power.shutdown", "source_shutdown"),
		(
			Method::SnapshotIterative,
			"qemu-nbd ",
			"snapshot_final_replay",
		),
	] {
		let mut f = Fixture::new(method);
		f.engine.journal.executor.power = true;
		f.engine.journal.executor.fail = command.into();
		f.engine.journal.executor.fail_timed_out = true;
		let error = f.perform_connected().unwrap_err();
		assert!(error.to_string().contains("(124)"), "{command}: {error}");
		assert_eq!(f.engine.journal.phase, phase);
		assert!(!f.source_lock_dir().exists());
		assert!(f.engine.source_lock_release_attempted);
		assert!(f.engine.target_destroyed);
	}
}

#[test]
fn failed_target_start_destroys_target_and_releases_source_lock() {
	let mut f = Fixture::new(Method::Offline);
	f.engine.cfg.start = true;
	f.engine.journal.executor.fail = "qm start ".into();
	assert!(f.perform_connected().is_err());
	assert!(f.engine.start_attempted);
	assert!(f.engine.target_destroyed);
	assert!(!f.source_lock_dir().exists());
}

#[test]
fn uncertain_source_lock_release_is_not_retried() {
	let mut f = Fixture::new(Method::Offline);
	f.engine.journal.executor.fail = "'rmdir'".into();
	f.engine.journal.executor.fail_timed_out = true;
	let error = f.perform_connected().unwrap_err();
	assert!(error.to_string().contains("(124)"));
	assert_eq!(f.engine.journal.phase, "cleanup");
	assert!(f.engine.transfer_verified && !f.engine.target_destroyed);
	assert!(f.engine.source_lock_held && f.engine.source_lock_release_attempted);
	assert_eq!(
		f.engine
			.journal
			.executor
			.seen
			.iter()
			.filter(|s| s.contains("'rmdir'"))
			.count(),
		1
	);
}

#[test]
fn successful_migration_consolidates_its_snapshots_newest_first() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	f.engine.cfg.iterations = 1;
	f.perform_connected().unwrap();
	assert_eq!(f.engine.journal.phase, "completed");
	assert!(f.engine.transfer_verified && f.engine.snapshots_cleaned);
	assert!(f.engine.journal.executor.snapshots.is_empty());
	assert!(f.engine.journal.executor.target_marker.is_some());
	assert!(!f.source_lock_dir().exists());
	let removals: Vec<_> = f
		.engine
		.journal
		.executor
		.seen
		.iter()
		.filter(|s| s.contains("vmsvc/snapshot.remove"))
		.collect();
	assert_eq!(removals.len(), 2);
	assert!(removals[0].ends_with("'1' '2' '0'") && removals[1].ends_with("'1' '1' '0'"));
}

#[test]
fn snapshots_are_left_on_esxi_unless_removal_is_requested() {
	for transfer_fails in [false, true] {
		let mut f = Fixture::new(Method::SnapshotIterative);
		f.engine.cfg.iterations = 1;
		f.engine.cfg.remove_snapshots = false;
		if transfer_fails {
			f.engine.journal.executor.fail = "qemu-img convert ".into();
		}
		assert_eq!(f.perform_connected().is_err(), transfer_fails);
		let executor = &f.engine.journal.executor;
		assert!(!executor.snapshots.is_empty());
		assert!(!executor.seen.iter().any(|s| s.contains("snapshot.remove")));
		assert!(!f.engine.snapshots_cleaned);
		assert!(!f.source_lock_dir().exists());
		assert_eq!(f.engine.target_destroyed, transfer_fails);
		let resources = fs::read_to_string(f.engine.journal.dir.join("resources.jsonl")).unwrap();
		assert_eq!(
			resources.matches("\"snapshot-kept\"").count(),
			f.engine.snapshots.len()
		);
		let recovery = fs::read_to_string(f.engine.journal.dir.join("RECOVERY.txt")).unwrap();
		assert!(recovery.contains("--remove-snapshots"), "{recovery}");
	}
}

#[test]
fn a_cleanup_failure_does_not_prevent_other_cleanup_steps() {
	for (cleanup_failure, target_destroyed, snapshots_cleaned) in [
		("vmsvc/snapshot.remove", true, false),
		("qm destroy ", false, true),
	] {
		let mut f = Fixture::new(Method::SnapshotIterative);
		f.engine.journal.executor.fail = "qemu-img convert ".into();
		f.engine.journal.executor.cleanup_fail = cleanup_failure.into();
		let error = f.perform_connected().unwrap_err().to_string();
		assert!(
			error.contains("qemu-img") && error.contains("Temizlik tamamlanamadı"),
			"{error}"
		);
		assert_eq!(f.engine.target_destroyed, target_destroyed);
		assert_eq!(f.engine.snapshots_cleaned, snapshots_cleaned);
		assert!(!f.source_lock_dir().exists());
	}
}

#[test]
fn a_foreign_target_is_never_unlocked_or_removed() {
	let mut f = Fixture::new(Method::Offline);
	f.engine.journal.executor.fail = "qm create ".into();
	f.engine.journal.executor.target_marker = Some("different job".into());
	f.engine.journal.executor.target_locked = true;
	let error = f.perform_connected().unwrap_err().to_string();
	assert!(
		error.contains("PVE hedefi bu işe ait olarak doğrulanamadı"),
		"{error}"
	);
	assert!(
		!f.engine
			.journal
			.executor
			.seen
			.iter()
			.any(|s| s.starts_with("qm unlock")
				|| s.starts_with("qm stop")
				|| s.starts_with("qm destroy"))
	);
	assert!(!f.source_lock_dir().exists());
}

#[test]
fn a_target_created_before_the_create_response_was_lost_is_removed() {
	let mut f = Fixture::new(Method::Offline);
	f.engine.journal.executor.fail = "qm create ".into();
	f.engine.journal.executor.fail_timed_out = true;
	f.engine.journal.executor.target_marker = Some(f.engine.target_marker());
	let error = f.perform_connected().unwrap_err().to_string();
	assert!(error.contains("(124)"), "{error}");
	assert!(f.engine.target_destroyed);
	assert!(f.engine.journal.executor.target_marker.is_none());
	assert!(!f.source_lock_dir().exists());
}

#[test]
fn snapshot_cleanup_uses_create_intent_and_preserves_foreign_snapshots() {
	let mut f = Fixture::new(Method::SnapshotIterative);
	f.engine.journal.executor.fail = "qemu-img convert ".into();
	let result = f.engine.perform_connected();
	assert!(result.is_err());
	f.engine.snapshots[0].1 = None;
	f.engine
		.journal
		.executor
		.snapshots
		.push((19, "backup".into()));
	assert!(f.engine.finish(result).is_err());
	assert!(f.engine.snapshots_cleaned && f.engine.target_destroyed);
	assert_eq!(
		f.engine.journal.executor.snapshots,
		vec![(19, "backup".into())]
	);
	assert!(!f.source_lock_dir().exists());
}

#[test]
fn a_failed_running_mirror_is_stopped_before_its_source_access_is_removed() {
	let mut f = Fixture::new(Method::LiveMirror);
	f.engine.create_attempted = true;
	f.engine.start_attempted = true;
	f.engine.mount_established = true;
	f.engine.journal.executor.target_marker = Some(f.engine.target_marker());
	f.engine.journal.executor.target_running = true;
	f.engine.journal.executor.target_locked = true;
	assert!(f.engine.finish(Err(Error("mirror failed".into()))).is_err());
	let commands = &f.engine.journal.executor.seen;
	let unlock = commands
		.iter()
		.position(|s| s.starts_with("qm unlock"))
		.unwrap();
	let stop = commands
		.iter()
		.position(|s| s.starts_with("qm stop"))
		.unwrap();
	let destroy = commands
		.iter()
		.position(|s| s.starts_with("qm destroy"))
		.unwrap();
	let unmount = commands
		.iter()
		.position(|s| s.starts_with("fusermount3"))
		.unwrap();
	assert!(unlock < stop && stop < destroy && destroy < unmount);
}

#[test]
fn recovery_and_event_texts_follow_job_language_without_changing_keys() {
	let mut fixture = Fixture::new(Method::SnapshotIterative);
	for (language, header, field, message) in [
		(
			crate::i18n::Language::English,
			"Job:",
			"Target creation command attempted: NO",
			"Phase: source_mount",
		),
		(
			crate::i18n::Language::Turkish,
			"İş:",
			"Hedef oluşturma komutu denendi: HAYIR",
			"Aşama: source_mount",
		),
	] {
		crate::i18n::with_language(language, || {
			fixture.engine.cfg.language = language;
			fixture.engine.phase("source_mount").unwrap();
			let note =
				process::read_text(&fixture.engine.journal.dir.join("RECOVERY.txt")).unwrap();
			assert!(note.starts_with(header) && note.contains(field), "{note}");
			let state = json::parse(
				&process::read_text(&fixture.engine.journal.dir.join("state.json")).unwrap(),
			)
			.unwrap();
			assert_eq!(
				state.get("phase").unwrap().string().unwrap(),
				"source_mount"
			);
			assert_eq!(
				state.get("language").unwrap().string().unwrap(),
				language.code()
			);
			let log = process::read_text(&fixture.engine.log_file).unwrap();
			let event = json::parse(log.lines().last().unwrap()).unwrap();
			assert_eq!(event.get("message").unwrap().string().unwrap(), message);
			assert_eq!(
				event.get("language").unwrap().string().unwrap(),
				language.code()
			);
		});
	}
}
