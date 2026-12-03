# esxi2pve Bash tamamlayıcısı. Yükleme: source <(esxi2pve completion bash)

function _Esxi2pveComplete()
{
	local CUR="${COMP_WORDS[COMP_CWORD]}"
	local PREV=""
	local COMMAND=""
	local WORD=""
	local OPTION=""
	local USED=" "
	local CANDIDATES=""
	local VALUE_OPTIONS="--method --mode --esxi --source-backend --san-lun --esxi-vmid --vmid --storage --staging-storage --bridge --ssh-user --ssh-port --ssh-key --known-hosts --disk-bus --scsihw --bios --name --health-tcp --health-timeout --shutdown-timeout --command-timeout --io-max-depth --source-readers --io-memory-mib --verify-read --iterations --convergence-mib --mirror-mib --max-read-latency-ms --min-read-mib --delta-engine --log-root --state-root --run-root"
	local FLAG_OPTIONS="--yes --start --final-compare --remove-snapshots --verbose --json --help"
	local I=1

	if [[ "${COMP_CWORD}" -gt 0 ]]
	then
		PREV="${COMP_WORDS[COMP_CWORD-1]}"
	fi
	while [[ "${I}" -lt "${COMP_CWORD}" ]]
	do
		WORD="${COMP_WORDS[I]}"
		if [[ -z "${COMMAND}" && "${WORD}" != -* ]]
		then
			COMMAND="${WORD}"
		elif [[ "${WORD}" == --* ]]
		then
			USED+="${WORD} "
		fi
		I=$((I + 1))
	done

	if [[ -z "${COMMAND}" ]]
	then
		if [[ "${CUR}" == -* ]]
		then
			COMPREPLY=($(compgen -W "--help --version" -- "${CUR}"))
		else
			COMPREPLY=($(compgen -W "plan migrate status completion" -- "${CUR}"))
		fi
		return 0
	fi

	case "${COMMAND}" in
		completion)
			if [[ "${COMP_CWORD}" -eq 2 ]]
			then
				COMPREPLY=($(compgen -W "bash" -- "${CUR}"))
			fi
			return 0
			;;
		status)
			if [[ "${CUR}" == -* ]]
			then
				COMPREPLY=($(compgen -W "--json" -- "${CUR}"))
			else
				compopt -o filenames 2>/dev/null
				COMPREPLY=($(compgen -d -- "${CUR}"))
			fi
			return 0
			;;
		plan|migrate)
			;;
		*)
			return 0
			;;
	esac

	case "${PREV}" in
		--method|--mode)
			COMPREPLY=($(compgen -W "offline live-clone snapshot-iterative live-mirror snapshot-delta" -- "${CUR}"))
			return 0
			;;
		--source-backend)
			COMPREPLY=($(compgen -W "sshfs san" -- "${CUR}"))
			return 0
			;;
		--delta-engine)
			COMPREPLY=($(compgen -W "qemu clone" -- "${CUR}"))
			return 0
			;;
		--verify-read)
			COMPREPLY=($(compgen -W "direct buffered" -- "${CUR}"))
			return 0
			;;
		--disk-bus)
			COMPREPLY=($(compgen -W "auto scsi sata" -- "${CUR}"))
			return 0
			;;
		--scsihw)
			COMPREPLY=($(compgen -W "pvscsi lsi" -- "${CUR}"))
			return 0
			;;
		--bios)
			COMPREPLY=($(compgen -W "auto seabios ovmf" -- "${CUR}"))
			return 0
			;;
		--storage|--staging-storage)
			if command -v pvesm >/dev/null 2>&1
			then
				CANDIDATES="$(pvesm status --enabled 1 2>/dev/null | awk 'NR > 1 { print $1 }')"
			fi
			COMPREPLY=($(compgen -W "${CANDIDATES}" -- "${CUR}"))
			return 0
			;;
		--bridge)
			CANDIDATES="$(for WORD in /sys/class/net/*/bridge; do [[ -d "${WORD}" ]] && basename "$(dirname "${WORD}")"; done)"
			COMPREPLY=($(compgen -W "${CANDIDATES}" -- "${CUR}"))
			return 0
			;;
		--san-lun)
			CANDIDATES="$(cat /sys/block/dm-*/dm/uuid 2>/dev/null | sed -n 's/^mpath-//p')"
			COMPREPLY=($(compgen -W "${CANDIDATES}" -- "${CUR}"))
			return 0
			;;
		--ssh-key|--known-hosts)
			compopt -o filenames 2>/dev/null
			COMPREPLY=($(compgen -f -- "${CUR}"))
			return 0
			;;
		--log-root|--state-root|--run-root)
			compopt -o filenames 2>/dev/null
			COMPREPLY=($(compgen -d -- "${CUR}"))
			return 0
			;;
	esac
	for OPTION in ${VALUE_OPTIONS}
	do
		if [[ "${PREV}" == "${OPTION}" ]]
		then
			return 0
		fi
	done

	CANDIDATES=""
	for OPTION in ${VALUE_OPTIONS} ${FLAG_OPTIONS}
	do
		if [[ "${OPTION}" == "--san-lun" || "${USED}" != *" ${OPTION} "* ]]
		then
			CANDIDATES+="${OPTION} "
		fi
	done
	COMPREPLY=($(compgen -W "${CANDIDATES}" -- "${CUR}"))
	return 0
}

complete -F _Esxi2pveComplete esxi2pve
