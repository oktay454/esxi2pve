//! İnce CLI: aktarım işlemleri libesxi2pve kütüphanesindedir.
use libesxi2pve::tr;
use libesxi2pve::{
	Config, DeltaEngine, Error, HealthCheck, Method, Migration, Result, SourceBackend, json,
};
use std::{
	collections::BTreeSet,
	env,
	io::{self, IsTerminal},
	net::SocketAddr,
	path::PathBuf,
	process::ExitCode,
	time::Duration,
};
fn help() -> &'static str {
	match libesxi2pve::i18n::current_language() {
		libesxi2pve::i18n::Language::Turkish => include_str!("../locales/tr/help.txt"),
		libesxi2pve::i18n::Language::English => include_str!("../locales/en/help.txt"),
	}
}

const BASH_COMPLETION: &str = include_str!("completion.bash");

fn completion(args: &[String]) -> Result<&'static str> {
	match args {
		[_, shell] if shell == "bash" => Ok(BASH_COMPLETION),
		_ => Err(Error(tr!("completion için kabuk gerekli: bash"))),
	}
}

fn value(args: &[String], i: &mut usize) -> Result<String> {
	*i += 1;
	args.get(*i)
		.filter(|v| !v.starts_with("--"))
		.cloned()
		.ok_or_else(|| Error(tr!("{} değeri eksik", args[*i - 1])))
}
fn numeric<T: std::str::FromStr>(s: String, name: &str) -> Result<T> {
	s.parse()
		.map_err(|_| Error(tr!("{name} sayısal değeri geçersiz", name = name)))
}
fn parse(args: &[String]) -> Result<Config> {
	let mut cfg = Config {
		execute: args[0] == "migrate",
		..Config::default()
	};
	let mut method = false;
	let mut health_address = None;
	let mut health_timeout = 600u64;
	let mut i = 1;
	let mut seen = BTreeSet::new();
	while i < args.len() {
		let opt = &args[i];
		if opt != "--san-lun" && !seen.insert(opt.clone()) {
			return Err(Error(tr!("Yinelenen seçenek: {opt}", opt = opt)));
		}
		match opt.as_str() {
			"--yes" => cfg.yes = true,
			"--verbose" => cfg.verbose = true,
			"--start" => cfg.start = true,
			"--final-compare" => cfg.final_compare = true,
			"--remove-snapshots" => cfg.remove_snapshots = true,
			"--method" | "--mode" => {
				cfg.method = Method::parse(&value(args, &mut i)?)?;
				method = true;
			}
			"--esxi" => cfg.esxi = value(args, &mut i)?,
			"--source-backend" => cfg.source_backend = SourceBackend::parse(&value(args, &mut i)?)?,
			"--san-lun" => cfg.san_luns.push(value(args, &mut i)?),
			"--esxi-vmid" => cfg.esxi_vmid = numeric(value(args, &mut i)?, opt)?,
			"--vmid" => cfg.vmid = numeric(value(args, &mut i)?, opt)?,
			"--storage" => cfg.storage = value(args, &mut i)?,
			"--staging-storage" => cfg.staging_storage = Some(value(args, &mut i)?),
			"--bridge" => cfg.bridge = value(args, &mut i)?,
			"--ssh-user" => cfg.ssh_user = value(args, &mut i)?,
			"--ssh-port" => cfg.ssh_port = numeric(value(args, &mut i)?, opt)?,
			"--ssh-key" => cfg.ssh_key = Some(value(args, &mut i)?.into()),
			"--known-hosts" => cfg.known_hosts = value(args, &mut i)?.into(),
			"--disk-bus" => cfg.disk_bus = value(args, &mut i)?,
			"--scsihw" => cfg.scsi_hw = Some(value(args, &mut i)?),
			"--bios" => cfg.bios = value(args, &mut i)?,
			"--name" => cfg.name = Some(value(args, &mut i)?),
			"--health-tcp" => {
				health_address = Some(value(args, &mut i)?.parse::<SocketAddr>().map_err(|_| {
					Error(tr!("--health-tcp IP:PORT olmalı; DNS adı kabul edilmez"))
				})?)
			}
			"--health-timeout" => health_timeout = numeric(value(args, &mut i)?, opt)?,
			"--shutdown-timeout" => {
				cfg.shutdown_timeout = Duration::from_secs(numeric(value(args, &mut i)?, opt)?)
			}
			"--command-timeout" => {
				cfg.command_timeout = Duration::from_secs(numeric(value(args, &mut i)?, opt)?)
			}
			"--io-max-depth" => cfg.transfer.max_depth = numeric(value(args, &mut i)?, opt)?,
			"--source-readers" => cfg.transfer.source_readers = numeric(value(args, &mut i)?, opt)?,
			"--io-memory-mib" => {
				let mib: usize = numeric(value(args, &mut i)?, opt)?;
				cfg.transfer.memory_bytes = mib
					.checked_mul(1024 * 1024)
					.ok_or_else(|| Error(tr!("G/Ç bellek değeri taştı")))?;
			}
			"--verify-read" => {
				cfg.transfer.verification = match value(args, &mut i)?.as_str() {
					"direct" => libesxi2pve::transfer::Verification::Direct,
					"buffered" => libesxi2pve::transfer::Verification::Buffered,
					_ => return Err(Error(tr!("--verify-read direct|buffered olmalı"))),
				};
			}
			"--iterations" => cfg.iterations = numeric(value(args, &mut i)?, opt)?,
			"--convergence-mib" => cfg.convergence_mib = numeric(value(args, &mut i)?, opt)?,
			"--mirror-mib" => cfg.mirror_mib = numeric(value(args, &mut i)?, opt)?,
			"--max-read-latency-ms" => {
				cfg.max_read_latency_ms = numeric(value(args, &mut i)?, opt)?
			}
			"--min-read-mib" => cfg.min_read_mib = numeric(value(args, &mut i)?, opt)?,
			"--delta-engine" => {
				cfg.delta_engine = match value(args, &mut i)?.as_str() {
					"qemu" => DeltaEngine::Qemu,
					"clone" => DeltaEngine::Clone,
					_ => return Err(Error(tr!("--delta-engine qemu|clone olmalı"))),
				}
			}
			"--log-root" => cfg.log_root = value(args, &mut i)?.into(),
			"--state-root" => cfg.state_root = value(args, &mut i)?.into(),
			"--run-root" => cfg.run_root = value(args, &mut i)?.into(),
			_ => return Err(Error(tr!("Bilinmeyen seçenek: {opt}", opt = opt))),
		}
		i += 1;
	}
	if !method {
		return Err(Error(tr!("--method gerekli")));
	}
	if seen.contains("--mode") && seen.contains("--method") {
		return Err(Error(tr!("--mode ve --method birlikte kullanılamaz")));
	}
	if seen.contains("--health-timeout") && health_address.is_none() {
		return Err(Error(tr!("--health-timeout, --health-tcp gerektirir")));
	}
	cfg.health = health_address.map(|address| HealthCheck {
		address,
		timeout: Duration::from_secs(health_timeout),
	});
	cfg.validate()?;
	if cfg.start && cfg.health.is_none() {
		return Err(Error(tr!("--start, --health-tcp gerektirir")));
	}
	Ok(cfg)
}
fn main_result() -> Result<()> {
	let mut args: Vec<_> = env::args().skip(1).collect();
	if args.is_empty() || args.iter().any(|s| s == "--help" || s == "-h") {
		print!("{}", help());
		return Ok(());
	}
	if args == ["--version"] {
		println!("esxi2pve {}", env!("CARGO_PKG_VERSION"));
		return Ok(());
	}
	let json_count = args.iter().filter(|arg| arg.as_str() == "--json").count();
	if json_count > 1 {
		return Err(Error(tr!("Yinelenen seçenek: {opt}", opt = "--json")));
	}
	let json_output = json_count == 1 || !io::stdout().is_terminal();
	args.retain(|arg| arg != "--json");
	if args.is_empty() {
		return Err(Error(tr!("Komut: plan | migrate | status | completion")));
	}
	if args[0] == "completion" {
		print!("{}", completion(&args)?);
		return Ok(());
	}
	if args[0] == "status" {
		if args.len() != 2 {
			return Err(Error(tr!("status için bir iş dizini gerekli")));
		}
		let path = PathBuf::from(&args[1]).join("state.json");
		let data = std::fs::read_to_string(path)?;
		let state = json::parse(&data)?;
		print_result(&state, json_output);
		return Ok(());
	}
	if !matches!(args[0].as_str(), "plan" | "migrate") {
		return Err(Error(tr!("Komut: plan | migrate | status | completion")));
	}
	let report = Migration::new(parse(&args)?).run()?;
	let result = json::object([
		("job", json::text(report.job)),
		("phase", json::text(report.phase)),
		("state_dir", json::text(report.state_dir.to_string_lossy())),
		("log_file", json::text(report.log_file.to_string_lossy())),
		(
			"downtime_seconds",
			report
				.downtime_seconds
				.map(json::number)
				.unwrap_or(json::Value::Null),
		),
	]);
	print_result(&result, json_output);
	Ok(())
}
fn print_result(value: &json::Value, json_output: bool) {
	if json_output {
		println!("{}", value.encode());
	} else {
		println!("{}", libesxi2pve::presentation::status_summary(value));
	}
}
fn main() -> ExitCode {
	match main_result() {
		Ok(()) => ExitCode::SUCCESS,
		Err(e) => {
			eprintln!("{}", tr!("HATA: {e}", e = e));
			ExitCode::FAILURE
		}
	}
}
#[cfg(test)]
mod tests {
	use super::*;
	fn args(tail: &str) -> Vec<String> {
		format!("plan --method snapshot-delta --esxi 192.0.2.10 --esxi-vmid 4 --vmid 104 --storage local-lvm {tail}").split_whitespace().map(str::to_string).collect()
	}
	#[test]
	fn plan_default_no_mutation() {
		let c = parse(&args("--iterations 0")).unwrap();
		assert!(!c.execute);
		assert_eq!(c.iterations, 0);
		assert_eq!(c.method, Method::SnapshotIterative);
		assert_eq!(c.source_backend, SourceBackend::Sshfs);
	}
	#[test]
	fn san_wwids_repeat_in_snapshot_mode() {
		let wwid = "3600000000000000000000000000000a1";
		let other = "3600000000000000000000000000000a2";
		let cli = |tail: &str| args(&format!("--source-backend san --san-lun {wwid} {tail}"));
		let parsed = parse(&cli(&format!("--san-lun {other}"))).unwrap();
		assert_eq!(parsed.source_backend, SourceBackend::San);
		assert_eq!(parsed.san_luns, [wwid, other]);
		assert!(parse(&args(&format!("--san-lun {wwid}"))).is_err());
		assert!(parse(&args("--source-backend san")).is_err());
		assert!(parse(&cli(&format!("--san-lun {}", wwid.to_ascii_uppercase()))).is_err());
		assert!(parse(&cli("--san-lun İSTANBUL")).is_err());
		assert!(parse(&cli("--delta-engine clone")).is_err());
		let mut invalid = cli("");
		invalid[2] = "offline".into();
		assert!(parse(&invalid).is_err());
	}
	#[test]
	fn unknown_duplicate_missing() {
		for s in [
			"--magic",
			"--vmid 105",
			"--iterations",
			"--iterations -1",
			"--start",
			"--health-timeout 3",
		] {
			assert!(parse(&args(s)).is_err(), "{s}");
		}
	}

	#[test]
	fn transfer_limits_and_verification_are_validated() {
		let cfg = parse(&args(
			"--io-max-depth 8 --io-memory-mib 64 --verify-read buffered --source-readers 6",
		))
		.unwrap();
		assert_eq!(cfg.transfer.max_depth, 8);
		assert_eq!(cfg.transfer.source_readers, 6);
		assert!(!cfg.final_compare);
		assert!(parse(&args("--final-compare")).unwrap().final_compare);
		assert_eq!(parse(&args("")).unwrap().transfer.source_readers, 4);
		assert_eq!(cfg.transfer.memory_bytes, 64 * 1024 * 1024);
		assert_eq!(
			cfg.transfer.verification,
			libesxi2pve::transfer::Verification::Buffered
		);
		assert_eq!(
			parse(&args("")).unwrap().transfer.verification,
			libesxi2pve::transfer::Verification::Direct
		);
		for invalid in [
			"--io-max-depth 0",
			"--io-max-depth 65",
			"--source-readers 0",
			"--source-readers 17",
			"--io-memory-mib 15",
			"--io-memory-mib 1025",
			"--io-memory-mib 18446744073709551615",
			"--verify-read automatic",
		] {
			assert!(parse(&args(invalid)).is_err(), "{invalid}");
		}
	}
	#[test]
	fn snapshot_removal_is_opt_in() {
		assert!(!parse(&args("")).unwrap().remove_snapshots);
		assert!(parse(&args("--remove-snapshots")).unwrap().remove_snapshots);
		assert!(parse(&args("--remove-snapshots --remove-snapshots")).is_err());
	}
	#[test]
	fn bash_completion_lists_every_option_in_the_help() {
		let cli = |s: &str| s.split_whitespace().map(str::to_string).collect::<Vec<_>>();
		let script = completion(&cli("completion bash")).unwrap();
		assert!(script.contains("complete -F _Esxi2pveComplete esxi2pve"));
		for shell in ["", "zsh", "bash extra"] {
			assert!(completion(&cli(&format!("completion {shell}"))).is_err());
		}
		for help in [
			include_str!("../locales/tr/help.txt"),
			include_str!("../locales/en/help.txt"),
		] {
			for option in help
				.split_whitespace()
				.filter(|w| w.starts_with("--") && w.len() > 2)
				.map(|w| w.trim_end_matches([',', '.', ';', ')']))
				.filter(|w| !matches!(*w, "--version"))
			{
				assert!(
					script.contains(&format!(" {option} "))
						|| script.contains(&format!("{option}|"))
						|| script.contains(&format!("|{option})"))
						|| script.contains(&format!("\"{option} ")),
					"{option}"
				);
			}
		}
	}
	#[test]
	fn method_required() {
		assert!(parse(&["migrate".into()]).is_err());
	}
	#[test]
	fn live_mirror_gate() {
		let mut a = args("--start --health-tcp 192.0.2.30:443 --staging-storage local");
		a[2] = "live-mirror".into();
		assert!(parse(&a).is_ok());
	}
}

#[cfg(test)]
mod presentation_tests {
	use super::*;
	#[test]
	fn verbose_is_explicit_and_does_not_change_migration_options() {
		let args = [
			"plan",
			"--method",
			"offline",
			"--esxi",
			"192.0.2.10",
			"--esxi-vmid",
			"4",
			"--vmid",
			"104",
			"--storage",
			"local-lvm",
		];
		let plain: Vec<String> = args.iter().map(|s| s.to_string()).collect();
		let mut detailed = plain.clone();
		detailed.push("--verbose".into());
		let plain = parse(&plain).unwrap();
		let detailed = parse(&detailed).unwrap();
		assert!(!plain.verbose);
		assert!(detailed.verbose);
		assert_eq!(plain.method, detailed.method);
		assert_eq!(plain.vmid, detailed.vmid);
		assert_eq!(plain.execute, detailed.execute);
	}
}
