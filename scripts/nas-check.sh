#!/usr/bin/env bash
# Finds out whether a UGREEN NAS can serve disks over NVMe/TCP from a container.
# docs/nas-check.md explains what each mode changes and how to undo it.
set -euo pipefail
shopt -s nullglob
# Some root shells do not look for programs where Debian keeps modprobe and ip.
PATH="$PATH:/usr/sbin:/sbin"

# Everything that this script creates has one of these names. It changes nothing else.
readonly name_prefix="nqn.2026-12.de.huenix.ugreen-csi:nas-check"
readonly directory_name="ugreen-csi-nas-check"
readonly container_name="ugreen-csi-nas-check"
readonly table_name="ugreen_csi_nas_check"
# The container carries the directory of its test, so that cleanup finds the right volume.
readonly directory_label="de.huenix.ugreen-csi.nas-check.directory"
# The kernel names the NVMe target's ports by number. This one is the script's.
readonly target_port_number=44200

readonly tcp_port=4420
readonly target_configuration=/sys/kernel/config/nvmet
readonly table_check_seconds=5
# The VM test puts a recorded file here, because its NAS has no RAID.
readonly raid_status_file=${NAS_CHECK_RAID_STATUS_FILE:-/proc/mdstat}

# A public image with a shell, modprobe, mount and nft: flannel v0.28.11, a network add-on for Kubernetes.
# The script uses only these tools from it and never starts flannel. The digest names exactly one content.
readonly default_image="ghcr.io/flannel-io/flannel@sha256:b1a9ddf5f93425acff2ab79c01cc5660ef15bbb1bd4503d8c31522fc8ef16310"

# The file: the script fills one area with random data, and the second machine copies it to the start.
readonly file_mebibytes=1024
readonly prepared_area_start_mebibytes=512
readonly area_mebibytes=64

readonly mebibyte=$((1024 * 1024))
readonly gibibyte=$((1024 * mebibyte))

usage() {
  cat <<USAGE
usage: sudo bash nas-check.sh [MODE] [OPTIONS]

Modes:
  read-only      Check whether the NAS has what the driver needs. Changes nothing. This is the default.
  export         Export a throwaway file from a container to one other machine, wait, and remove everything.
                 Needs --yes and --client.
  after-reboot   After "export --keep" and a restart of the NAS: show what is left.
  cleanup        Remove everything that an earlier run left behind. Can be repeated.

Options:
  --yes              Yes, change this NAS as docs/nas-check.md describes.
  --client ADDRESS   IPv4 address of the only machine that may connect.
  --keep             Leave the export in place at the end, to see what a restart of the NAS does to it.
  --volume VOLUME    The NAS volume to use. Default: /volume1
  --image IMAGE      Another container image. It needs sh, modprobe, mount and nft.
USAGE
}

stop_with_usage_error() {
  echo "nas-check: $1" >&2
  exit 2
}

# ---- Results ----

passed=0
warnings=0
failures=0

report() {
  local level=$1 subject=$2 message=$3
  case $level in
    PASS) passed=$((passed + 1)) ;;
    WARN) warnings=$((warnings + 1)) ;;
    FAIL) failures=$((failures + 1)) ;;
  esac
  printf '%s  %s: %s\n' "$level" "$subject" "$message"
}

announce() {
  printf '\n== %s\n' "$1"
}

# ---- What the script notes about its own run ----

# Each note is written before the step that it announces, so that cleanup knows about unfinished steps too.
remember() {
  printf '%s %s\n' "$1" "$2" >>"$state_file"
  sync "$state_file"
}

recall() {
  local wanted_key=$1 key value found_value=""
  if [[ -f $state_file ]]; then
    while read -r key value; do
      if [[ $key == "$wanted_key" ]]; then
        found_value=$value
      fi
    done <"$state_file"
  fi
  printf '%s' "$found_value"
}

current_boot() {
  cat /proc/sys/kernel/random/boot_id
}

# ---- Looking at the NAS without changing it ----

# Asking a stopped Docker for its version could start it, so look for its process first.
docker_is_running() {
  local process_name_file process_name
  for process_name_file in /proc/[0-9]*/comm; do
    { read -r process_name <"$process_name_file"; } 2>/dev/null || continue
    if [[ $process_name == *dockerd* ]]; then
      return 0
    fi
  done
  return 1
}

# Prints "yes", "no", or "unknown" if Docker cannot answer.
find_container() {
  local names
  if ! docker_is_running || ! names=$(timeout 30 docker container ls --all --format '{{.Names}}' 2>/dev/null); then
    echo unknown
  elif grep --quiet --line-regexp --fixed-strings "$container_name" <<<"$names"; then
    echo yes
  else
    echo no
  fi
}

docker_runs_container() {
  docker_is_running && [[ $(docker container inspect --format '{{.State.Running}}' "$container_name" 2>/dev/null) == true ]]
}

# A part that is built into the kernel has no directory there, unless it has settings.
kernel_has_loaded() {
  [[ -d /sys/module/$1 || $(modinfo --field filename "$1" 2>/dev/null) == *"(builtin)"* ]]
}

# Lists this script's objects in the NVMe target's configuration, or those of others.
target_objects() {
  local owner=$1 object object_owner
  for object in "$target_configuration"/{subsystems,hosts,ports}/*; do
    case ${object#"$target_configuration/"} in
      "subsystems/$name_prefix:"* | "hosts/$name_prefix:"* | "ports/$target_port_number") object_owner=own ;;
      *) object_owner=foreign ;;
    esac
    if [[ $object_owner == "$owner" ]]; then
      printf '%s ' "${object#"$target_configuration/"}"
    fi
  done
}

only_volumes() {
  { grep --extended-regexp '^/volume[0-9]+$' || true; } | sort --unique
}

mounted_volumes() {
  findmnt --noheadings --raw --output TARGET | only_volumes
}

# The volumes that hold a test directory, or that the container or the export of a test names.
volumes_with_leftovers() {
  local directory path_file
  {
    for directory in /volume*/"$directory_name"; do
      echo "${directory%/*}"
    done
    for path_file in "$target_configuration/subsystems/$name_prefix:"*/namespaces/*/device_path; do
      directory=$(<"$path_file")
      echo "${directory%"/$directory_name/"*}"
    done
    if docker_is_running; then
      directory=$(docker container inspect --format "{{index .Config.Labels \"$directory_label\"}}" "$container_name" 2>/dev/null) || true
      echo "${directory%/*}"
    fi
  } | only_volumes
}

port_is_in_use() {
  local hexadecimal_port table local_address connection_state
  printf -v hexadecimal_port '%04X' "$tcp_port"
  for table in /proc/net/tcp /proc/net/tcp6; do
    [[ -e $table ]] || continue
    while read -r _ local_address _ connection_state _; do
      # 0A is the state of a socket that waits for connections.
      if [[ $local_address == *":$hexadecimal_port" && $connection_state == 0A ]]; then
        return 0
      fi
    done <"$table"
  done
  return 1
}

check_architecture() {
  local architecture
  architecture=$(uname -m)
  if [[ $architecture == x86_64 ]]; then
    report PASS "architecture" "$architecture"
  else
    report FAIL "architecture" "$architecture, but only the x86 models have the NVMe target"
  fi
}

check_kernel() {
  local release major minor
  release=$(uname -r)
  IFS=. read -r major minor _ <<<"$release"
  minor=${minor%%[!0-9]*}
  if ((major > 6 || (major == 6 && minor >= 18))); then
    report PASS "kernel" "$release"
  else
    report FAIL "kernel" "$release, but the driver needs 6.18 or newer. Update UGOS"
  fi
}

check_ugos_version() {
  local version
  local -r recommended_version="1.21.1.0016"
  version=$(grep --only-matching --extended-regexp --max-count=1 '[0-9]+\.[0-9]+\.[0-9]+\.[0-9]{4}' /etc/os-release || true)
  if [[ -z $version ]]; then
    report WARN "UGOS version" "not found in /etc/os-release. Look it up in the UGOS interface; $recommended_version or newer is recommended"
  elif [[ $(printf '%s\n' "$version" "$recommended_version" | sort --version-sort | head -n 1) == "$recommended_version" ]]; then
    report PASS "UGOS version" "$version"
  else
    report WARN "UGOS version" "$version. Update to $recommended_version or newer, which fixes a critical flaw in the kernel's TCP/IP code"
  fi
}

check_module() {
  local module=$1 module_file
  if [[ -d /sys/module/$module ]]; then
    report PASS "module $module" "loaded"
  elif module_file=$(modinfo --field filename "$module" 2>/dev/null); then
    report PASS "module $module" "available, not loaded ($module_file)"
  else
    report FAIL "module $module" "not found for this kernel"
  fi
}

check_configfs() {
  if findmnt --type configfs --mountpoint /sys/kernel/config >/dev/null; then
    report PASS "configfs" "mounted at /sys/kernel/config"
  elif grep --quiet --word-regexp configfs /proc/filesystems || modinfo configfs >/dev/null 2>&1; then
    report WARN "configfs" "not mounted. The container can mount it for itself"
  else
    report FAIL "configfs" "not found for this kernel"
  fi
}

check_target_configuration() {
  local foreign_objects
  if [[ ! -d $target_configuration && -d /sys/module/nvmet ]]; then
    report WARN "NVMe target configuration" "nvmet is loaded, but its configuration is not visible because configfs is not mounted"
    return
  fi
  foreign_objects=$(target_objects foreign)
  if [[ -z $foreign_objects ]]; then
    report PASS "NVMe target configuration" "nothing else uses the NVMe target"
  else
    report FAIL "NVMe target configuration" "something else already uses the NVMe target: $foreign_objects"
  fi
}

check_volume() {
  local file_system options size available reserve
  # The last line is the mount on top, if there are several.
  read -r file_system options < <(findmnt --noheadings --mountpoint "$volume" --output FSTYPE,OPTIONS | tail -n 1) || true
  if [[ -z $file_system ]]; then
    report FAIL "volume $volume" "nothing is mounted there"
    return
  fi
  if [[ $file_system == ext4 ]]; then
    report PASS "volume $volume" "ext4"
  else
    report FAIL "volume $volume" "$file_system, but the driver supports only ext4"
  fi
  if [[ ",$options," =~ ,(nobarrier|barrier=0), ]]; then
    report FAIL "write barriers" "switched off, so a power failure can destroy data that was reported as safe ($options)"
  else
    report PASS "write barriers" "on ($options)"
  fi

  read -r size available < <(df --block-size=1 --output=size,avail "$volume" | tail -n 1)
  reserve=$((size / 20))
  if ((reserve < 50 * gibibyte)); then
    reserve=$((50 * gibibyte))
  fi
  if ((available < 2 * gibibyte)); then
    report FAIL "free space" "$((available / gibibyte)) GiB, not enough for the test file"
  elif ((available < reserve + gibibyte)); then
    report WARN "free space" "$((available / gibibyte)) GiB. Enough for this test, but the driver always leaves $((reserve / gibibyte)) GiB free and could not create a volume"
  else
    report PASS "free space" "$((available / gibibyte)) GiB"
  fi
}

check_docker() {
  local version security_options
  if ! command -v docker >/dev/null; then
    report FAIL "Docker" "not installed. Install UGREEN's Docker app"
    return
  fi
  if ! docker_is_running; then
    report FAIL "Docker" "installed but not running. Start UGREEN's Docker app"
    return
  fi
  # Docker prints its own warnings to the error output. They do not belong in the result.
  if ! version=$(timeout 30 docker version --format '{{.Server.Version}}' 2>/dev/null) ||
    ! security_options=$(timeout 30 docker info --format '{{join .SecurityOptions " "}}' 2>/dev/null); then
    report FAIL "Docker" "running, but it does not answer. Try: sudo docker info"
    return
  fi
  if [[ $security_options == *name=rootless* || $security_options == *name=userns* ]]; then
    report FAIL "Docker" "$version, but its containers do not run as the real root ($security_options)"
  else
    report PASS "Docker" "$version (${security_options:-no security options})"
  fi
}

check_nftables() {
  local tables
  if [[ -d /sys/module/nf_tables ]]; then
    # Only now, because the question alone would load the module.
    if command -v nft >/dev/null && tables=$(nft list tables 2>/dev/null); then
      report PASS "nftables" "loaded, tables: $(paste --serial --delimiters=, <<<"${tables//table /}")"
    else
      report PASS "nftables" "loaded. The nft program is not on the NAS, so the container brings it"
    fi
  elif modinfo nf_tables >/dev/null 2>&1; then
    report PASS "nftables" "available, not loaded"
  else
    report FAIL "nftables" "not found for this kernel"
  fi
}

check_tcp_port() {
  if port_is_in_use; then
    report FAIL "TCP port $tcp_port" "already in use"
  else
    report PASS "TCP port $tcp_port" "free"
  fi
}

# Prints one line for each array that is not complete and idle, and fails if there is no array.
raid_problems() {
  local line array="" array_state
  while IFS= read -r line; do
    if [[ $line =~ ^([^ ]+)\ :\ ([a-z]+) ]]; then
      array=${BASH_REMATCH[1]}
      array_state=${BASH_REMATCH[2]}
      if [[ $array_state != active ]]; then
        echo "$line"
      fi
    elif [[ $line =~ (resync|recovery|check|reshape)\ *= ]] ||
      [[ $line =~ \[([0-9]+)/([0-9]+)\] && ${BASH_REMATCH[1]} != "${BASH_REMATCH[2]}" ]]; then
      echo "$array: ${line#"${line%%[![:space:]]*}"}"
    fi
  done <"$raid_status_file"
  [[ -n $array ]]
}

check_raid() {
  local problems
  if [[ ! -r $raid_status_file ]] || ! problems=$(raid_problems); then
    echo "      RAID: this NAS has no array in $raid_status_file"
  elif [[ -n $problems ]]; then
    report WARN "RAID" "not complete, or busy: ${problems//$'\n'/; }"
  else
    report PASS "RAID" "all arrays are complete and idle"
  fi
}

check_leftovers() {
  local volumes container
  volumes=$(volumes_with_leftovers)
  container=$(find_container)
  if [[ -n $volumes || $container == yes || -n $(target_objects own) ]]; then
    report FAIL "earlier run" "something is left of it. Remove it with: $(cleanup_commands "$volumes")"
  elif [[ $container == unknown ]]; then
    report WARN "earlier run" "no directory and no export is left, but a container cannot be looked for while Docker does not run"
  else
    report PASS "earlier run" "nothing left: $(places_without_leftovers)"
  fi
}

places_without_leftovers() {
  local volumes
  volumes=$(mounted_volumes)
  volumes=${volumes:-any volume, because none is mounted}
  printf 'no container, no export, no directory on %s' "${volumes//$'\n'/ }"
}

check_nas() {
  announce "Checking the NAS. This changes nothing"
  check_architecture
  check_kernel
  check_ugos_version
  check_module nvmet
  check_module nvmet_tcp
  check_configfs
  check_target_configuration
  check_volume
  check_raid
  check_docker
  check_nftables
  check_tcp_port
  check_leftovers
}

# How to call this script again, for the same volume or for another one.
own_command() {
  local its_mode=$1 its_volume=${2:-$volume}
  printf 'sudo bash %q %s' "$0" "$its_mode"
  if [[ $its_volume != /volume1 ]]; then
    printf ' --volume %s' "$its_volume"
  fi
}

# One command for each of the volumes, or for the chosen one if none is known.
cleanup_commands() {
  local its_volume separator=""
  for its_volume in ${1:-$volume}; do
    printf '%s%s' "$separator" "$(own_command cleanup "$its_volume")"
    separator=" and "
  done
}

# ---- Functions that run inside the container ----
#
# All functions whose names start with "container_" are sent there and can use each other. The shell there is
# busybox sh, so they must do without what only bash can do, and they cannot use this script's variables.

# The container's main program. It does nothing until container_guard_table gives it a table to guard.
container_main() {
  local table=$1 client=$2 port=$3 configuration=$4 prefix=$5 seconds=$6
  trap "exit 0" TERM
  while true; do
    # After a restart of the NAS the export is gone, and nothing needs the table any more.
    if test "$(cat /guarded-boot 2>/dev/null)" = "$(cat /proc/sys/kernel/random/boot_id)"; then
      container_check_table "$table" "$client" "$port" "$configuration" "$prefix"
    fi
    sleep "$seconds" &
    wait $!
  done
}

# From now on the main program checks the table, also after a restart of Docker alone.
container_guard_table() {
  local expected_table=$1
  printf '%s\n' "$expected_table" >/guarded-table
  cat /proc/sys/kernel/random/boot_id >/guarded-boot
}

# What it prints ends up in the container's log.
container_check_table() {
  local table=$1 client=$2 port=$3 configuration=$4 prefix=$5
  if test "$(container_show_table "$table")" = "$(cat /guarded-table)"; then
    return
  fi
  if container_apply_table "$table" "$client" "$port" &&
    test "$(container_show_table "$table")" = "$(cat /guarded-table)"; then
    echo "$(date): something removed or changed the firewall table. It is in place again."
  elif container_mount_configfs && container_close_port "$configuration" "$prefix"; then
    rm /guarded-boot
    echo "$(date): the firewall table is gone and cannot be put back, so the TCP port was closed."
  else
    echo "$(date): the firewall table is gone and cannot be put back, and the TCP port cannot be closed."
  fi
}

container_load_modules() {
  modprobe nvmet_tcp
}

container_apply_table() {
  local table=$1 client=$2 port=$3
  # One transaction: there is no moment without the table when it is applied again.
  nft "add table inet $table
    delete table inet $table
    table inet $table {
      chain input {
        type filter hook input priority filter - 10; policy accept;
        ip saddr $client tcp dport $port counter accept
        tcp dport $port counter drop
      }
    }"
}

# Prints "missing" only if nft can tell that the table does not exist, and fails if it cannot tell.
container_show_table() {
  local table=$1 all_tables
  if nft --stateless list table inet "$table" 2>/dev/null; then
    return
  fi
  all_tables=$(nft list tables) || return 1
  if printf '%s\n' "$all_tables" | grep -xF "table inet $table" >/dev/null; then
    nft --stateless list table inet "$table"
  else
    echo "missing"
  fi
}

container_show_counters() {
  local table=$1
  nft list table inet "$table"
}

container_remove_table() {
  local table=$1
  nft destroy table inet "$table"
}

# The container has its own mounts, so it sees configfs only after this, also if the NAS has mounted it.
container_mount_configfs() {
  grep -q ' /sys/kernel/config configfs ' /proc/mounts || mount -t configfs configfs /sys/kernel/config
}

container_export() {
  local configuration=$1 subsystem_name=$2 host_name=$3 disk_uuid=$4 file=$5 address=$6 tcp_port=$7 port_number=$8
  local subsystem="$configuration/subsystems/$subsystem_name"
  local namespace="$subsystem/namespaces/1"
  local host="$configuration/hosts/$host_name"
  local port="$configuration/ports/$port_number"

  container_mount_configfs
  mkdir "$subsystem"
  echo 0 >"$subsystem/attr_allow_any_host"
  mkdir "$namespace"
  echo "$file" >"$namespace/device_path"
  echo "$disk_uuid" >"$namespace/device_uuid"
  echo 1 >"$namespace/enable"
  test "$(cat "$namespace/enable")" = 1
  mkdir "$host"
  ln -s "$host" "$subsystem/allowed_hosts/$host_name"

  mkdir "$port"
  echo tcp >"$port/addr_trtype"
  echo ipv4 >"$port/addr_adrfam"
  echo "$address" >"$port/addr_traddr"
  echo "$tcp_port" >"$port/addr_trsvcid"
  # Last, because this opens the TCP port.
  ln -s "$subsystem" "$port/subsystems/$subsystem_name"
}

# This also closes the connections.
container_close_port() {
  local configuration=$1 prefix=$2 link
  for link in "$configuration"/ports/*/subsystems/"$prefix":*; do
    if test -L "$link"; then
      rm "$link" || return 1
    fi
  done
}

# The order matters: close the connections, then take the namespace away, which waits for running writes.
# Writing 0 to the namespace's "enable" instead would hold up everything else in the NVMe target meanwhile.
container_remove_export() {
  local configuration=$1 prefix=$2 port_number=$3 object
  # Without this directory nvmet was never loaded since the last start of the NAS.
  test -d /sys/kernel/config || return 0
  container_mount_configfs
  container_close_port "$configuration" "$prefix"
  for object in "$configuration"/subsystems/"$prefix":*/allowed_hosts/*; do
    test ! -L "$object" || rm "$object"
  done
  for object in "$configuration"/subsystems/"$prefix":*/namespaces/* \
    "$configuration"/subsystems/"$prefix":* \
    "$configuration"/hosts/"$prefix":* \
    "$configuration"/ports/"$port_number"; do
    test ! -d "$object" || rmdir "$object"
  done
  # Otherwise the module configfs could not be unloaded while this container runs.
  umount /sys/kernel/config || true
}

# Prints the modules that could not be unloaded. The kernel refuses while something uses them.
container_unload_modules() {
  local module
  for module in "$@"; do
    if test -d "/sys/module/$module" && ! rmmod "$module" 2>/dev/null; then
      echo "$module"
    fi
  done
}

# ---- The container ----

functions_for_container() {
  local name
  while read -r _ _ name; do
    if [[ $name == container_* ]]; then
      declare -f "$name"
    fi
  done < <(declare -F)
}

start_container() {
  local restart_policy=$1
  shift
  # In a session of its own, Ctrl-C cannot stop this halfway and leave a container that nobody expects.
  setsid --wait docker run --detach --name "$container_name" --restart "$restart_policy" \
    --label "$directory_label=$test_directory" \
    --privileged --network host --volume /lib/modules:/lib/modules:ro "$@" \
    --entrypoint sh "$image" -c "$(functions_for_container); container_main \"\$@\"" container_main \
    "$table_name" "$client_address" "$tcp_port" "$target_configuration" "$name_prefix" "$table_check_seconds" >/dev/null
}

remove_container() {
  if [[ $(find_container) != no ]]; then
    docker rm --force "$container_name" >/dev/null
  fi
}

in_container() {
  local function_name=$1
  docker exec "$container_name" sh -euc "$(functions_for_container); $function_name \"\$@\"" "$@"
}

# ---- Export ----

# Set while there is something to remove when the script ends, for whatever reason.
cleanup_needed=no
table_was_changed=no

is_ipv4_address() {
  local address=$1 part
  local -a parts
  [[ $address =~ ^(0|[1-9][0-9]{0,2})(\.(0|[1-9][0-9]{0,2})){3}$ ]] || return 1
  IFS=. read -r -a parts <<<"$address"
  for part in "${parts[@]}"; do
    ((part <= 255)) || return 1
  done
}

# The NAS's own address on the way to the client.
find_storage_address() {
  local route
  route=$(ip -4 route get "$client_address" 2>&1) || stop_with_usage_error "there is no route to $client_address: $route"
  if [[ $route == local* ]]; then
    stop_with_usage_error "$client_address is this NAS. --client is the address of the second machine"
  fi
  [[ $route =~ \ src\ ([0-9.]+) ]] || stop_with_usage_error "cannot tell this NAS's address from: $route"
  storage_address=${BASH_REMATCH[1]}
}

# The modules that loading nvmet_tcp will add, in the order in which they can be unloaded.
modules_to_be_loaded() {
  local action module_file module
  local -a missing_modules=()
  while read -r action module_file _; do
    module=${module_file##*/}
    module=${module%%.ko*}
    module=${module//-/_}
    if [[ $action == insmod && ! -d /sys/module/$module ]]; then
      missing_modules=("$module" "${missing_modules[@]}")
    fi
  done < <(modprobe --show-depends nvmet_tcp)
  printf '%s' "${missing_modules[*]}"
}

prepared_area_checksum() {
  dd if="$test_file" bs="$mebibyte" skip="$prepared_area_start_mebibytes" count="$area_mebibytes" status=none | sha256sum
}

client_copy_is_complete() {
  cmp --silent --bytes=$((area_mebibytes * mebibyte)) \
    --ignore-initial=0:$((prepared_area_start_mebibytes * mebibyte)) "$test_file" "$test_file"
}

create_test_file() {
  announce "Creating $test_file ($file_mebibytes MiB)"
  # A missing directory was checked just before. If somebody else created it since, it is not ours to remove.
  cleanup_needed=yes
  if ! mkdir --mode=0700 "$test_directory"; then
    cleanup_needed=no
    report FAIL "test file" "cannot create $test_directory"
    exit 1
  fi
  remember boot "$(current_boot)"
  remember image "$image"
  fallocate --length "${file_mebibytes}MiB" "$test_file"
  dd if=/dev/urandom of="$test_file" bs="$mebibyte" seek="$prepared_area_start_mebibytes" \
    count="$area_mebibytes" conv=notrunc,fsync status=none
  remember checksum "$(prepared_area_checksum)"
}

start_export_container() {
  local restart_policy=no
  announce "Starting the container $container_name"
  if ! docker image inspect "$image" >/dev/null 2>&1; then
    remember image_pulled yes
    docker pull "$image"
  fi
  if [[ $keep == yes ]]; then
    restart_policy=always
  fi
  remember container_started yes
  if start_container "$restart_policy" --mount "type=bind,source=$test_directory,target=$test_directory"; then
    report PASS "container" "a privileged container with host networking runs"
  else
    report FAIL "container" "Docker cannot start it"
    exit 1
  fi
}

load_modules() {
  local modules
  modules=$(modules_to_be_loaded)
  remember loaded_modules "$modules"
  if in_container container_load_modules; then
    report PASS "loading modules" "the container can do it (new: ${modules:-none})"
  else
    report FAIL "loading modules" "the container cannot load nvmet_tcp"
    exit 1
  fi
}

apply_table() {
  in_container container_apply_table "$table_name" "$client_address" "$tcp_port" || return 1
  applied_table=$(in_container container_show_table "$table_name") || return 1
  [[ $applied_table == *"ip saddr $client_address tcp dport $tcp_port"*accept*"tcp dport $tcp_port"*drop* ]]
}

close_firewall() {
  if ! kernel_has_loaded nf_tables; then
    remember loaded_nf_tables yes
  fi
  if apply_table; then
    report PASS "firewall table" "in place. Only $client_address may reach TCP port $tcp_port"
  else
    report FAIL "firewall table" "the container cannot create it, so the port stays closed"
    exit 1
  fi
}

export_file() {
  if in_container container_export "$target_configuration" "$subsystem_name" "$host_name" "$identifier" \
    "$test_file" "$storage_address" "$tcp_port" "$target_port_number"; then
    report PASS "export" "the kernel serves the file at $storage_address, TCP port $tcp_port"
  else
    report FAIL "export" "the kernel refused a step, see the message above"
    exit 1
  fi
}

print_client_instructions() {
  local disk="/dev/disk/by-id/nvme-uuid.$identifier"
  announce "Now it is your turn"
  cat <<INSTRUCTIONS
1. On the second Linux machine ($client_address), with the package nvme-cli installed, connect:

sudo modprobe nvme_tcp
sudo nvme connect --transport=tcp --traddr=$storage_address --trsvcid=$tcp_port --nqn=$subsystem_name --hostnqn=$host_name --hostid=$identifier

   Then copy data from the new disk back to the same disk. The name in this line fits only the test disk:

sudo dd if=$disk of=$disk bs=1M skip=$prepared_area_start_mebibytes count=$area_mebibytes iflag=direct oflag=direct conv=fsync

INSTRUCTIONS
  if [[ $keep == yes ]]; then
    cat <<INSTRUCTIONS
2. Stay connected.

INSTRUCTIONS
  else
    cat <<INSTRUCTIONS
2. In the UGOS interface, change something in the firewall and change it back.

3. On the second machine, disconnect:

sudo nvme disconnect --nqn=$subsystem_name

INSTRUCTIONS
  fi
  echo "Press Enter here when you are done. Ctrl-C stops the test and removes everything."
}

# Puts the table back if it disappears while the port is open.
watch_table() {
  local table_now
  if ! table_now=$(in_container container_show_table "$table_name"); then
    report FAIL "firewall table" "it can no longer be checked, so the test ends here"
    exit 1
  fi
  if [[ $table_now != "$applied_table" ]]; then
    table_was_changed=yes
    report FAIL "firewall table" "something removed or changed it, noticed at $(date +%T)"
    if ! apply_table; then
      report FAIL "firewall table" "it cannot be put back"
      exit 1
    fi
    echo "The table is in place again. You can go on."
  fi
}

# The numbers of the processes above this one: sudo, the shell, the SSH connection and so on. When one of them ends,
# the one below it gets another parent, so the list changes.
processes_above() {
  local process=$$ key value parent
  while ((process > 1)); do
    parent=0
    while read -r key value; do
      [[ $key != PPid: ]] || parent=$value
    done 2>/dev/null <"/proc/$process/status" || true
    process=$parent
    echo "$process"
  done
}

wait_for_enter() {
  local read_status
  while true; do
    read_status=0
    # Not in this shell: a signal would start the cleanup inside "read", and when the time of "read" is up, bash
    # would leave the cleanup halfway.
    (read -r -t "$table_check_seconds") || read_status=$?
    # More than 128 means that the time was up.
    if ((read_status > 0 && read_status <= 128)); then
      echo "The input has ended, so nobody can press Enter."
      exit 1
    fi
    # sudo can outlive a lost connection without passing any signal on. Its terminal for this script then stays open
    # as well, so this is the only sign.
    if [[ $(processes_above) != "$processes_at_start" ]]; then
      # Nobody reads from that terminal any more, and it must not block the cleanup.
      [[ ! -t 1 ]] || exec >/dev/null 2>&1
      echo "The session that started this test has ended, so nobody can press Enter."
      exit 1
    fi
    watch_table
    if ((read_status == 0)); then
      return
    fi
  done
}

judge_export() {
  local counters client_packets=0 other_packets=0
  announce "What happened"
  counters=$(in_container container_show_counters "$table_name")
  if [[ $counters =~ packets\ ([0-9]+)\ bytes\ [0-9]+\ accept ]]; then
    client_packets=${BASH_REMATCH[1]}
  fi
  if [[ $counters =~ packets\ ([0-9]+)\ bytes\ [0-9]+\ drop ]]; then
    other_packets=${BASH_REMATCH[1]}
  fi

  if client_copy_is_complete; then
    report PASS "second machine" "it read and wrote $area_mebibytes MiB, and the data in the file is right"
  elif ((client_packets == 0)); then
    report FAIL "second machine" "nothing from $client_address arrived at TCP port $tcp_port. Is the address right, and does the UGOS firewall let the port through?"
  else
    report FAIL "second machine" "$client_packets packets arrived, but the file does not hold the copied data. If nvme connect failed, the UGOS firewall may block the port. If only dd is missing, repeat the test"
  fi
  if [[ $table_was_changed == no ]]; then
    report PASS "firewall table" "unchanged until now, whatever you changed in the UGOS interface meanwhile"
  fi
  echo "Packets to TCP port $tcp_port: $client_packets from $client_address, $other_packets from other addresses, which were dropped."
}

run_export() {
  # Now, because the connection can be lost at any moment from here on.
  processes_at_start=$(processes_above)
  [[ -n $client_address ]] || stop_with_usage_error "export needs --client with the address of the second machine"
  is_ipv4_address "$client_address" || stop_with_usage_error "$client_address is not an IPv4 address"
  find_storage_address
  if [[ $confirmed != yes ]]; then
    cat <<EXPLANATION
"export" changes this NAS until it ends. It would
  - create $test_directory with a file of $file_mebibytes MiB,
  - download the container image, if it is missing: $image
  - start the privileged container $container_name,
  - load the kernel module nvmet_tcp and what it needs, and nf_tables for the firewall table,
  - add the firewall table $table_name, which admits only $client_address to TCP port $tcp_port,
  - export the file at $storage_address, TCP port $tcp_port.
Nothing was changed. Add --yes if you want this.
EXPLANATION
    exit 2
  fi

  check_nas
  if ((failures > 0)); then
    printf '\nNot started, and nothing was changed: first solve what FAIL says.\n'
    exit 1
  fi

  read -r identifier </proc/sys/kernel/random/uuid
  subsystem_name="$name_prefix:$identifier"
  host_name="$name_prefix:host:$identifier"

  create_test_file
  start_export_container
  load_modules
  # The table comes before the port, so that the port is never open to others.
  close_firewall
  export_file
  print_client_instructions
  wait_for_enter
  judge_export

  if [[ $keep == yes ]] && ((failures > 0)); then
    printf '\nThe export is not kept, because something failed.\n'
  elif [[ $keep == yes ]]; then
    if ! in_container container_guard_table "$applied_table"; then
      report FAIL "firewall table" "the container cannot go on checking it, so the export is not kept"
      exit 1
    fi
    remember subsystem "$subsystem_name"
    remember kept yes
    cleanup_needed=no
    announce "The export stays in place"
    cat <<INSTRUCTIONS
Now restart the NAS in the UGOS interface while the second machine is connected. The export keeps $volume in
use, so UGOS may not be able to unmount it cleanly. Read step 3 in docs/nas-check.md first. When the NAS is
back, run:

$(own_command after-reboot)

If you do not want to restart it, remove everything with:

$(own_command cleanup)

Do one of the two soon, because TCP port $tcp_port stays open until then. This script no longer checks the firewall
table. The container still does, every $table_check_seconds seconds, but only while Docker runs. To see the table:

sudo docker exec $container_name nft list table inet $table_name
INSTRUCTIONS
  fi
}

# ---- After a restart ----

# Messages of the kernel and of the file system check since the start of the NAS, without times and host names.
start_messages() {
  {
    journalctl --boot --quiet --no-pager --output=cat 2>/dev/null || true
    dmesg --notime 2>/dev/null || true
  } | { grep --text --extended-regexp '^EXT4-fs |: recovering journal|^md[:/]' || true; } | sort --unique
}

# Was the restart clean? An array with a bitmap can be complete again before anybody looks at it, so ask the log too.
check_traces_of_restart() {
  local messages device kernel_name recoveries array_work
  local -r subject="RAID since the start"
  messages=$(start_messages)
  device=$(findmnt --noheadings --output SOURCE --mountpoint "$volume" | tail -n 1) || true
  device=$(realpath "$device" 2>/dev/null) || true
  kernel_name=${device##*/}

  recoveries=$(grep --extended-regexp ': recovering journal|^EXT4-fs \([^)]*\): recovery complete' <<<"$messages") || true
  if [[ -n $recoveries ]]; then
    report WARN "file system journal" "recovered at the start, so a file system was not unmounted cleanly ($volume is $device): ${recoveries//$'\n'/; }"
  elif [[ -n $kernel_name && $messages == *"EXT4-fs ($kernel_name): mounted filesystem"* ]]; then
    report PASS "file system journal" "$volume was mounted, and the log mentions no recovery"
  else
    report WARN "file system journal" "cannot be checked, because the log does not show how $volume was mounted"
  fi

  check_raid
  array_work=$(grep --extended-regexp '^md: [a-z-]+ of RAID array|^md/raid[^ ]*: not clean' <<<"$messages") || true
  if [[ -n $array_work ]]; then
    report WARN "$subject" "${array_work//$'\n'/; }"
  elif [[ $messages == *md/raid* ]]; then
    report PASS "$subject" "the log mentions no resync, recovery, check or reshape"
  elif [[ -r $raid_status_file ]] && raid_problems >/dev/null; then
    report WARN "$subject" "cannot be checked, because the log does not show how the arrays were started"
  fi
}

run_after_reboot() {
  local restarted_container container_state container_log table loaded_modules="" module attempt
  [[ $(recall kept) == yes ]] ||
    stop_with_usage_error "$test_directory holds nothing from \"export --keep\". Is $volume mounted, and is it the right volume?"
  [[ $(recall boot) != "$(current_boot)" ]] || stop_with_usage_error "the NAS has not been restarted since \"export --keep\""

  announce "Looking at what the restart left. This changes nothing"

  # Docker may still be busy starting its containers.
  restarted_container=no
  for ((attempt = 0; attempt < 30; attempt++)); do
    if docker_runs_container; then
      restarted_container=yes
      break
    fi
    sleep 2
  done
  if [[ $restarted_container == yes ]]; then
    report PASS "container" "Docker started it again"
  elif ! docker_is_running; then
    report FAIL "container" "Docker does not run. If it is still starting, repeat this in a few minutes"
  else
    container_state=$(docker container inspect \
      --format '{{.State.Status}}, restart policy {{.HostConfig.RestartPolicy.Name}}' "$container_name" 2>/dev/null || echo "gone")
    report FAIL "container" "Docker did not start it again: $container_state"
  fi

  if docker_is_running && container_log=$(docker container logs "$container_name" 2>/dev/null) && [[ -n $container_log ]]; then
    report WARN "firewall table before the restart" "${container_log//$'\n'/; }"
  fi

  for module in nvmet nvmet_tcp; do
    if [[ -d /sys/module/$module ]]; then
      loaded_modules+=" $module"
    fi
  done
  if [[ -z $loaded_modules ]]; then
    report PASS "modules" "not loaded, as expected. The driver loads them at every start"
  else
    report WARN "modules" "loaded, although this test did not load them:$loaded_modules"
  fi

  if [[ -n $(target_objects own) ]]; then
    report FAIL "export" "still there, although only the driver may restore it: $(target_objects own)"
  elif port_is_in_use; then
    report FAIL "export" "gone, but something else uses TCP port $tcp_port"
  else
    report PASS "export" "gone, as expected"
  fi

  if ! kernel_has_loaded nf_tables; then
    # The question would load the module.
    table=missing
  elif [[ $restarted_container == yes ]]; then
    table=$(in_container container_show_table "$table_name") || table="unknown"
  elif command -v nft >/dev/null; then
    table=$(container_show_table "$table_name") || table="unknown"
  else
    table="unknown"
  fi
  case $table in
    missing) report PASS "firewall table" "gone, as expected. The driver applies it at every start" ;;
    unknown) report WARN "firewall table" "cannot be checked" ;;
    *) report WARN "firewall table" "still there. Something on this NAS saves and restores firewall tables" ;;
  esac

  if [[ $(stat --format=%s "$test_file" 2>/dev/null) != $((file_mebibytes * mebibyte)) ]]; then
    report FAIL "test file" "missing, or it has the wrong size"
  elif [[ $(prepared_area_checksum) != "$(recall checksum)" ]]; then
    report FAIL "test file" "its content has changed"
  elif ! client_copy_is_complete; then
    report FAIL "test file" "what the second machine wrote is lost"
  else
    report PASS "test file" "intact, also what the second machine wrote"
  fi
  check_traces_of_restart

  cat <<INSTRUCTIONS

Next, remove the test from this NAS:

$(own_command cleanup)

And on the second machine:

sudo nvme disconnect --nqn=$(recall subsystem)
INSTRUCTIONS
}

# ---- Cleanup ----

# Can be repeated after an interruption at any point. The notes go last, because they say what is left to do.
clean_up() {
  local container volumes modules busy_modules image_was_pulled image_remains=no
  local -a remains=()
  announce "Removing everything that this test created"
  container=$(find_container)
  if [[ $container == unknown ]]; then
    report FAIL "cleanup" "Docker does not run or does not answer. Start it and run: $(own_command cleanup)"
    return 1
  fi
  volumes=$(volumes_with_leftovers)
  if [[ -n $volumes ]] && ! grep --quiet --line-regexp "$volume" <<<"$volumes"; then
    report FAIL "cleanup" "nothing was changed, because the test ran on another volume. Run: $(cleanup_commands "$volumes")"
    return 1
  fi
  if ! findmnt --mountpoint "$volume" >/dev/null; then
    report FAIL "cleanup" "nothing was changed, because $volume is not mounted, and the notes about the test would be there"
    return 1
  fi
  if [[ -z $volumes && $container == no && -z $(target_objects own) ]]; then
    report PASS "cleanup" "nothing of this test is left: $(places_without_leftovers)"
    return 0
  fi

  image_was_pulled=$(recall image_pulled)
  if [[ $container == yes || -n $(recall container_started) || -n $(target_objects own) ]]; then
    if [[ ! -e $state_file ]]; then
      remains+=("perhaps the image and kernel modules, because the notes about them are gone")
    fi
    if ! docker image inspect "$image" >/dev/null 2>&1; then
      image_was_pulled=yes
    fi
    # A new container, because removing the old one also ends whatever still runs in it.
    if ! remove_container || ! start_container no; then
      report FAIL "cleanup" "the container cannot be started. Try again: $(own_command cleanup)"
      return 1
    fi
    if ! in_container container_remove_export "$target_configuration" "$name_prefix" "$target_port_number"; then
      report FAIL "cleanup" "the export cannot be removed. Try again: $(own_command cleanup). A restart of the NAS removes it too"
      return 1
    fi
    # The port is closed now, so the table can go.
    if ! in_container container_remove_table "$table_name"; then
      report FAIL "cleanup" "the firewall table $table_name cannot be removed. Try again: $(own_command cleanup)"
      return 1
    fi
    if [[ $(recall boot) == "$(current_boot)" ]]; then
      modules=$(recall loaded_modules)
      if [[ -n $modules ]]; then
        # shellcheck disable=SC2086 # One word for each module.
        busy_modules=$(in_container container_unload_modules $modules) || busy_modules=$modules
      fi
      if [[ -n ${busy_modules:-} ]]; then
        remains+=("the kernel modules ${busy_modules//$'\n'/ }, because something else uses them now")
      fi
      # Unloading this one could remove the tables of others.
      if [[ $(recall loaded_nf_tables) == yes && -d /sys/module/nf_tables ]]; then
        remains+=("the kernel module nf_tables, which does no harm and stays until the next restart")
      fi
    fi
    if ! remove_container; then
      report FAIL "cleanup" "the container cannot be removed. Try again: $(own_command cleanup)"
      return 1
    fi
  fi

  if [[ $image_was_pulled == yes ]] && docker image inspect "$image" >/dev/null 2>&1 &&
    ! docker image rm "$image" >/dev/null; then
    image_remains=yes
    remains+=("the image $image. When nothing uses it any more, run: $(own_command cleanup)")
  fi
  if [[ -e $test_directory ]]; then
    rm --force "$test_file"
    if [[ $image_remains == yes ]]; then
      # Only the image is left to do for the next cleanup.
      remember container_started ""
    else
      rm --force "$state_file"
      if ! rmdir "$test_directory"; then
        report FAIL "cleanup" "$test_directory holds files that are not from this test"
        return 1
      fi
    fi
  fi
  volumes=$(volumes_with_leftovers | grep --invert-match --line-regexp "$volume") || true
  if [[ -n $volumes ]]; then
    remains+=("what another run left. Run: $(cleanup_commands "$volumes")")
  fi

  if ((${#remains[@]} == 0)); then
    report PASS "cleanup" "nothing of this test is left"
  else
    report WARN "cleanup" "everything is removed, except:"
    printf '      - %s\n' "${remains[@]}"
  fi
}

# Runs whenever the script ends. A lost terminal can cause several signals and the end of the input at once. So a
# signal can arrive in here, and then this runs once more, from the start. An "exit" at that point would skip the rest.
finish() {
  local exit_status=${1:-$?}
  # If the terminal is gone, go on without it.
  trap '' HUP PIPE
  trap - EXIT
  if [[ $cleanup_needed == yes ]]; then
    set +e
    trap 'echo "Interrupted. Something is left. Run: $(own_command cleanup)"; exit 130' INT TERM
    printf '\n' 2>/dev/null || exec >/dev/null 2>&1
    clean_up
    trap '' INT TERM
  fi
  if ((passed + warnings + failures > 0)); then
    if ((exit_status != 0 && failures == 0)); then
      printf '\nThe check did not get to its end.\n'
    fi
    printf '\nResult: %d PASS, %d WARN, %d FAIL\n' "$passed" "$warnings" "$failures"
  fi
  if ((failures > 0 && exit_status == 0)); then
    exit_status=1
  fi
  exit "$exit_status"
}

# ---- Command line ----

mode=read-only
confirmed=no
keep=no
volume=/volume1
image=""
client_address=""

if [[ $# -gt 0 && $1 != --* ]]; then
  mode=$1
  shift
fi
while (($# > 0)); do
  case $1 in
    --yes) confirmed=yes ;;
    --keep) keep=yes ;;
    --client | --volume | --image)
      (($# > 1)) || stop_with_usage_error "$1 needs a value"
      case $1 in
        --client) client_address=$2 ;;
        --volume) volume=$2 ;;
        --image) image=$2 ;;
      esac
      shift
      ;;
    --help)
      usage
      exit 0
      ;;
    *) stop_with_usage_error "unknown option $1. See --help" ;;
  esac
  shift
done

[[ $volume =~ ^/volume[0-9]+$ ]] || stop_with_usage_error "--volume must look like /volume1"
readonly test_directory="$volume/$directory_name"
readonly test_file="$test_directory/data.img"
readonly state_file="$test_directory/state"
if [[ -z $image ]]; then
  image=$(recall image)
  image=${image:-$default_image}
fi
[[ $EUID -eq 0 ]] || stop_with_usage_error "run this as root: sudo bash $(printf %q "$0")"

trap finish EXIT
trap 'finish 130' INT
trap 'finish 129' HUP
trap 'finish 141' PIPE
trap 'finish 143' TERM

case $mode in
  read-only) check_nas ;;
  export) run_export ;;
  after-reboot) run_after_reboot ;;
  cleanup)
    # If the terminal is gone, go on without it.
    trap '' HUP PIPE
    clean_up || true
    ;;
  *) stop_with_usage_error "unknown mode $mode. See --help" ;;
esac
