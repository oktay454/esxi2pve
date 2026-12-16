//! Dört yöntemi yöneten aktarım durum makinesi.
use crate::{
	Config, DeltaEngine, Error, Method, Result, SourceBackend,
	disk::{self, Qmp},
	ensure,
	json::{self, Value},
	process::{self, CommandExecutor, CommandSpec, Journal, ProcessExecutor},
	progress::{self, CopyProgress, CopyTool},
	san::{self, San},
	vmware::{self, Manifest},
};
use std::{
	collections::{BTreeMap, BTreeSet},
	fs::{self, File, OpenOptions},
	io::{self, BufRead, IsTerminal, Write},
	net::TcpStream,
	os::unix::fs::OpenOptionsExt,
	path::{Path, PathBuf},
	thread,
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
const BLOCK: u64 = 64 * 1024 * 1024;
type HealthCallback = Box<dyn FnMut(u32) -> Result<bool>>;

#[path = "migration_cleanup.rs"]
mod cleanup;

#[derive(Debug)]
pub struct Report {
	pub job: String,
	pub phase: String,
	pub state_dir: PathBuf,
	pub log_file: PathBuf,
	pub first_ready_epoch: Option<u64>,
	pub downtime_seconds: Option<u64>,
}
pub struct Migration<E: CommandExecutor = ProcessExecutor> {
	config: Config,
	executor: E,
	health: Option<(Duration, HealthCallback)>,
}
impl Migration<ProcessExecutor> {
	pub fn new(config: Config) -> Self {
		Self::with_executor(config, ProcessExecutor)
	}
}
impl<E: CommandExecutor> Migration<E> {
	pub fn with_executor(config: Config, executor: E) -> Self {
		Self {
			config,
			executor,
			health: None,
		}
	}
	/// Özel uygulama sağlık denetimi; true hazır, false henüz hazır değil. Her çağrı sınırlı sürede dönmelidir.
	pub fn with_health_check(
		mut self,
		timeout: Duration,
		check: impl FnMut(u32) -> Result<bool> + 'static,
	) -> Self {
		self.health = Some((timeout, Box::new(check)));
		self
	}
	pub fn run(self) -> Result<Report> {
		crate::i18n::with_language(self.config.language, || self.run_localized())
	}
	fn run_localized(self) -> Result<Report> {
		self.config.validate()?;
		ensure(
			!self.config.start || self.config.health.is_some() || self.health.is_some(),
			tr!("--start için --health-tcp veya özel Rust sağlık denetimi gerekli"),
		)?;
		let mut engine = Engine::new(self.config, self.executor, self.health)?;
		let result = engine.perform();
		engine.finish(result)?;
		Ok(Report {
			job: engine.job,
			phase: engine.journal.phase,
			state_dir: engine.journal.dir,
			log_file: engine.log_file,
			first_ready_epoch: engine.first_ready,
			downtime_seconds: engine
				.first_ready
				.map(|n| n.saturating_sub(engine.downtime_start)),
		})
	}
}
struct Target {
	volume: String,
	path: PathBuf,
}
struct Nbd {
	pid: u32,
	socket: PathBuf,
	stopped: bool,
}
struct AppliedSan {
	fingerprint: String,
	parent: Option<String>,
}
struct Engine<E: CommandExecutor> {
	cfg: Config,
	journal: Journal<E>,
	job: String,
	run: PathBuf,
	log_file: PathBuf,
	mount: PathBuf,
	ssh: Vec<String>,
	ssh_connected: bool,
	vmx: String,
	initial: Option<Manifest>,
	current: Option<Manifest>,
	sizes: Vec<u64>,
	targets: Vec<Target>,
	overlays: Vec<Target>,
	allocated_volumes: BTreeSet<String>,
	applied: Vec<String>,
	san: Option<San>,
	san_applied: Vec<AppliedSan>,
	nbds: Vec<Nbd>,
	nbd_start_pending: Option<PathBuf>,
	created: bool,
	create_attempted: bool,
	target_destroyed: bool,
	transfer_verified: bool,
	cleanup_errors: Vec<String>,
	mount_attempted: bool,
	mount_established: bool,
	shutdown_attempted: bool,
	start_attempted: bool,
	snapshots: Vec<(String, Option<u32>)>,
	snapshots_cleaned: bool,
	/// Son karşılaştırmada onarılan bayt; karşılaştırma yapılmadıysa `None`.
	final_repaired: Option<u64>,
	source_lock: String,
	source_lock_held: bool,
	source_lock_release_attempted: bool,
	downtime_start: u64,
	first_ready: Option<u64>,
	local_lock: Option<File>,
	health: Option<(Duration, HealthCallback)>,
}
impl<E: CommandExecutor> Engine<E> {
	fn new(cfg: Config, executor: E, health: Option<(Duration, HealthCallback)>) -> Result<Self> {
		let nanos = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or_default()
			.as_nanos();
		let base = crate::presentation::job_name(
			(nanos / 1_000_000_000) as u64,
			nanos,
			cfg.esxi_vmid,
			cfg.vmid,
			std::process::id(),
		);
		process::private_dir(&cfg.log_root)?;
		process::private_dir(&cfg.state_root)?;
		process::private_dir(&cfg.run_root)?;
		let (job, dir) = process::allocate_job_dir(&cfg.state_root, &cfg.log_root, &base)?;
		// Unix socket yolu 108 bayttan kısa kalır; kalıcı iş adı bundan bağımsızdır.
		let run = cfg
			.run_root
			.join(format!("{}-{:x}", std::process::id(), nanos & 0xffffffffff));
		process::private_dir(&run)?;
		ensure(
			run.as_os_str().len() < 72,
			tr!("--run-root Unix soketleri için fazla uzun"),
		)?;
		let mount = run.join("esxi");
		let log_file = cfg.log_root.join(format!("{job}.jsonl"));
		let mut journal = Journal::new(executor, dir, &log_file, cfg.command_timeout)?;
		journal.console.verbose = cfg.verbose;
		journal
			.console
			.location(process::epoch(), &journal.dir, &log_file);
		let mut e = Self {
			cfg,
			journal,
			job,
			run,
			log_file,
			mount,
			ssh: Vec::new(),
			ssh_connected: false,
			vmx: String::new(),
			initial: None,
			current: None,
			sizes: Vec::new(),
			targets: Vec::new(),
			overlays: Vec::new(),
			allocated_volumes: BTreeSet::new(),
			applied: Vec::new(),
			san: None,
			san_applied: Vec::new(),
			nbds: Vec::new(),
			nbd_start_pending: None,
			created: false,
			create_attempted: false,
			target_destroyed: false,
			transfer_verified: false,
			cleanup_errors: Vec::new(),
			mount_attempted: false,
			mount_established: false,
			shutdown_attempted: false,
			start_attempted: false,
			snapshots: Vec::new(),
			snapshots_cleaned: false,
			final_repaired: None,
			source_lock: String::new(),
			source_lock_held: false,
			source_lock_release_attempted: false,
			downtime_start: 0,
			first_ready: None,
			local_lock: None,
			health,
		};
		e.save_state()?;
		Ok(e)
	}
	fn paths(&self) -> Vec<String> {
		self.current
			.as_ref()
			.map(|m| m.disks.iter().map(|d| d.remote.clone()).collect())
			.unwrap_or_default()
	}
	fn vmid(&self) -> String {
		self.cfg.vmid.to_string()
	}
	fn phase(&mut self, name: &str) -> Result<()> {
		self.journal.phase = name.into();
		self.save_state()?;
		self.journal.log("INFO", &tr!("Aşama: {name}", name = name))
	}
	fn save_state(&mut self) -> Result<()> {
		let state = json::object([
			("job", json::text(&self.job)),
			("method", json::text(self.cfg.method.name())),
			("source_backend", json::text(self.cfg.source_backend.name())),
			(
				"verification",
				json::text(self.cfg.transfer.verification.name()),
			),
			("language", json::text(self.cfg.language.code())),
			("phase", json::text(&self.journal.phase)),
			("esxi", json::text(&self.cfg.esxi)),
			("esxi_vmid", json::number(self.cfg.esxi_vmid as u64)),
			("vmid", json::number(self.cfg.vmid as u64)),
			("target_created", Value::Bool(self.created)),
			("target_destroyed", Value::Bool(self.target_destroyed)),
			("transfer_verified", Value::Bool(self.transfer_verified)),
			("snapshots_cleaned", Value::Bool(self.snapshots_cleaned)),
			("remove_snapshots", Value::Bool(self.cfg.remove_snapshots)),
			(
				"final_compare_repaired_bytes",
				self.final_repaired.map(json::number).unwrap_or(Value::Null),
			),
			(
				"cleanup_errors",
				Value::Array(self.cleanup_errors.iter().map(json::text).collect()),
			),
			(
				"target_create_attempted",
				Value::Bool(self.create_attempted),
			),
			("mount_attempted", Value::Bool(self.mount_attempted)),
			("mount_established", Value::Bool(self.mount_established)),
			(
				"source_shutdown_attempted",
				Value::Bool(self.shutdown_attempted),
			),
			("target_start_attempted", Value::Bool(self.start_attempted)),
			("source_lock", json::text(&self.source_lock)),
			("source_lock_held", Value::Bool(self.source_lock_held)),
			(
				"source_lock_release_attempted",
				Value::Bool(self.source_lock_release_attempted),
			),
			("mount", json::text(self.mount.to_string_lossy())),
			("run_dir", json::text(self.run.to_string_lossy())),
			("downtime_start_epoch", json::number(self.downtime_start)),
			(
				"first_ready_epoch",
				self.first_ready.map(json::number).unwrap_or(Value::Null),
			),
		]);
		process::atomic_write(&self.journal.dir.join("state.json"), state.encode())?;
		let yes_no = |value| if value { tr!("EVET") } else { tr!("HAYIR") };
		let mut note = tr!(
			"İş: {}\nYöntem: {}\nAşama: {}\nESXi: {} VMID {}\nPVE VMID: {}\n\nHedef oluşturma komutu denendi: {}\nHedef oluşturulduğu doğrulandı: {}\nHedef başlatma komutu denendi: {}\nKaynak kapama komutu denendi: {}\nSSHFS bağlama denendi: {}\nSSHFS bağlantısı doğrulandı: {}\nBu işin kaynak kilidi son doğrulanan durumda tutuluyor: {}\n",
			self.job,
			self.cfg.method.name(),
			self.journal.phase,
			self.cfg.esxi,
			self.cfg.esxi_vmid,
			self.cfg.vmid,
			yes_no(self.create_attempted),
			yes_no(self.created),
			yes_no(self.start_attempted),
			yes_no(self.shutdown_attempted),
			yes_no(self.mount_attempted),
			yes_no(self.mount_established),
			yes_no(self.source_lock_held)
		);
		if self.target_destroyed {
			note.push_str(&tr!("Bu işin oluşturduğu hedef VM silindi.\n"));
		} else if self.transfer_verified {
			note.push_str(&tr!(
				"Aktarım doğrulandı. Varsa temizlik hatalarını aşağıda inceleyin.\n"
			));
		} else if !self.create_attempted {
			note.push_str(&tr!("Bu iş hedef VM oluşturma aşamasına ulaşmadı.\n"));
		} else if !self.start_attempted {
			note.push_str(&tr!(
				"Bu iş hedefi başlatma aşamasına ulaşmadı. Hedefi aktarma doğrulanmadan başlatmayın.\n"
			));
		} else {
			note.push_str(&tr!("Hedef başlatılmaya çalışıldı; kaynakta olmayan yeni yazmalar bulunabilir. Aynı anda iki kopyayı açmayın.\n"));
		}
		if !self.shutdown_attempted {
			note.push_str(&tr!(
				"Bu iş kaynak VM'ye kapama komutu göndermedi; güncel güç durumu ayrıca sorgulanmalıdır.\n"
			));
		}
		if self.cfg.method == Method::LiveMirror
			&& self.start_attempted
			&& !self.target_destroyed
			&& !self.journal.dir.join("mirror-local.verified").is_file()
		{
			note.push_str(&tr!("Live Mirror henüz bağımsız hedefi doğrulamadı. {} altındaki NBD/SSHFS ve staging overlay hedef diskin parçası olabilir. Bağımlılıklar incelenmeden bu süreçleri veya sunucuyu yeniden başlatmayın.\n", self.run.display()));
		}
		if !self.source_lock.is_empty() {
			note.push_str(&tr!("Kaynak kilidi yolu: {}\n", self.source_lock));
			note.push_str(&tr!(
				"Kaynak kilidini bırakma komutu denendi: {}\n",
				yes_no(self.source_lock_release_attempted)
			));
		}
		if !self.snapshots.is_empty() && self.cfg.remove_snapshots {
			note.push_str(&tr!(
				"Bu işin snapshot temizliği doğrulandı: {}\n",
				yes_no(self.snapshots_cleaned)
			));
		} else if !self.snapshots.is_empty() {
			note.push_str(&tr!("Bu işin snapshotları ESXi'de bırakıldı (--remove-snapshots verilmedi). Adları ve kimlikleri resources.jsonl içindeki snapshot kayıtlarındadır. Aynı kaynak için yeni bir snapshot işi başlamadan önce ESXi üzerinde birleştirilmelidir.\n"));
		}
		for error in &self.cleanup_errors {
			note.push_str(&tr!("Temizlik hatası: {error}\n", error = error));
		}
		if self.cfg.source_backend == SourceBackend::San {
			note.push_str(&tr!("SAN kaynak aygıtlarının ilk erişim durumu resources.jsonl içindeki san-ro-initial kayıtlarında, doğrulanan geri yüklemeler san-ro-restored kayıtlarındadır.\n"));
		}
		note.push_str(&tr!("\nKomutların tam çıktısı commands/ altında, kaynak envanteri resources.jsonl içindedir.\nKomut zaman aşımında veya süreç kesildiğinde bağlı işlemler sürebilir. Kalan kaynaklarda işlem yapmadan önce ESXi/PVE görevlerini ve VM durumunu denetleyin.\nYeni çalıştırma kaldığı yerden sürdürmez (resume yok); tamamlanma: phase=completed.\n"));
		process::atomic_write(&self.journal.dir.join("RECOVERY.txt"), note)?;
		Ok(())
	}
	fn confirm(&mut self, message: &str) -> Result<()> {
		if self.cfg.yes {
			return self
				.journal
				.log("INFO", &tr!("--yes: {message}", message = message));
		}
		ensure(
			io::stdin().is_terminal(),
			tr!("Onay için terminal gerekli; otomasyonda --yes seçin"),
		)?;
		prompt_confirmation(message, io::stdin().lock(), io::stderr())
	}
	fn preflight(&mut self) -> Result<()> {
		let status = fs::read_to_string("/proc/self/status")?;
		let euid = status
			.lines()
			.find(|l| l.starts_with("Uid:"))
			.and_then(|l| l.split_whitespace().nth(2))
			.unwrap_or("");
		ensure(
			euid == "0",
			tr!("Hedef PVE düğümünde root olarak çalıştırın"),
		)?;
		let mut tools = vec!["ssh", "qemu-img", "qemu-nbd", "qm", "pvesm", "kill"];
		if self.cfg.execute {
			tools.push("pvenode");
		}
		if self.cfg.source_backend == SourceBackend::Sshfs {
			tools.extend(["sshfs", "fusermount3", "findmnt"]);
		} else {
			tools.extend(["blockdev", "findmnt"]);
		}
		tools.sort_unstable();
		let missing: Vec<_> = tools
			.into_iter()
			.filter(|t| !process::find_program(t))
			.collect();
		ensure(
			missing.is_empty(),
			tr!("Eksik araçlar: {}. Paket kurulmadı.", missing.join(", ")),
		)?;
		ensure(
			self.cfg.known_hosts.is_file(),
			tr!("Doğrulanmış known_hosts okunamıyor"),
		)?;
		if let Some(key) = &self.cfg.ssh_key {
			ensure(key.is_file(), tr!("SSH anahtarı bulunamadı"))?;
		}
		ensure(
			Path::new("/sys/class/net")
				.join(&self.cfg.bridge)
				.join("bridge")
				.is_dir(),
			tr!("PVE Linux köprüsü bulunamadı"),
		)?;
		let file = OpenOptions::new()
			.create(true)
			.truncate(false)
			.read(true)
			.write(true)
			.mode(0o600)
			.open(
				self.cfg
					.run_root
					.join(format!("vmid-{}.lock", self.cfg.vmid)),
			)?;
		file.try_lock()
			.map_err(|_| Error(tr!("Hedef VMID başka aktarım tarafından kilitli")))?;
		self.local_lock = Some(file);
		// qm list başarısızsa mevcut VM yok varsayımı yapılmaz.
		let exists = self.target_exists()?;
		ensure(!exists, tr!("Hedef VMID zaten var; üzerine yazılmadı"))
	}
	fn connect(&mut self) -> Result<()> {
		let socket = self.run.join("ssh");
		self.ssh = vec![
			"-p".into(),
			self.cfg.ssh_port.to_string(),
			"-o".into(),
			"StrictHostKeyChecking=yes".into(),
			"-o".into(),
			format!(
				"UserKnownHostsFile={}",
				crate::transport::ssh_config_path(&self.cfg.known_hosts.to_string_lossy())?
			),
			"-o".into(),
			"ConnectTimeout=15".into(),
			"-o".into(),
			"ServerAliveInterval=15".into(),
			"-o".into(),
			"ServerAliveCountMax=3".into(),
			"-o".into(),
			format!(
				"ControlPath={}",
				crate::transport::ssh_config_path(&socket.to_string_lossy())?
			),
			"-o".into(),
			"ControlMaster=no".into(),
		];
		if let Some(key) = &self.cfg.ssh_key {
			self.ssh.extend([
				"-i".into(),
				key.to_string_lossy().into_owned(),
				"-o".into(),
				"IdentitiesOnly=yes".into(),
			]);
		}
		let mut key = self.ssh.clone();
		key.extend([
			"-o".into(),
			"BatchMode=yes".into(),
			"-o".into(),
			"ControlMaster=yes".into(),
			"-o".into(),
			"ControlPersist=86400".into(),
			"-MNf".into(),
			self.destination(),
		]);
		if self.journal.attempt("ssh", key).is_err() {
			ensure(
				io::stdin().is_terminal(),
				tr!("Anahtarla SSH başarısız; parola için terminal gerekli"),
			)?;
			self.journal
				.log("INFO", &tr!("Parolayı OpenSSH soracak; parola kaydedilmez"))?;
			let mut args = self.ssh.clone();
			args.extend([
				"-o".into(),
				"BatchMode=no".into(),
				"-o".into(),
				"ControlMaster=yes".into(),
				"-o".into(),
				"ControlPersist=86400".into(),
				"-o".into(),
				"PreferredAuthentications=keyboard-interactive,password".into(),
				"-MNf".into(),
				self.destination(),
			]);
			let mut spec = CommandSpec::new("ssh", args, self.cfg.command_timeout);
			spec.interactive = true;
			self.journal.run_spec(spec)?;
		}
		self.ssh_connected = true;
		for tool in [
			"vim-cmd",
			"vmkfstools",
			"sha256sum",
			"dd",
			"stat",
			"esxcli",
			"readlink",
		] {
			self.remote(&["which", tool])?;
		}
		Ok(())
	}
	fn destination(&self) -> String {
		format!("{}@{}", self.cfg.ssh_user, self.cfg.esxi)
	}
	fn remote(&mut self, args: &[&str]) -> Result<String> {
		let command = args
			.iter()
			.map(|s| process::remote_quote(s))
			.collect::<Vec<_>>()
			.join(" ");
		self.remote_command(command)
	}
	fn remote_command(&mut self, command: String) -> Result<String> {
		let mut args = vec!["-n".into()];
		args.extend(self.ssh.clone());
		args.extend([
			"-o".into(),
			"BatchMode=yes".into(),
			self.destination(),
			command,
		]);
		self.journal.run("ssh", args)
	}
	fn source_state(&mut self) -> Result<bool> {
		let text = self.remote(&[
			"vim-cmd",
			"vmsvc/power.getstate",
			&self.cfg.esxi_vmid.to_string(),
		])?;
		let on = text.lines().any(|s| s.trim() == "Powered on");
		let off = text.lines().any(|s| s.trim() == "Powered off");
		ensure(on != off, tr!("Kaynak güç durumu belirsiz"))?;
		Ok(on)
	}
	fn require_source_off(&mut self) -> Result<()> {
		let on = self.source_state()?;
		ensure(
			!on,
			tr!("Kaynak açık; hedef başlatılamaz/aktarım bitirilemez"),
		)
	}
	fn refresh(&mut self, label: &str) -> Result<()> {
		let text = self.remote(&["cat", &self.vmx.clone()])?;
		process::write_private(&self.journal.dir.join(format!("{label}.vmx")), &text)?;
		let mut manifest = vmware::parse_vmx(&text, &self.vmx)?;
		if let Some(initial) = &self.initial {
			ensure(
				initial
					.disks
					.iter()
					.map(|d| &d.slot)
					.eq(manifest.disks.iter().map(|d| &d.slot))
					&& initial.cores == manifest.cores
					&& initial.memory == manifest.memory
					&& initial.firmware == manifest.firmware
					&& initial.secure_boot == manifest.secure_boot
					&& initial.controllers == manifest.controllers
					&& initial.nics == manifest.nics,
				tr!("Kaynak donanım aktarım sırasında değişti"),
			)?;
		}
		let mut seen = BTreeSet::new();
		for disk in &mut manifest.disks {
			let value = self.remote(&["readlink", "-f", &disk.remote])?;
			disk.remote = vmware::safe_remote(value.trim())?;
			ensure(
				seen.insert(disk.remote.clone()),
				tr!("Aynı kanonik disk birden fazla yuvaya bağlı"),
			)?;
		}
		self.current = Some(manifest);
		Ok(())
	}
	fn source_vmx(&mut self, record: &str) -> Result<String> {
		let text = self.remote(&[
			"vim-cmd",
			"vmsvc/get.config",
			&self.cfg.esxi_vmid.to_string(),
		])?;
		process::write_private(&self.journal.dir.join(record), &text)?;
		let path = vmware::config_path(&text)?;
		let path = self.remote(&["readlink", "-f", &path])?;
		vmware::safe_remote(path.trim())
	}
	fn snapshot_text(&mut self) -> Result<String> {
		let text = self.remote(&[
			"vim-cmd",
			"vmsvc/snapshot.get",
			&self.cfg.esxi_vmid.to_string(),
		])?;
		ensure(
			text.lines().any(|line| line.trim() == "Get Snapshot:"),
			tr!("Snapshot listesi geçersiz"),
		)?;
		Ok(text)
	}
	fn inspect(&mut self) -> Result<()> {
		self.vmx = self.source_vmx("source-config.txt")?;
		self.refresh("initial")?;
		self.initial = self.current.clone();
		for (i, path) in self.paths().iter().enumerate() {
			let text = self.remote(&["cat", path])?;
			process::write_private(
				&self.journal.dir.join(format!("initial-disk-{i}.vmdk")),
				&text,
			)?;
			let descriptor = vmware::parse_descriptor(&text)?;
			ensure(
				descriptor.parent.is_none() && descriptor.parent_cid.is_none_or(|c| c == u32::MAX),
				tr!("Başlangıçta snapshot zinciri var; ESXi üzerinde önce birleştirin"),
			)?;
			self.sizes.push(descriptor.size);
		}
		let snapshots = self.snapshot_text()?;
		ensure(
			vmware::snapshot_inventory(&snapshots)?.is_empty(),
			tr!("Başlangıçta snapshot var; yabancı snapshot korunur"),
		)?;
		let on = self.source_state()?;
		self.journal.log(
			"INFO",
			&tr!(
				"Kaynak={} VMID={} güç={} disk={}",
				self.cfg.esxi,
				self.cfg.esxi_vmid,
				if on { tr!("açık") } else { tr!("kapalı") },
				self.sizes.len()
			),
		)?;
		self.save_state()
	}
	fn configure(&mut self) -> Result<()> {
		let m = self
			.initial
			.as_ref()
			.ok_or_else(|| Error(tr!("Kaynak incelenmedi")))?
			.clone();
		if self.cfg.disk_bus == "auto" {
			match m.controllers.as_slice() {
				[s] if s == "pvscsi" => {
					self.cfg.disk_bus = "scsi".into();
					self.cfg.scsi_hw = Some("pvscsi".into());
				}
				[s] if s == "lsilogic" => {
					self.cfg.disk_bus = "scsi".into();
					self.cfg.scsi_hw = Some("lsi".into());
				}
				_ => {
					return Err(Error(tr!(
						"Denetleyici otomatik eşlenemedi; --disk-bus/--scsihw ile açık seçim gerekli"
					)));
				}
			}
		}
		ensure(
			self.cfg.disk_bus != "scsi" || self.cfg.scsi_hw.is_some(),
			tr!("SCSI için --scsihw gerekli"),
		)?;
		if self.cfg.bios == "auto" {
			self.cfg.bios = if m.firmware == "efi" {
				"ovmf"
			} else {
				"seabios"
			}
			.into();
		}
		ensure(
			!m.secure_boot || self.cfg.bios == "ovmf",
			tr!("Secure Boot etkin kaynak BIOS kipine düşürülemez"),
		)?;
		self.journal.log(
			"INFO",
			&tr!(
				"PLAN: VMID={} cpu={} bellek={} bios={} disk={}/{:?} köprü={}",
				self.cfg.vmid,
				m.cores,
				m.memory,
				self.cfg.bios,
				self.cfg.disk_bus,
				self.cfg.scsi_hw,
				self.cfg.bridge
			),
		)?;
		if !self.cfg.execute {
			return Ok(());
		}
		let mut args = vec![
			"create".into(),
			self.vmid(),
			"--description".into(),
			self.target_marker(),
			"--name".into(),
			self.cfg
				.name
				.clone()
				.unwrap_or_else(|| format!("esxi-{}", self.cfg.esxi_vmid)),
			"--cores".into(),
			m.cores.to_string(),
			"--memory".into(),
			m.memory.to_string(),
			"--cpu".into(),
			"host".into(),
			"--bios".into(),
			self.cfg.bios.clone(),
			"--agent".into(),
			"enabled=1".into(),
			"--onboot".into(),
			"0".into(),
			"--hotplug".into(),
			"0".into(),
			"--vga".into(),
			"std".into(),
		];
		if self.cfg.bios == "ovmf" {
			args.extend(["--machine".into(), "q35".into()]);
		}
		if let Some(scsi) = &self.cfg.scsi_hw {
			args.extend(["--scsihw".into(), scsi.clone()]);
		}
		if let Some(nic) = m.nics.first() {
			args.extend([
				"--net0".into(),
				format!("{}={},bridge={}", nic.model, nic.mac, self.cfg.bridge),
			]);
		}
		self.journal
			.resource("target-create-intent", &[&self.vmid()])?;
		self.create_attempted = true;
		self.save_state()?;
		self.journal.run("qm", args)?;
		self.created = true;
		self.save_state()?;
		self.journal
			.run("qm", ["set", &self.vmid(), "--lock", "migrate"])?;
		Ok(())
	}
	fn mount(&mut self) -> Result<()> {
		process::private_dir(&self.mount)?;
		let args = crate::transport::sshfs_args(&self.ssh, &self.destination(), &self.mount)?;
		self.mount_attempted = true;
		self.save_state()?;
		self.journal
			.resource("sshfs-intent", &[&self.mount.to_string_lossy()])?;
		self.journal.run("sshfs", args)?;
		self.mount_established = true;
		self.journal
			.resource("sshfs-mounted", &[&self.mount.to_string_lossy()])?;
		self.save_state()
	}
	fn unmount(&mut self) -> Result<()> {
		if self.mount_established {
			self.journal
				.run("fusermount3", ["-u", &self.mount.to_string_lossy()])?;
			self.mount_established = false;
			self.journal
				.resource("sshfs-unmounted", &[&self.mount.to_string_lossy()])?;
			self.save_state()?;
		}
		Ok(())
	}
	fn local(&self, remote: &str) -> Result<PathBuf> {
		vmware::local_path(&self.mount, remote)
	}
	fn validate(&self, path: &Path) -> Result<vmware::Descriptor> {
		vmware::validate_descriptor(path, &self.mount, 0)
	}
	fn san_csv(&mut self) -> Result<String> {
		self.remote(&[
			"esxcli",
			"--formatter=csv",
			"storage",
			"vmfs",
			"extent",
			"list",
		])
	}
	fn discover_san(&mut self) -> Result<()> {
		let csv = self.san_csv()?;
		self.san = Some(San::discover(
			&csv,
			&self.paths(),
			&self.cfg.san_luns,
			Path::new("/run/esxi2pve-san"),
		)?);
		self.check_san_storage()?;
		let san = self
			.san
			.as_mut()
			.ok_or_else(|| Error(tr!("SAN kaynağı hazırlanmadı")))?;
		san.protect(&mut self.journal)?;
		san.load()?;
		for (version, uuid, ordinal, wwid, partition, path) in san.inventory() {
			self.journal.resource(
				"san-extent",
				&[
					uuid,
					&version.to_string(),
					&ordinal.to_string(),
					wwid,
					&partition.to_string(),
					&path.to_string_lossy(),
				],
			)?;
			self.journal.log(
				"INFO",
				&tr!(
					"SAN VMFS{version} {uuid} extent {ordinal}: WWID {wwid}, bölüm {partition}, {} (salt okunur)",
					path.display(),
					version = version,
					uuid = uuid,
					ordinal = ordinal,
					wwid = wwid,
					partition = partition
				),
			)?;
		}
		self.check_san_images()
	}
	fn refresh_san(&mut self) -> Result<()> {
		if self.san.is_some() {
			let paths = self.paths();
			let csv = self.san_csv()?;
			if let Some(san) = &mut self.san {
				san.refresh(&csv, &paths, &self.cfg.san_luns)?;
			}
		}
		Ok(())
	}
	fn san_chain(&mut self, i: usize, source: &str, parent: Option<&str>) -> Result<san::Chain> {
		san::Chain::load(source, self.sizes[i], parent, |path, kind| {
			let reference = match kind {
				san::FileKind::Descriptor => self.remote(&["cat", path])?,
				san::FileKind::Extent => self.remote(&["stat", "-c", "%s", path])?,
			};
			let file = self
				.san
				.as_ref()
				.ok_or_else(|| Error(tr!("SAN kaynağı hazırlanmadı")))?
				.file(path)?;
			Ok((file, Some(reference)))
		})
	}
	/// Zinciri QEMU kullanmadan çözer ve özel NBD soketinde sunar. Çözülmüş
	/// harita kurtarma ve inceleme için iş dizinine yazılır.
	fn serve_san(
		&mut self,
		chain: san::Chain,
		label: &str,
		i: usize,
		source: &str,
	) -> Result<san::Served> {
		let socket = self.run.join(format!("san-{label}-{i}.sock"));
		let map = self
			.journal
			.dir
			.join(format!("{label}-native-map-{i}.json"));
		self.journal.resource(
			"san-nbd-intent",
			&[&socket.to_string_lossy(), &map.to_string_lossy()],
		)?;
		let served = chain.serve(self.sizes[i], &socket, source)?;
		if let Err(error) = process::write_private(&map, &served.map) {
			let _ = served.close();
			return Err(error);
		}
		Ok(served)
	}
	/// Her paralel okuyucu aynı yerel sunucuya ayrı bağlantı açar.
	fn san_sockets(&self, image: &san::Served) -> Vec<PathBuf> {
		vec![image.socket.clone(); self.cfg.transfer.source_readers]
	}
	fn close_san<T>(&mut self, image: san::Served, result: Result<T>) -> Result<T> {
		let close = image.close();
		if let Err(e) = &close {
			self.journal.log("ERROR", &e.to_string())?;
		}
		let value = result?;
		close?;
		Ok(value)
	}
	fn image_cmd(
		&mut self,
		args: impl IntoIterator<Item = impl Into<String>>,
		workdir: Option<&Path>,
	) -> Result<String> {
		self.journal.run_spec(
			CommandSpec::new("qemu-img", args, self.cfg.command_timeout).in_directory(workdir),
		)
	}
	/// Her zincirin bütün ayırma tablolarını yerel olarak çözer; okunamayan
	/// veya kapasitesi tutmayan zincir aktarımdan önce reddedilir.
	fn check_san_images(&mut self) -> Result<()> {
		for (i, path) in self.paths().iter().enumerate() {
			self.san_chain(i, path, None)?.disk(self.sizes[i])?;
		}
		Ok(())
	}
	/// İşlem sonunda zinciri ve ayırma tablolarını yeniden okur; dosya
	/// eşlemesi veya çözülmüş harita değiştiyse işlem başarısız sayılır.
	fn recheck_san_chain(
		&mut self,
		i: usize,
		source: &str,
		parent: Option<&str>,
		expected: &str,
		digest: &str,
	) -> Result<()> {
		if let Some(san) = &mut self.san {
			san.load()?;
		}
		let chain = self.san_chain(i, source, parent)?;
		ensure(
			chain.fingerprint == expected && chain.disk(self.sizes[i])?.digest() == digest,
			tr!("Aktarım sırasında SAN VMDK dosyası veya ayırma haritası değişti"),
		)
	}
	fn check_san_storage(&mut self) -> Result<()> {
		let store = self.cfg.storage.clone();
		let (kind, _) = self.storage(&store)?;
		let mut tools = Vec::new();
		if matches!(kind.as_str(), "lvm" | "lvmthin") {
			tools.push("pvs");
		}
		if matches!(
			kind.as_str(),
			"dir" | "nfs" | "cifs" | "cephfs" | "btrfs" | "glusterfs"
		) {
			tools.push("findmnt");
		}
		if kind == "zfspool" {
			tools.push("zpool");
		}
		for tool in tools {
			ensure(
				process::find_program(tool),
				tr!("Eksik araçlar: {}. Paket kurulmadı.", tool),
			)?;
		}
		let cfg = self.pve_storage_config(&store, &kind)?;
		match kind.as_str() {
			"lvm" | "lvmthin" => {
				let vg = cfg
					.get("vgname")
					.ok_or_else(|| Error(tr!("PVE hedef LVM birim grubu adı geçersiz")))?;
				ensure(
					!vg.is_empty()
						&& vg.len() <= 127 && vg
						.bytes()
						.all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b)),
					tr!("PVE hedef LVM birim grubu adı geçersiz"),
				)?;
				let pvs = self.journal.run(
					"pvs",
					[
						"--readonly",
						"--reportformat",
						"json",
						"--select",
						&format!("vg_name={vg}"),
						"-o",
						"pv_name,vg_name",
					],
				)?;
				let pvs = json::parse(&pvs)?;
				let mut found = false;
				for report in pvs.get("report")?.array()? {
					for pv in report.get("pv")?.array()? {
						let path = Path::new(pv.get("pv_name")?.string()?.trim());
						ensure(
							path.is_absolute() && pv.get("vg_name")?.string()?.trim() == vg,
							tr!("PVE hedef LVM fiziksel aygıtı belirlenemedi"),
						)?;
						self.check_san_target_path(path)?;
						found = true;
					}
				}
				ensure(found, tr!("PVE hedef LVM fiziksel aygıtı belirlenemedi"))
			}
			"zfspool" => {
				let dataset = cfg
					.get("pool")
					.ok_or_else(|| Error(tr!("PVE hedef ZFS havuzu geçersiz")))?;
				let pool = dataset.split('/').next().unwrap_or("");
				ensure(
					crate::config::identifier(pool),
					tr!("PVE hedef ZFS havuzu geçersiz"),
				)?;
				self.check_zpool_target(pool)
			}
			"dir" | "nfs" | "cifs" | "cephfs" | "btrfs" | "glusterfs" => {
				let path = cfg
					.get("path")
					.ok_or_else(|| Error(tr!("PVE hedef dosya sistemi aygıtı belirlenemedi")))?;
				ensure(
					Path::new(path).is_absolute(),
					tr!("PVE hedef dosya sistemi aygıtı belirlenemedi"),
				)?;
				let mount = self.journal.run(
					"findmnt",
					[
						"--evaluate",
						"--noheadings",
						"--output",
						"SOURCE,FSTYPE",
						"--target",
						path,
					],
				)?;
				let mut columns = mount.split_whitespace();
				let source = columns.next().unwrap_or("");
				let filesystem = columns.next().unwrap_or("");
				ensure(
					!source.is_empty() && !filesystem.is_empty() && columns.next().is_none(),
					tr!("PVE hedef dosya sistemi aygıtı belirlenemedi"),
				)?;
				match filesystem {
					"zfs" => {
						let pool = source.split('/').next().unwrap_or("");
						ensure(
							crate::config::identifier(pool),
							tr!("PVE hedef ZFS havuzu geçersiz"),
						)?;
						self.check_zpool_target(pool)
					}
					"btrfs" => self.check_btrfs_target(path),
					_ if source.starts_with("/dev/") => {
						self.check_san_target_path(Path::new(source))
					}
					_ => Err(Error(tr!(
						"SAN hedef depolama fiziksel aygıtı doğrulanamadı: {} ({})",
						kind,
						filesystem
					))),
				}
			}
			_ => Err(Error(tr!(
				"SAN hedef depolama türü güvenli biçimde doğrulanamıyor: {}",
				kind
			))),
		}
	}
	fn pve_storage_config(
		&self,
		storage: &str,
		expected_kind: &str,
	) -> Result<BTreeMap<String, String>> {
		let config = fs::read_to_string("/etc/pve/storage.cfg")?;
		let storage_kinds = [
			"btrfs",
			"cephfs",
			"cifs",
			"dir",
			"esxi",
			"glusterfs",
			"iscsi",
			"iscsidirect",
			"lvm",
			"lvmthin",
			"nfs",
			"pbs",
			"rbd",
			"zfspool",
		];
		let mut active = false;
		let mut found = 0;
		let mut kind = "";
		let mut fields = BTreeMap::new();
		for line in config.lines() {
			let line = line.trim();
			if line.is_empty() || line.starts_with('#') {
				continue;
			}
			if let Some((candidate, name)) = line.split_once(": ")
				&& storage_kinds.contains(&candidate)
			{
				active = name == storage;
				if active {
					found += 1;
					kind = candidate;
				}
				continue;
			}
			if active {
				let mut parts = line.splitn(2, char::is_whitespace);
				let key = parts.next().unwrap_or("");
				let value = parts.next().unwrap_or("").trim();
				ensure(
					!key.is_empty()
						&& !value.is_empty()
						&& fields.insert(key.into(), value.into()).is_none(),
					tr!(
						"PVE hedef depolama yapılandırması doğrulanamadı: {}",
						storage
					),
				)?;
			}
		}
		ensure(
			found == 1 && kind == expected_kind,
			tr!(
				"PVE hedef depolama yapılandırması doğrulanamadı: {}",
				storage
			),
		)?;
		Ok(fields)
	}
	fn check_san_target_path(&self, path: &Path) -> Result<()> {
		self.san
			.as_ref()
			.ok_or_else(|| Error(tr!("SAN kaynağı hazırlanmadı")))?
			.check_target(path)
	}
	fn check_zpool_target(&mut self, pool: &str) -> Result<()> {
		ensure(
			process::find_program("zpool"),
			tr!("Eksik araçlar: {}. Paket kurulmadı.", "zpool"),
		)?;
		let report = self.journal.run("zpool", ["status", "-P", "-L", pool])?;
		let mut in_config = false;
		let mut paths = BTreeSet::new();
		for line in report.lines() {
			if line.trim() == "config:" {
				in_config = true;
				continue;
			}
			if !in_config {
				continue;
			}
			let line = line.trim();
			if line.is_empty() && !paths.is_empty() {
				break;
			}
			let fields: Vec<_> = line.split_whitespace().collect();
			let Some(name) = fields.first().copied() else {
				continue;
			};
			if name.starts_with('/') {
				paths.insert(PathBuf::from(name));
			} else if fields.get(1).is_some_and(|state| {
				matches!(
					*state,
					"ONLINE" | "DEGRADED" | "FAULTED" | "OFFLINE" | "UNAVAIL" | "REMOVED"
				)
			}) && name != pool
				&& !matches!(name, "logs" | "cache" | "spares" | "special" | "dedup")
				&& ![
					"mirror-",
					"raidz",
					"draid",
					"spare-",
					"replacing-",
					"indirect-",
				]
				.iter()
				.any(|prefix| name.starts_with(prefix))
			{
				return Err(Error(tr!("PVE hedef ZFS aygıtı belirlenemedi")));
			}
		}
		ensure(!paths.is_empty(), tr!("PVE hedef ZFS aygıtı belirlenemedi"))?;
		for path in paths {
			self.check_san_target_path(&path)?;
		}
		Ok(())
	}
	fn check_btrfs_target(&mut self, path: &str) -> Result<()> {
		ensure(
			process::find_program("btrfs"),
			tr!("Eksik araçlar: {}. Paket kurulmadı.", "btrfs"),
		)?;
		let report = self
			.journal
			.run("btrfs", ["filesystem", "show", "--raw", path])?;
		let devices: Vec<_> = report
			.lines()
			.filter_map(|line| {
				line.split_once(" path ")
					.map(|(_, path)| PathBuf::from(path.trim()))
			})
			.collect();
		let total = report.lines().find_map(|line| {
			let fields: Vec<_> = line.split_whitespace().collect();
			(fields.len() >= 3 && fields[0] == "Total" && fields[1] == "devices")
				.then(|| fields[2].parse::<usize>().ok())
				.flatten()
		});
		ensure(
			total.is_some_and(|count| count > 0 && count == devices.len())
				&& devices.iter().all(|path| path.is_absolute()),
			tr!("PVE hedef Btrfs aygıtları belirlenemedi"),
		)?;
		for path in devices {
			self.check_san_target_path(&path)?;
		}
		Ok(())
	}
	fn source_space(&mut self, path: &str, required: u64) -> Result<()> {
		let text = self.remote(&["esxcli", "--formatter=csv", "storage", "filesystem", "list"])?;
		let free = vmware::source_free(&text, path)?;
		ensure(
			free >= required.saturating_add(16 * 1024 * 1024 * 1024),
			tr!(
				"ESXi boş alanı={free}; klon={required} + 16GiB snapshot rezervi gerekli",
				free = free,
				required = required
			),
		)?;
		self.journal.log(
			"INFO",
			&tr!(
				"ESXi alan={free}; sonraki klon={required}; rezerv=16GiB",
				free = free,
				required = required
			),
		)
	}
	fn snapshot(&mut self, label: &str) -> Result<()> {
		let before = self.paths();
		for path in &before {
			self.source_space(path, 0)?;
		}
		let name = format!("esxi2pve-{}-{label}", self.job);
		self.journal.resource("snapshot-intent", &[&name])?;
		self.snapshots.push((name.clone(), None));
		self.remote(&[
			"vim-cmd",
			"vmsvc/snapshot.create",
			&self.cfg.esxi_vmid.to_string(),
			&name,
			&format!("esxi2pve {}", self.job),
			"0",
			"1",
		])?;
		let text = self.snapshot_text()?;
		let id = vmware::snapshot_id(&text, &name)?;
		if let Some((_, recorded)) = self.snapshots.last_mut() {
			*recorded = id.parse().ok();
		}
		self.journal.resource("snapshot", &[&id, &name])?;
		self.refresh(&format!("snapshot-{label}"))?;
		ensure(
			before.iter().zip(self.paths()).all(|(a, b)| a != &b),
			tr!("Snapshot bütün diskleri yeni descriptor'a geçirmedi"),
		)?;
		self.refresh_san()?;
		self.journal.log(
			"INFO",
			&tr!(
				"Snapshot doğrulandı: {name} id={id}; memory=0 quiesce=1",
				name = name,
				id = id
			),
		)
	}
	fn stop_source(&mut self) -> Result<()> {
		self.phase("source_shutdown")?;
		self.confirm(&tr!(
			"Kaynak düzenli kapatılıp son fark aktarılacak. Devam?"
		))?;
		self.downtime_start = process::epoch();
		self.save_state()?;
		if self.source_state()? {
			self.shutdown_attempted = true;
			self.save_state()?;
			self.remote(&[
				"vim-cmd",
				"vmsvc/power.shutdown",
				&self.cfg.esxi_vmid.to_string(),
			])?;
		}
		let now = Instant::now();
		while now.elapsed() < self.cfg.shutdown_timeout {
			if !self.source_state()? {
				self.refresh("stopped")?;
				self.refresh_san()?;
				return self
					.journal
					.log("INFO", &tr!("Kaynak kapalı; zorla kapatma/reset yapılmadı"));
			}
			thread::sleep(Duration::from_secs(3));
		}
		Err(Error(tr!(
			"Düzenli kapanış zaman aşımı; kaynak zorla kapatılmadı"
		)))
	}
	fn storage(&mut self, name: &str) -> Result<(String, u64)> {
		let text = self.journal.run("pvesm", ["status", "--storage", name])?;
		vmware::storage_status(&text, name)
	}
	fn allocate(&mut self, i: usize, overlay: bool) -> Result<Target> {
		let store = if overlay {
			self.cfg.staging_storage.clone().unwrap_or_default()
		} else {
			self.cfg.storage.clone()
		};
		let (kind, _) = self.storage(&store)?;
		let format = if overlay { "qcow2" } else { "raw" };
		let suffix = if matches!(
			kind.as_str(),
			"dir" | "nfs" | "cifs" | "cephfs" | "btrfs" | "glusterfs"
		) {
			format!(".{format}")
		} else {
			String::new()
		};
		let name = format!("vm-{}-disk-{i}{suffix}", self.cfg.vmid);
		self.journal.resource("volume-intent", &[&store, &name])?;
		let text = self.journal.run(
			"pvesm",
			[
				"alloc",
				&store,
				&self.vmid(),
				&name,
				&self.sizes[i].div_ceil(1024).to_string(),
				"--format",
				format,
			],
		)?;
		let volume = vmware::allocated_volume(&text, &store)?;
		self.allocated_volumes.insert(volume.clone());
		self.journal.resource("volume", &[&volume, format])?;
		let path = PathBuf::from(self.journal.run("pvesm", ["path", &volume])?.trim());
		ensure(
			path.is_absolute(),
			tr!("Hedef yerel mutlak yol değil; ham Ceph için krbd gerekli"),
		)?;
		if overlay {
			ensure(
				kind == "dir" && path.is_file(),
				tr!("Live Mirror staging yerel dir türünde olmalı"),
			)?;
			let fs = self.journal.run(
				"findmnt",
				["-n", "-o", "FSTYPE", "--target", &path.to_string_lossy()],
			)?;
			ensure(
				matches!(
					fs.trim(),
					"ext2" | "ext3" | "ext4" | "xfs" | "btrfs" | "zfs"
				),
				tr!("Staging gerçek yerel dosya sisteminde değil"),
			)?;
		} else {
			if let Some(san) = &self.san {
				san.check_target(&path)?;
			}
			disk::target_size(&path, self.sizes[i])?;
		}
		Ok(Target { volume, path })
	}
	fn prepare_raw(&mut self) -> Result<()> {
		for i in 0..self.sizes.len() {
			let t = self.allocate(i, false)?;
			crate::transfer::probe_target(&t.path, self.sizes[i], self.cfg.transfer.verification)?;
			self.targets.push(t);
		}
		Ok(())
	}
	fn clone_disk(&mut self, i: usize, source: &str, label: &str) -> Result<String> {
		self.source_space(source, self.sizes[i])?;
		let parent = source.rsplit_once('/').unwrap().0;
		let clone = format!("{parent}/.esxi2pve-{}-{label}-{i}.vmdk", self.job);
		self.journal.resource("clone-intent", &[&clone])?;
		self.remote(&["vmkfstools", "-i", source, &clone, "-d", "thin"])?;
		self.journal.resource("clone", &[&clone])?;
		if self.san.is_some() {
			return Ok(clone);
		}
		let path = self.local(&clone)?;
		let descriptor = self.validate(&path)?;
		ensure(
			descriptor.size == self.sizes[i],
			tr!("Klon kapasitesi değişti"),
		)?;
		let text = self.journal.run(
			"qemu-img",
			[
				"info",
				"--output=json",
				"-f",
				"vmdk",
				&path.to_string_lossy(),
			],
		)?;
		ensure(
			json::parse(&text)?.get("virtual-size")?.integer()? == self.sizes[i],
			tr!("QEMU klon kapasitesi uyuşmuyor"),
		)?;
		Ok(clone)
	}
	fn release_clone(&mut self, clone: &str) -> Result<()> {
		let expected = format!(".esxi2pve-{}-", self.job);
		ensure(
			clone
				.rsplit('/')
				.next()
				.is_some_and(|s| s.starts_with(&expected) && s.ends_with(".vmdk")),
			tr!("Klon bu işe ait değil"),
		)?;
		self.remote(&["vmkfstools", "-U", clone])?;
		self.journal.resource("clone-deleted", &[clone])
	}
	fn hash_target(&mut self, i: usize) -> Result<Vec<String>> {
		self.journal.log(
			"INFO",
			&tr!("Disk {i}: yerel SHA-256 taraması başladı", i = i),
		)?;
		let path = self.targets[i].path.clone();
		let size = self.sizes[i];
		let pending = self.journal.dir.join(format!("target-{i}.sha256.pending"));
		let mut stream = OpenOptions::new()
			.create(true)
			.truncate(true)
			.write(true)
			.mode(0o600)
			.open(&pending)?;
		let hashes = disk::checksums_with_progress(&path, size, BLOCK, |block, hash| {
			writeln!(stream, "{block} {hash}")?;
			stream.sync_data()?;
			self.journal.progress(
				block + 1,
				size.div_ceil(BLOCK),
				&tr!(
					"Disk {i}: SHA-256 blok {}/{}",
					block + 1,
					size.div_ceil(BLOCK),
					i = i
				),
			)
		})?;
		stream.sync_all()?;
		fs::rename(
			&pending,
			self.journal.dir.join(format!("target-{i}.sha256")),
		)?;
		File::open(&self.journal.dir)?.sync_all()?;
		self.journal.log(
			"INFO",
			&tr!("Disk {i}: {} SHA-256 blok hesaplandı", hashes.len(), i = i),
		)?;
		Ok(hashes)
	}
	fn full_copy(&mut self, i: usize, source: &str) -> Result<()> {
		if let Some(san) = &mut self.san {
			san.load()?;
			let chain = self.san_chain(i, source, None)?;
			let fingerprint = chain.fingerprint.clone();
			let image = self.serve_san(chain, "full", i, source)?;
			let digest = image.digest.clone();
			let result = self.copy_full_san(i, &image);
			self.close_san(image, result)?;
			self.recheck_san_chain(i, source, None, &fingerprint, &digest)?;
		} else {
			let local = self.local(source)?;
			let d = self.validate(&local)?;
			ensure(d.size == self.sizes[i], tr!("Kaynak kapasitesi değişti"))?;
			self.copy_full_image(i, &local.to_string_lossy(), None)?;
		}
		// Tam kopya `qemu-img compare` ile doğrulanır. Blok özetleri yalnız klon
		// fark motorunun karşılaştırma tabanıdır; QEMU fark motoru okumaz.
		if self.replays_clones() {
			self.hash_target(i)?;
		}
		self.journal
			.resource("full-copy-verified", &[&i.to_string(), source])
	}
	fn replays_clones(&self) -> bool {
		match self.cfg.method {
			Method::LiveClone => true,
			Method::SnapshotIterative => self.cfg.delta_engine == DeltaEngine::Clone,
			Method::Offline | Method::LiveMirror => false,
		}
	}
	/// SAN tam kopyası: bütün disk yerel sunucudan parça doğrulamalı aktarım
	/// hattıyla yazılır (SHA-256, fsync, geri okuma, kalıcı kayıt).
	fn copy_full_san(&mut self, i: usize, image: &san::Served) -> Result<()> {
		let ranges = [disk::Range {
			start: 0,
			length: self.sizes[i],
		}];
		let file = self.journal.dir.join(format!("full-ranges-{i}.json"));
		process::write_private(&file, disk::encode_ranges(&ranges))?;
		let sockets = self.san_sockets(image);
		self.copy_ranges(
			i,
			&sockets,
			&ranges,
			&file.with_extension("verified.jsonl"),
			true,
		)
	}
	fn copy_full_image(&mut self, i: usize, source: &str, workdir: Option<&Path>) -> Result<()> {
		let target = self.targets[i].path.clone();
		let plan = self
			.image_cmd(["map", "--output=json", "-f", "vmdk", source], workdir)
			.and_then(|text| progress::estimated_copy_bytes(&text, self.sizes[i]));
		let estimate = match plan {
			Ok(bytes) => Some(bytes),
			Err(error) => {
				self.journal.log(
					"WARN",
					&tr!(
						"Tam kopyanın bayt miktarı hesaplanamadı: {error}",
						error = error
					),
				)?;
				None
			}
		};
		let spec = CommandSpec::new(
			"qemu-img",
			[
				"convert",
				"-p",
				"-n",
				"-f",
				"vmdk",
				"-O",
				"raw",
				source,
				&target.to_string_lossy(),
			],
			self.cfg.command_timeout,
		)
		.in_directory(workdir);
		self.journal
			.run_copy(spec, CopyProgress::new(i, CopyTool::Convert(estimate)))?;
		File::options()
			.read(true)
			.write(true)
			.open(&target)?
			.sync_all()?;
		self.image_cmd(
			[
				"compare",
				"-p",
				"-f",
				"vmdk",
				"-F",
				"raw",
				source,
				&target.to_string_lossy(),
			],
			workdir,
		)?;
		Ok(())
	}
	fn start_nbd(&mut self, i: usize, source: &Path, label: &str) -> Result<usize> {
		self.start_nbd_in(i, &source.to_string_lossy(), label, None)
	}
	fn start_nbd_in(
		&mut self,
		i: usize,
		source: &str,
		label: &str,
		workdir: Option<&Path>,
	) -> Result<usize> {
		let socket = self
			.run
			.join(format!("{label}-{i}-{}.sock", self.nbds.len()));
		let pid_file = socket.with_extension("pid");
		self.journal.resource(
			"nbd-intent",
			&[&socket.to_string_lossy(), &pid_file.to_string_lossy()],
		)?;
		let spec = CommandSpec::new(
			"qemu-nbd",
			vec![
				"--fork".into(),
				"--persistent".into(),
				"--read-only".into(),
				"--format=vmdk".into(),
				format!("--socket={}", socket.display()),
				format!("--pid-file={}", pid_file.display()),
				source.into(),
			],
			self.cfg.command_timeout,
		)
		.in_directory(workdir);
		self.nbd_start_pending = Some(socket.clone());
		self.journal.run_spec(spec)?;
		self.register_nbd(socket)
	}
	/// Aynı donmuş, salt okunur zincir için bağımsız okuma yolları açar. QEMU
	/// vmdk sürücüsü bir süreç içinde okumaları sıralar; paralellik ayrı süreçlerle
	/// sağlanır. Bir başlatma hatasında açılmış olanlar kapatılır.
	fn start_nbd_pool(
		&mut self,
		i: usize,
		source: &str,
		label: &str,
		workdir: Option<&Path>,
	) -> Result<Vec<usize>> {
		let mut pool = Vec::with_capacity(self.cfg.transfer.source_readers);
		for _ in 0..self.cfg.transfer.source_readers {
			match self.start_nbd_in(i, source, label, workdir) {
				Ok(n) => pool.push(n),
				Err(error) => {
					let _ = self.stop_nbd_pool(&pool);
					return Err(error);
				}
			}
		}
		Ok(pool)
	}
	/// Her okuyucuyu kapatmayı dener; ilk hatayı döndürür, diğerlerini günlüğe yazar.
	fn stop_nbd_pool(&mut self, pool: &[usize]) -> Result<()> {
		let mut first = None;
		for &n in pool {
			if let Err(error) = self.stop_nbd(n) {
				self.journal.log("ERROR", &error.to_string())?;
				first.get_or_insert(error);
			}
		}
		first.map_or(Ok(()), Err)
	}
	fn register_nbd(&mut self, socket: PathBuf) -> Result<usize> {
		let pid = process::read_text(&socket.with_extension("pid"))?
			.trim()
			.parse::<u32>()
			.map_err(|_| Error(tr!("NBD PID geçersiz")))?;
		ensure(pid > 1, tr!("NBD PID geçersiz"))?;
		self.nbds.push(Nbd {
			pid,
			socket: socket.clone(),
			stopped: false,
		});
		self.nbd_start_pending = None;
		self.journal
			.resource("nbd", &[&pid.to_string(), &socket.to_string_lossy()])?;
		Ok(self.nbds.len() - 1)
	}
	fn stop_nbd(&mut self, index: usize) -> Result<()> {
		let n = &self.nbds[index];
		if n.stopped {
			return Ok(());
		}
		let proc = PathBuf::from(format!("/proc/{}/cmdline", n.pid));
		if proc.exists() {
			let args = fs::read(&proc)?;
			if !args.is_empty() {
				let args: Vec<_> = args
					.split(|b| *b == 0)
					.map(|b| String::from_utf8_lossy(b).into_owned())
					.collect();
				ensure(
					args.first()
						.is_some_and(|s| Path::new(s).file_name().is_some_and(|v| v == "qemu-nbd"))
						&& args
							.iter()
							.any(|s| s == &format!("--socket={}", n.socket.display())),
					tr!("PID beklenen qemu-nbd/socket değil; sonlandırılmadı"),
				)?;
				self.journal.run("kill", ["-TERM", &n.pid.to_string()])?;
				let now = Instant::now();
				loop {
					if !proc.exists() || fs::read(&proc)?.is_empty() {
						break;
					}
					ensure(
						now.elapsed() < Duration::from_secs(10),
						tr!("NBD kapanmadı"),
					)?;
					thread::sleep(Duration::from_millis(100));
				}
			}
		}
		self.nbds[index].stopped = true;
		Ok(())
	}
	fn apply_ranges(
		&mut self,
		i: usize,
		path: &Path,
		label: &str,
		ranges: &[disk::Range],
		verified: &Path,
	) -> Result<()> {
		let fingerprint = vmware::chain_fingerprint(path, &self.mount)?;
		let pool = self.start_nbd_pool(i, &path.to_string_lossy(), label, None)?;
		let sockets = self.pool_sockets(&pool);
		let result = self.copy_ranges(i, &sockets, ranges, verified, false);
		let stopped = self.stop_nbd_pool(&pool);
		result?;
		stopped?;
		ensure(
			fingerprint == vmware::chain_fingerprint(path, &self.mount)?,
			tr!("Aktarım sırasında kaynak descriptor zinciri değişti"),
		)
	}
	fn pool_sockets(&self, pool: &[usize]) -> Vec<PathBuf> {
		pool.iter().map(|&n| self.nbds[n].socket.clone()).collect()
	}
	fn copy_ranges(
		&mut self,
		i: usize,
		sockets: &[PathBuf],
		ranges: &[disk::Range],
		verified: &Path,
		full: bool,
	) -> Result<()> {
		let options = self.cfg.transfer.clone();
		if options.verification == crate::transfer::Verification::Buffered {
			self.journal.log(
				"WARN",
				&tr!(
					"Önbellekli geri okuma açıkça seçildi; doğrulama sayfa önbelleğinden karşılanabilir"
				),
			)?;
		}
		let target = self.targets[i].path.clone();
		let planned = ranges.iter().map(|range| range.length).sum::<u64>();
		let total = progress::format_bytes(planned as f64);
		let headline = if full {
			tr!(
				"Disk {i}: tam aktarım; toplam {total}; kaynak okuma yolu {readers}",
				i = i,
				readers = sockets.len(),
				total = total
			)
		} else {
			tr!(
				"Disk {i}: fark aktarımı; toplam {total}; kaynak okuma yolu {readers}",
				i = i,
				readers = sockets.len(),
				total = total
			)
		};
		self.journal.progress(0, planned, &headline)?;
		let mut last_retries = 0;
		let report = crate::transfer::copy_parallel(
			sockets,
			&target,
			ranges,
			self.sizes[i],
			verified,
			&options,
			|progress| {
				if progress.retries > last_retries {
					last_retries = progress.retries;
					self.journal.log(
						"WARN",
						&tr!(
							"Disk {i}: doğrulama tekrarı sayısı {count}",
							i = i,
							count = last_retries
						),
					)?;
				}
				let rate = progress.verified_bytes as f64
					/ 1048576.0 / progress.elapsed_seconds.max(0.001);
				self.journal.progress(
					progress.verified_bytes,
					progress.planned_bytes,
					&tr!(
						"Disk {i}: doğrulanarak aktarılan {done} / {total}; ortalama {rate:.2} MiB/sn; okuma derinliği {depth}",
						i = i,
						done = progress::format_bytes(progress.verified_bytes as f64),
						total = progress::format_bytes(progress.planned_bytes as f64),
						rate = rate,
						depth = progress.queue_depth
					),
				)
			},
		)?;
		self.journal.log("INFO", &tr!("Disk {i}: G/Ç tamamlandı; okuma={read:.2} sn özet={hash:.2} sn yazma={write:.2} sn fsync={sync:.2} sn doğrulama={verify:.2} sn tekrar={retries}",
			i = i, read = report.read_ms/1000.0, hash = report.hash_ms/1000.0,
			write = report.write_ms/1000.0, sync = report.fsync_ms/1000.0,
			verify = report.verify_ms/1000.0, retries = report.retries))?;
		self.journal.resource(
			"transfer-metrics",
			&[&verified.with_extension("metrics.jsonl").to_string_lossy()],
		)
	}
	fn replay_clone(&mut self, i: usize, clone: &str, label: &str) -> Result<u64> {
		let path = self.local(clone)?;
		let descriptor = self.validate(&path)?;
		ensure(
			descriptor.parent.is_none()
				&& descriptor.extents.len() == 1
				&& matches!(descriptor.extents[0].0.as_str(), "VMFS" | "FLAT"),
			tr!("Klon tek ham extent olmalı"),
		)?;
		let remote = format!(
			"{}/{}",
			clone.rsplit_once('/').unwrap().0,
			descriptor.extents[0].1
		);
		let size = self.remote(&["stat", "-c", "%s", &remote])?;
		ensure(
			size.trim().parse::<u64>().ok() == Some(self.sizes[i]),
			tr!("Ham klon boyutu uyuşmuyor"),
		)?;
		let mut hashes = Vec::new();
		for block in 0..self.sizes[i].div_ceil(BLOCK) {
			// Blok özetleri ESXi'nin yerleşik /bin/sh boru hattında hesaplanır.
			// pipefail ve byte sayısı denetimi eksik/başarısız dd çıktısını reddeder.
			let command = format!(
				"set -eu; set -o pipefail; dd if={} bs={BLOCK} skip={block} count=1 | sha256sum",
				process::remote_quote(&remote)
			);
			let text = self.remote_command(command)?;
			let hash = text.split_whitespace().next().unwrap_or("");
			ensure(
				hash.len() == 64
					&& hash
						.bytes()
						.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
				tr!("ESXi SHA-256 çıktısı geçersiz"),
			)?;
			hashes.push(hash.to_string());
		}
		disk::save_hashes(
			&self.journal.dir.join(format!("{label}-source-{i}.sha256")),
			&hashes,
		)?;
		let previous = disk::load_hashes(
			&self.journal.dir.join(format!("target-{i}.sha256")),
			self.sizes[i],
			BLOCK,
		)?;
		let ranges = disk::hash_diffs(&hashes, &previous, self.sizes[i], BLOCK)?;
		let bytes = ranges.iter().map(|r| r.length).sum();
		let ranges_file = self.journal.dir.join(format!("{label}-ranges-{i}.json"));
		process::write_private(&ranges_file, disk::encode_ranges(&ranges))?;
		if !ranges.is_empty() {
			self.apply_ranges(
				i,
				&path,
				label,
				&ranges,
				&ranges_file.with_extension("verified.jsonl"),
			)?;
		}
		let actual = self.hash_target(i)?;
		ensure(
			hashes == actual,
			tr!("Son klon ile hedef SHA-256 blokları eşit değil"),
		)?;
		self.journal
			.resource("clone-replay-verified", &[&i.to_string(), clone])?;
		Ok(bytes)
	}
	fn delta_ranges(
		&mut self,
		i: usize,
		source: &str,
		label: &str,
		workdir: Option<&Path>,
	) -> Result<(Vec<disk::Range>, PathBuf, u64)> {
		let map = self.image_cmd(["map", "--output=json", "-f", "vmdk", source], workdir)?;
		process::write_private(
			&self.journal.dir.join(format!("{label}-map-{i}.json")),
			&map,
		)?;
		let ranges = disk::map_ranges(&map, self.sizes[i])?;
		let (file, bytes) = self.record_ranges(i, label, &ranges)?;
		Ok((ranges, file, bytes))
	}
	/// Fark aralıklarını kaydeder; doğrulanmış parça kaydının yolunu döndürür.
	fn record_ranges(
		&mut self,
		i: usize,
		label: &str,
		ranges: &[disk::Range],
	) -> Result<(PathBuf, u64)> {
		let bytes: u64 = ranges.iter().map(|r| r.length).sum();
		let file = self.journal.dir.join(format!("{label}-ranges-{i}.json"));
		process::write_private(&file, disk::encode_ranges(ranges))?;
		self.journal.log(
			"INFO",
			&tr!(
				"Disk {i}: fark={bytes} bayt; mantıksal NBD okuması uygulanacak",
				i = i,
				bytes = bytes
			),
		)?;
		Ok((file.with_extension("verified.jsonl"), bytes))
	}
	fn replay_san(&mut self, i: usize, source: &str, label: &str) -> Result<u64> {
		let parent = self.applied[i].clone();
		let chain = self.san_chain(i, source, Some(&parent))?;
		ensure(
			self.san_applied.get(i).is_some_and(|applied| {
				chain.parent_fingerprint.as_deref() == Some(applied.fingerprint.as_str())
			}),
			tr!("Son uygulanan SAN VMDK zinciri veya ayırma haritası değişti"),
		)?;
		let fingerprint = chain.fingerprint.clone();
		let image = self.serve_san(chain, label, i, source)?;
		let digest = image.digest.clone();
		let result = (|| {
			let ranges = image.ranges.clone();
			let (file, bytes) = self.record_ranges(i, label, &ranges)?;
			if !ranges.is_empty() {
				let sockets = self.san_sockets(&image);
				self.copy_ranges(i, &sockets, &ranges, &file, false)?;
			}
			Ok(bytes)
		})();
		let bytes = self.close_san(image, result)?;
		self.recheck_san_chain(i, source, Some(&parent), &fingerprint, &digest)?;
		self.san_applied[i] = AppliedSan {
			fingerprint,
			parent: Some(parent),
		};
		Ok(bytes)
	}
	fn replay_delta(&mut self, i: usize, source: &str, label: &str) -> Result<u64> {
		let bytes = if self.san.is_some() {
			self.replay_san(i, source, label)?
		} else {
			let path = self.local(source)?;
			self.validate(&path)?;
			vmware::parent_link(&path, &self.local(&self.applied[i])?)?;
			let (ranges, file, bytes) =
				self.delta_ranges(i, &path.to_string_lossy(), label, None)?;
			if !ranges.is_empty() {
				self.apply_ranges(i, &path, label, &ranges, &file)?;
			}
			bytes
		};
		self.applied[i] = source.into();
		self.journal
			.resource("delta-verified", &[&i.to_string(), source])?;
		Ok(bytes)
	}
	fn replay(&mut self, i: usize, source: &str, label: &str) -> Result<u64> {
		if self.cfg.delta_engine == DeltaEngine::Qemu {
			self.replay_delta(i, source, label)
		} else {
			let clone = self.clone_disk(i, source, label)?;
			let bytes = self.replay_clone(i, &clone, label)?;
			self.release_clone(&clone)?;
			Ok(bytes)
		}
	}
	fn attach(&mut self, overlay: bool) -> Result<()> {
		for i in 0..self.sizes.len() {
			let vol = if overlay {
				&self.overlays[i].volume
			} else {
				&self.targets[i].volume
			};
			self.journal.run(
				"qm",
				[
					"set",
					&self.vmid(),
					"--skiplock",
					"1",
					&format!("--{}{i}", self.cfg.disk_bus),
					&format!("{vol},cache=none,aio=threads"),
				],
			)?;
		}
		self.journal.run(
			"qm",
			[
				"set",
				&self.vmid(),
				"--skiplock",
				"1",
				"--boot",
				&format!("order={}0", self.cfg.disk_bus),
			],
		)?;
		if self.cfg.bios == "ovmf" {
			self.journal.run(
				"qm",
				[
					"set",
					&self.vmid(),
					"--skiplock",
					"1",
					"--efidisk0",
					&format!(
						"{}:0,efitype=4m,pre-enrolled-keys={}",
						self.cfg.storage,
						u8::from(self.initial.as_ref().is_some_and(|m| m.secure_boot))
					),
				],
			)?;
		}
		Ok(())
	}
	fn start_target(&mut self) -> Result<()> {
		self.require_source_off()?;
		self.start_attempted = true;
		self.save_state()?;
		self.journal.run("qm", ["unlock", &self.vmid()])?;
		self.journal.run("qm", ["start", &self.vmid()])?;
		let state = self.journal.run("qm", ["status", &self.vmid()])?;
		ensure(
			state.trim() == "status: running",
			tr!("Hedef QEMU çalışmıyor"),
		)?;
		self.journal
			.log("INFO", &tr!("QEMU running; hizmet denetimi henüz geçmedi"))
	}
	fn health(&mut self) -> Result<()> {
		let timeout = if let Some((d, _)) = &self.health {
			*d
		} else {
			self.cfg
				.health
				.as_ref()
				.ok_or_else(|| Error(tr!("Sağlık denetimi yok")))?
				.timeout
		};
		let now = Instant::now();
		while now.elapsed() < timeout {
			let ready = if let Some((_, callback)) = &mut self.health {
				callback(self.cfg.vmid)?
			} else {
				let h = self.cfg.health.as_ref().unwrap();
				TcpStream::connect_timeout(
					&h.address,
					Duration::from_secs(3).min(timeout.saturating_sub(now.elapsed())),
				)
				.is_ok()
			};
			if ready {
				if self.first_ready.is_none() {
					self.first_ready = Some(process::epoch());
					self.save_state()?;
				}
				return self.journal.log(
					"INFO",
					&tr!(
						"Hizmet denetimi geçti; ilk hazır oluşa kadar kesinti={} sn",
						self.first_ready
							.unwrap()
							.saturating_sub(self.downtime_start)
					),
				);
			}
			thread::sleep(Duration::from_secs(2).min(timeout.saturating_sub(now.elapsed())));
		}
		Err(Error(tr!(
			"QEMU çalışıyor olabilir; hizmet hazır olma denetimi zaman aşımına uğradı"
		)))
	}
	fn finish_cold(&mut self) -> Result<()> {
		self.phase("target_configuration")?;
		self.require_source_off()?;
		self.attach(false)?;
		if self.cfg.start {
			self.start_target()?;
			self.phase("service_readiness")?;
			self.health()?;
		} else {
			self.journal.run("qm", ["unlock", &self.vmid()])?;
			self.journal.log(
				"INFO",
				&tr!("Hedef kapalı bırakıldı; hizmet kesintisi sona erdi sayılmadı"),
			)?;
		}
		Ok(())
	}
	fn offline(&mut self) -> Result<()> {
		self.prepare_raw()?;
		self.stop_source()?;
		self.phase("offline_copy")?;
		for (i, path) in self.paths().iter().enumerate() {
			self.full_copy(i, path)?;
		}
		self.finish_cold()
	}
	fn precopy(&mut self) -> Result<()> {
		ensure(
			self.source_state()?,
			tr!("Çevrimiçi ön kopya çalışan kaynak gerektirir; kapalı kaynak için offline seçin"),
		)?;
		let frozen = self.paths();
		self.applied = frozen.clone();
		self.snapshot("initial")?;
		self.phase("online_precopy")?;
		for (i, path) in frozen.iter().enumerate() {
			if self.san.is_some() {
				let chain = self.san_chain(i, path, None)?;
				self.san_applied.push(AppliedSan {
					fingerprint: chain.fingerprint,
					parent: None,
				});
			}
			let clone = self.clone_disk(i, path, "initial")?;
			self.full_copy(i, &clone)?;
			self.release_clone(&clone)?;
		}
		Ok(())
	}
	fn live_clone(&mut self) -> Result<()> {
		self.prepare_raw()?;
		self.precopy()?;
		self.stop_source()?;
		self.phase("live_clone_final_replay")?;
		for (i, path) in self.paths().iter().enumerate() {
			let clone = self.clone_disk(i, path, "final")?;
			self.replay_clone(i, &clone, "final")?;
			self.release_clone(&clone)?;
		}
		self.finish_cold()
	}
	fn snapshot_iterative(&mut self) -> Result<()> {
		self.prepare_raw()?;
		self.precopy()?;
		let mut converged = false;
		for iteration in 1..=self.cfg.iterations {
			let label = format!("iter{iteration}");
			self.phase(&format!("snapshot_{label}"))?;
			let frozen = self.paths();
			self.snapshot(&label)?;
			let mut bytes = 0u64;
			for (i, path) in frozen.iter().enumerate() {
				bytes = bytes
					.checked_add(self.replay(i, path, &label)?)
					.ok_or_else(|| Error(tr!("Tur byte sayısı taşması")))?;
			}
			self.journal.log(
				"INFO",
				&tr!(
					"Tur={iteration} değişen={bytes} bayt",
					iteration = iteration,
					bytes = bytes
				),
			)?;
			if bytes <= self.cfg.convergence_mib * 1048576 {
				converged = true;
				break;
			}
		}
		if !converged && self.cfg.iterations > 0 {
			self.journal.log(
				"WARN",
				&tr!("Tur sınırında yakınsama sağlanmadı; son farkın aktarımı uzun sürebilir"),
			)?;
		}
		if self.san.is_some() {
			self.refresh_san()?;
			for (i, path) in self.applied.clone().iter().enumerate() {
				let upstream = self.san_applied[i].parent.clone();
				ensure(
					self.san_chain(i, path, upstream.as_deref())?.fingerprint
						== self.san_applied[i].fingerprint,
					tr!("Son uygulanan SAN VMDK zinciri veya ayırma haritası değişti"),
				)?;
			}
		}
		self.stop_source()?;
		self.phase("snapshot_final_replay")?;
		for (i, path) in self.paths().iter().enumerate() {
			self.replay(i, path, "final")?;
		}
		if self.cfg.final_compare {
			self.final_compare()?;
		}
		self.finish_cold()
	}
	/// Kaynak kapalı ve hedef başlatılmamışken son donmuş zinciri hedefle
	/// karşılaştırır. Uyuşmayan bölgeler aktarım motoruyla (hash, fsync, geri
	/// okuma, kalıcı kayıt) yeniden yazılır ve ikinci kez karşılaştırılır.
	fn final_compare(&mut self) -> Result<()> {
		self.phase("final_compare")?;
		self.final_repaired = Some(0);
		for (i, path) in self.paths().iter().enumerate() {
			if self.san.is_some() {
				let upstream = self.san_applied[i].parent.clone();
				let chain = self.san_chain(i, path, upstream.as_deref())?;
				let fingerprint = chain.fingerprint.clone();
				ensure(
					fingerprint == self.san_applied[i].fingerprint,
					tr!("Son uygulanan SAN VMDK zinciri veya ayırma haritası değişti"),
				)?;
				let image = self.serve_san(chain, "compare", i, path)?;
				let digest = image.digest.clone();
				let sockets = self.san_sockets(&image);
				let result = self.compare_sockets(i, &sockets);
				self.close_san(image, result)?;
				self.recheck_san_chain(i, path, upstream.as_deref(), &fingerprint, &digest)?;
			} else {
				let local = self.local(path)?;
				self.validate(&local)?;
				let fingerprint = vmware::chain_fingerprint(&local, &self.mount)?;
				self.compare_disk(i, &local.to_string_lossy(), None)?;
				ensure(
					fingerprint == vmware::chain_fingerprint(&local, &self.mount)?,
					tr!("Aktarım sırasında kaynak descriptor zinciri değişti"),
				)?;
			}
		}
		self.save_state()
	}
	fn compare_disk(&mut self, i: usize, source: &str, workdir: Option<&Path>) -> Result<()> {
		let pool = self.start_nbd_pool(i, source, "compare", workdir)?;
		let sockets = self.pool_sockets(&pool);
		let result = self.compare_sockets(i, &sockets);
		let stopped = self.stop_nbd_pool(&pool);
		result?;
		stopped
	}
	fn compare_sockets(&mut self, i: usize, sockets: &[PathBuf]) -> Result<()> {
		let target = self.targets[i].path.clone();
		let size = self.sizes[i];
		let verification = self.cfg.transfer.verification;
		let whole = [disk::Range {
			start: 0,
			length: size,
		}];
		let mut observe = |report: &crate::transfer::CompareReport| {
			self.journal.progress(
				report.compared_bytes,
				report.planned_bytes,
				&tr!(
					"Disk {i}: son karşılaştırma {done} / {total}; uyuşmayan {bad}",
					i = i,
					done = progress::format_bytes(report.compared_bytes as f64),
					total = progress::format_bytes(report.planned_bytes as f64),
					bad = progress::format_bytes(report.mismatched_bytes as f64)
				),
			)
		};
		let (bad, report) = crate::transfer::compare_ranges(
			sockets,
			&target,
			&whole,
			size,
			verification,
			&mut observe,
		)?;
		let record = self.journal.dir.join(format!("final-compare-{i}.json"));
		process::write_private(&record, disk::encode_ranges(&bad))?;
		self.journal.resource(
			"final-compare",
			&[&i.to_string(), &record.to_string_lossy()],
		)?;
		if bad.is_empty() {
			return self.journal.log(
				"INFO",
				&tr!(
					"Disk {i}: son karşılaştırma eşit; {bytes} bayt, {seconds:.1} sn",
					i = i,
					bytes = report.compared_bytes,
					seconds = report.elapsed_seconds
				),
			);
		}
		let bytes: u64 = bad.iter().map(|r| r.length).sum();
		self.journal.log(
			"WARN",
			&tr!(
				"Disk {i}: son karşılaştırmada {count} bölge ({bytes} bayt) uyuşmadı; kayıt: {record}",
				i = i,
				count = bad.len(),
				bytes = bytes,
				record = record.display()
			),
		)?;
		let limit = repair_limit(size);
		ensure(
			bytes <= limit,
			tr!(
				"Disk {i}: uyuşmayan {bytes} bayt onarım sınırını ({limit} bayt) aşıyor; onarılmadı",
				i = i,
				bytes = bytes,
				limit = limit
			),
		)?;
		let verified = self
			.journal
			.dir
			.join(format!("final-repair-{i}.verified.jsonl"));
		self.copy_ranges(i, sockets, &bad, &verified, false)?;
		let (still, _) = crate::transfer::compare_ranges(
			sockets,
			&target,
			&bad,
			size,
			verification,
			|_: &crate::transfer::CompareReport| Ok(()),
		)?;
		ensure(
			still.is_empty(),
			tr!(
				"Disk {i}: onarılan bölgeler ikinci karşılaştırmada da uyuşmadı",
				i = i
			),
		)?;
		self.final_repaired = Some(self.final_repaired.unwrap_or(0) + bytes);
		self.save_state()?;
		self.journal.resource(
			"final-compare-repaired",
			&[&i.to_string(), &bytes.to_string()],
		)?;
		self.journal.log(
			"WARN",
			&tr!(
				"Disk {i}: {bytes} bayt onarıldı ve yeniden karşılaştırıldı; parça doğrulamasının kaçırdığı bir fark olduğu için kaynak ve depolama incelenmeli",
				i = i,
				bytes = bytes
			),
		)
	}
	fn qmp(&mut self, operation: impl FnOnce(&mut Qmp) -> Result<String>) -> Result<String> {
		let socket = PathBuf::from(format!("/run/qemu-server/{}.qmp", self.cfg.vmid));
		let mut q = Qmp::connect(&socket)?;
		let result = operation(&mut q);
		for row in &q.transcript {
			self.journal.resource("qmp", &[&row.encode()])?;
		}
		result
	}
	fn live_mirror(&mut self) -> Result<()> {
		let stage = self.cfg.staging_storage.clone().unwrap();
		let (kind, free) = self.storage(&stage)?;
		let required = self
			.sizes
			.iter()
			.try_fold(2 * 1024 * 1024 * 1024u64, |a, b| {
				a.checked_add(*b)
					.ok_or_else(|| Error(tr!("Staging kapasite taşması")))
			})?;
		ensure(
			kind == "dir" && free >= required,
			tr!("Staging yerel dir türünde olmalı; bütün sanal diskler +2GiB boş alan gerekli"),
		)?;
		for i in 0..self.sizes.len() {
			let target = self.allocate(i, true)?;
			self.overlays.push(target);
		}
		self.stop_source()?;
		self.phase("mirror_remote_boot")?;
		let mut rates = Vec::new();
		for (i, path) in self.paths().iter().enumerate() {
			let local = self.local(path)?;
			self.validate(&local)?;
			let n = self.start_nbd(i, &local, "source")?;
			let sample = disk::benchmark(
				&self.nbds[n].socket,
				self.cfg.max_read_latency_ms,
				self.cfg.min_read_mib,
				self.cfg.mirror_mib,
			)?;
			self.journal.log(
				"INFO",
				&tr!(
					"Disk {i} I/O: p95={:.2}ms ardışık={:.2}MiB/s aynalama={}MiB/s",
					sample.p95_ms,
					sample.sequential_mib,
					sample.mirror_mib,
					i = i
				),
			)?;
			rates.push(sample.mirror_mib);
			let overlay = self.overlays[i].path.to_string_lossy().into_owned();
			let backing = format!("nbd+unix:///?socket={}", self.nbds[n].socket.display());
			self.journal.run(
				"qemu-img",
				[
					"resize",
					"-f",
					"qcow2",
					&overlay,
					&self.sizes[i].to_string(),
				],
			)?;
			self.journal.run(
				"qemu-img",
				[
					"rebase", "-u", "-f", "qcow2", "-F", "raw", "-b", &backing, &overlay,
				],
			)?;
		}
		self.attach(true)?;
		self.start_target()?;
		self.phase("service_readiness")?;
		self.health()?;
		self.phase("mirror_storage_move")?;
		for (i, rate) in rates.iter().enumerate() {
			let overlay = self.overlays[i].path.to_string_lossy().into_owned();
			let device = self.qmp(|q| disk::active_device(&q.call("query-block")?, &overlay))?;
			// qm, QMP mirror/pivot ve kalıcı VM yapılandırmasını birlikte yönetir.
			let spec = CommandSpec::new(
				"qm",
				[
					"move-disk",
					&self.vmid(),
					&format!("{}{i}", self.cfg.disk_bus),
					&self.cfg.storage,
					"--format",
					"raw",
					"--delete",
					"0",
					"--bwlimit",
					&(rate * 1024).to_string(),
				],
				self.cfg.command_timeout,
			);
			self.journal
				.run_copy(spec, CopyProgress::new(i, CopyTool::Mirror(self.sizes[i])))?;
			let text = self
				.journal
				.run("qm", ["config", &self.vmid(), "--current", "1"])?;
			let volume = vmware::config_volume(&text, &format!("{}{i}", self.cfg.disk_bus))?;
			ensure(
				volume.starts_with(&format!("{}:", self.cfg.storage))
					&& volume != self.overlays[i].volume,
				tr!("Kalıcı hedef birim yanlış"),
			)?;
			self.allocated_volumes.insert(volume.clone());
			self.journal.resource("mirror-target", &[&volume])?;
			let path = self.journal.run("pvesm", ["path", &volume])?;
			let path = path.trim().to_string();
			self.qmp(|q| {
				let blocks = q.call("query-block")?;
				let jobs = q.call("query-block-jobs")?;
				disk::verify_active(&blocks, &jobs, &device, &path)?;
				Ok(path.clone())
			})?;
			self.targets.push(Target {
				volume,
				path: path.into(),
			});
		}
		self.phase("service_readiness")?;
		self.health()?;
		self.require_source_off()?;
		process::atomic_write(
			&self.journal.dir.join("mirror-local.verified"),
			"all local\n",
		)?;
		Ok(())
	}
	fn disconnect(&mut self) -> Result<()> {
		let mut args = self.ssh.clone();
		args.extend(["-O".into(), "exit".into(), self.destination()]);
		self.journal.run("ssh", args)?;
		self.ssh_connected = false;
		Ok(())
	}
	fn perform(&mut self) -> Result<()> {
		self.phase("preflight")?;
		self.preflight()?;
		self.phase("source_connection")?;
		self.connect()?;
		self.perform_connected()
	}
	fn perform_connected(&mut self) -> Result<()> {
		self.phase("source_inspection")?;
		self.inspect()?;
		if self.cfg.source_backend == SourceBackend::San {
			self.phase("source_san_discovery")?;
			self.discover_san()?;
		} else {
			self.phase("source_mount")?;
			self.mount()?;
		}
		if !self.cfg.execute {
			self.configure()?;
			self.unmount()?;
			self.disconnect()?;
			return Ok(());
		}
		self.confirm(&tr!(
			"{}: ESXi {}/{} → PVE {}. Başarısız aktarımda bu işin PVE hedefi silinir. Uygula?",
			self.cfg.method.name(),
			self.cfg.esxi,
			self.cfg.esxi_vmid,
			self.cfg.vmid
		))?;
		self.phase("source_lock")?;
		self.source_lock = format!("{}/.esxi2pve.lock", self.vmx.rsplit_once('/').unwrap().0);
		self.save_state()?;
		self.journal
			.resource("source-lock-intent", &[&self.source_lock.clone()])?;
		self.remote(&["mkdir", &self.source_lock.clone()])?;
		self.source_lock_held = true;
		self.save_state()?;
		self.journal
			.resource("source-lock-acquired", &[&self.source_lock])?;
		// Kilit alındıktan sonra kaynak yeniden okunur; keşif ile uygulama arasındaki değişiklikler reddedilir.
		let before = self.paths();
		self.refresh("locked")?;
		ensure(
			before == self.paths(),
			tr!("Kaynak disk yolları keşif sonrası değişti"),
		)?;
		if self.san.is_some() {
			self.refresh_san()?;
			self.check_san_storage()?;
			self.check_san_images()?;
		}
		self.phase("target_creation")?;
		self.configure()?;
		match self.cfg.method {
			Method::Offline => self.offline()?,
			Method::LiveClone => self.live_clone()?,
			Method::SnapshotIterative => self.snapshot_iterative()?,
			Method::LiveMirror => self.live_mirror()?,
		};
		self.require_source_off()
	}
}

/// Son karşılaştırmanın onarabileceği en fazla bayt: diskin %1'i, en az 64 MiB.
/// Daha büyük uyuşmazlık yaygın bir soruna işaret eder; onarmak yerine durulur.
fn repair_limit(size: u64) -> u64 {
	(size / 100).max(64 * 1024 * 1024)
}

fn prompt_confirmation(
	message: &str,
	mut input: impl BufRead,
	mut output: impl Write,
) -> Result<()> {
	const ATTEMPTS: usize = 3;
	let prompt = tr!("{message} [EVET yazın]: ", message = message);
	let expected = tr!("EVET");
	let mut answer = Vec::new();
	for remaining in (0..ATTEMPTS).rev() {
		output.write_all(prompt.as_bytes())?;
		output.flush()?;
		answer.clear();
		if input.read_until(b'\n', &mut answer)? == 0 {
			return Err(Error(tr!("Operatör iptal etti")));
		}
		if std::str::from_utf8(&answer).is_ok_and(|answer| answer.trim() == expected) {
			return Ok(());
		}
		if remaining > 0 {
			writeln!(
				output,
				"{}",
				tr!(
					"Onay sözcüğü eşleşmedi. Yeniden deneyin ({remaining} deneme hakkı).",
					remaining = remaining
				)
			)?;
		}
	}
	Err(Error(tr!(
		"{attempts} denemede onay alınamadı. İşlem iptal edildi.",
		attempts = ATTEMPTS
	)))
}

#[cfg(test)]
#[path = "migration_tests.rs"]
mod tests;
