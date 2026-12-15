case $- in *i*)
(set +e
tab=$(printf '\t')
nvl() {
  v=$1
  case "$v" in
    ''|none|None|NONE|null|NULL|n/a|N/A|NotSpecified|NotApplicable|00000000-0000-0000-0000-000000000000|00:00:00:00:00:00) printf %s 未采集 ;;
    'To be filled by O.E.M.'|'Default string'|'Not Specified'|'Not Applicable'|'System Serial Number') printf %s 未采集 ;;
    *) printf %s "$v" ;;
  esac
}
hsize() {
  kb=$1
  case "$kb" in *[!0-9]*|'') printf %s unknown; return ;; esac
  if [ "$kb" -ge 1048576 ]; then printf %sG $(( (kb + 524288) / 1048576 ))
  elif [ "$kb" -ge 1024 ]; then printf %sM $(( (kb + 512) / 1024 ))
  else printf %sk "$kb"; fi
}
rd() {
  [ -r "$1" ] || { printf %s 未采集; return; }
  IFS= read -r x < "$1" || x=
  nvl "$x"
}
num() {
  x=
  [ -r "$1" ] && { IFS= read -r x < "$1" || :; }
  case "$x" in 0|*[!0-9]*) x= ;; esac
  printf %s "$x"
}
khw=${KIN_HW_DIR:-/etc/kin-hardware}
kdmi=${KIN_DMI_DIR:-/etc/kin-dmi}
kcg=${KIN_CGROUP_DIR:-/sys/fs/cgroup}
host=$(hostname 2>/dev/null || uname -n 2>/dev/null || printf %s unknown)
[ -n "$host" ] || host=unknown
os_pretty=unknown
os_id=unknown
if [ -r /etc/os-release ]; then
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in
      PRETTY_NAME=*) os_pretty=${line#PRETTY_NAME=}; os_pretty=${os_pretty#\"}; os_pretty=${os_pretty%\"} ;;
      ID=*) os_id=${line#ID=}; os_id=${os_id#\"}; os_id=${os_id%\"} ;;
    esac
  done < /etc/os-release
fi
[ -n "$os_pretty" ] || os_pretty=unknown
[ -n "$os_id" ] || os_id=unknown
krel=$(uname -r 2>/dev/null || printf %s unknown)
kmach=$(uname -m 2>/dev/null || printf %s unknown)
[ -n "$krel" ] || krel=unknown
[ -n "$kmach" ] || kmach=unknown
cpu_model=unknown
cpu_n=0
if [ -r /proc/cpuinfo ]; then
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in
      [Pp]rocessor*) cpu_n=$((cpu_n + 1)) ;;
      "model name"*|"Model name"*|"cpu model"*|Hardware*)
        if [ "$cpu_model" = unknown ]; then
          cpu_model=${line#*:}
          cpu_model=${cpu_model# }
          cpu_model=${cpu_model#$tab}
          [ -n "$cpu_model" ] || cpu_model=unknown
        fi ;;
    esac
  done < /proc/cpuinfo
fi
n=0
for d in /sys/devices/system/cpu/cpu[0-9]*; do
  [ -d "$d" ] && n=$((n + 1))
done
[ "$n" -gt 0 ] && cpu_n=$n
[ "$cpu_n" -gt 0 ] 2>/dev/null || cpu_n=unknown
if [ -r "$khw/cpu_brand" ]; then IFS= read -r x < "$khw/cpu_brand" || x=; [ -z "$x" ] || cpu_model=$x; fi
q=; p=; lim=
if [ -r "$kcg/cpu.max" ]; then read -r q p < "$kcg/cpu.max" || :
else q=$(num "$kcg/cpu/cpu.cfs_quota_us"); p=$(num "$kcg/cpu/cpu.cfs_period_us"); fi
case "$q" in ''|*[!0-9]*) ;; *) case "$p" in ''|0|*[!0-9]*) ;; *) lim=$(( (q + p - 1) / p )) ;; esac ;; esac
[ -n "$lim" ] || lim=$(num "$khw/logical_cpus")
[ -z "$lim" ] || cpu_n=$lim
mem=unknown
if [ -r /proc/meminfo ]; then
  while IFS= read -r line; do
    case "$line" in
      MemTotal:*) set -- $line; mem=$(hsize "$2"); break ;;
    esac
  done < /proc/meminfo
fi
b=$(num "$kcg/memory.max")
[ -n "$b" ] || b=$(num "$kcg/memory/memory.limit_in_bytes")
[ ${#b} -lt 19 ] || b=
[ -n "$b" ] || b=$(num "$khw/ram_bytes")
[ -z "$b" ] || mem=$(hsize $((b / 1024)))
disk=未采集
df_out=$(df -kP / 2>/dev/null || df -k / 2>/dev/null)
if [ -n "$df_out" ]; then
  nl="
"
  body=${df_out#*"$nl"}
  line=${body%%"$nl"*}
  set -- $line
  case "$2" in *[!0-9]*|'') ;; *) disk=$(hsize "$2") ;; esac
fi
mac=未采集
if [ -r "$khw/mac" ]; then IFS= read -r x < "$khw/mac" || x=; case "$x" in ''|00:00:00:00:00:00) ;; *) mac=$x ;; esac; fi
for pass in up any; do
  [ "$mac" = 未采集 ] || break
  for n in /sys/class/net/*; do
    [ -r "$n/address" ] && [ -r "$n/type" ] || continue
    iface=${n##*/}
    case "$iface" in lo|docker0|br-*|veth*|virbr*|cni*|flannel*|cali*|tun*|tap*|wg*) continue ;; esac
    IFS= read -r ty < "$n/type"
    [ "$ty" = 1 ] || continue
    if [ "$pass" = up ]; then
      IFS= read -r st < "$n/operstate"
      [ "$st" = up ] || continue
    fi
    IFS= read -r addr < "$n/address"
    case "$addr" in ''|00:00:00:00:00:00) continue ;; esac
    mac=$addr
    break
  done
done
dmi=/sys/class/dmi/id
[ -d "$dmi" ] || dmi=/sys/devices/virtual/dmi/id
[ -d "$kdmi" ] && dmi=$kdmi
vendor=$(rd "$dmi/sys_vendor")
product=$(rd "$dmi/product_name")
serial=$(rd "$dmi/product_serial")
uuid=$(rd "$dmi/product_uuid")
if [ "$product" = 未采集 ] && [ -r /proc/device-tree/model ]; then
  IFS= read -r product < /proc/device-tree/model || product=
  product=$(nvl "$product")
fi
if [ -n "${BASH_VERSION:-}" ]; then cur_shell=bash
elif [ -n "${ZSH_VERSION:-}" ]; then cur_shell=zsh
else cur_shell=sh; fi
pkgs=
for spec in apt:apt-get dpkg:dpkg apk:apk pacman:pacman dnf:dnf yum:yum zypper:zypper; do
  name=${spec%%:*}
  bin=${spec#*:}
  command -v "$bin" >/dev/null 2>&1 || continue
  case " $pkgs " in *" $name "*) ;; *) pkgs="$pkgs $name" ;; esac
done
pkgs=${pkgs# }
[ -n "$pkgs" ] || pkgs=未采集
rts=
for spec in node:node python:python3 python:python go:go java:java rustc:rustc ruby:ruby php:php perl:perl bun:bun; do
  name=${spec%%:*}
  bin=${spec#*:}
  command -v "$bin" >/dev/null 2>&1 || continue
  case " $rts " in *" $name "*) ;; *) rts="$rts $name" ;; esac
done
rts=${rts# }
[ -n "$rts" ] || rts=未采集
if [ -s /etc/machine-id ] || [ -s /var/lib/dbus/machine-id ]; then mid=已采集; else mid=未采集; fi
printf "%s\n" 系统特征
printf "  主机    %s\n" "$host"
printf "  系统    %s (%s)\n" "$os_pretty" "$os_id"
printf "  内核    %s\n" "$krel"
printf "  架构    %s\n" "$kmach"
printf "  CPU     %s\n" "$cpu_model"
printf "  核数    %s\n" "$cpu_n"
printf "  内存    %s\n" "$mem"
printf "  磁盘    %s\n" "$disk"
printf "  MAC     %s\n" "$mac"
printf "  厂商    %s\n" "$vendor"
printf "  产品    %s\n" "$product"
printf "  序列号  %s\n" "$serial"
printf "  UUID    %s\n" "$uuid"
printf "  Shell   %s\n" "$cur_shell"
printf "  包管理  %s\n" "$pkgs"
printf "  工具链  %s\n" "$rts"
printf "  机器ID  %s\n" "$mid"
) || true
esac