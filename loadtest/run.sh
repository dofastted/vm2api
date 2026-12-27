#!/usr/bin/env bash
# 在一台机器上把改前、上一版、新提交轮换跑完一个场景的所有速率和轮次。
# 用法：run.sh <场景> "<速率...>"
# 需要：SRC（改前源码里的 migrations 和 docker-compose.yml）、BIN（三个程序）、OUT、
#       ROUNDS、SECS、KEYS、DRAIN_SECS、VERIFY。每次运行都用全新的数据库和 Redis。
set -euo pipefail
scenario=$1
rates=$2
mkdir -p "$OUT"

PG_PASS=$(openssl rand -hex 16)
printf 'POSTGRES_PASSWORD=%s\nREDIS_PASSWORD=%s\n' "$PG_PASS" "$PG_PASS" >"$SRC/.env"
compose() { docker compose -p loadtest --project-directory "$SRC" -f "$SRC/docker-compose.yml" "$@"; }
cgroup() { echo "/sys/fs/cgroup/system.slice/docker-$(docker inspect -f '{{.Id}}' "$1").scope"; }

fresh() {
  compose down -v --remove-orphans >/dev/null 2>&1 || true
  # 只起生产 compose 里的三个依赖，参数、端口映射、AOF 都不改。
  compose up -d --wait --quiet-pull postgres redis redis-state >/dev/null 2>&1 ||
    { compose up -d --wait postgres redis redis-state; return 1; }
  local file
  for file in "$SRC"/migrations/[0-9]*.sql; do
    local one=(-1)
    [[ $file == *_notx.sql ]] && one=()
    docker exec -i vm2api-postgres psql -X -q -v ON_ERROR_STOP=1 "${one[@]}" \
      -U vm2api -d vm2api <"$file" >/dev/null 2>"$OUT/migrate.log" ||
      { echo "迁移失败：$(basename "$file")"; cat "$OUT/migrate.log"; return 1; }
  done
}

fresh
{
  echo "核数：$(nproc)"
  lscpu | grep -E 'Model name|Thread|MHz' || true
  free -m | head -2
  uname -r
  data=$(docker volume inspect -f '{{.Mountpoint}}' loadtest_postgres_data)
  echo "数据目录所在文件系统：$(sudo stat -f -c %T "$data")"
  sudo df --output=source,fstype,size,avail "$data"
  lsblk -d -o NAME,SIZE,ROTA,MODEL
  docker exec vm2api-postgres postgres --version
  echo
  docker exec -u postgres vm2api-postgres pg_test_fsync -s 2 -f /var/lib/postgresql/data/fsync.tmp
} >"$OUT/machine.txt" 2>&1
cat "$OUT/machine.txt"
if grep -q '文件系统：tmpfs' "$OUT/machine.txt"; then echo '数据库在内存盘上，测不出写盘'; exit 1; fi

bad=0
for rate in $rates; do
  for round in $(seq "$ROUNDS"); do
    # 六轮把三个版本的所有先后次序各排一次
    case $((round % 6)) in
      1) order='before prior after' ;;
      2) order='after prior before' ;;
      3) order='prior after before' ;;
      4) order='before after prior' ;;
      5) order='after before prior' ;;
      0) order='prior before after' ;;
    esac
    for version in $order; do
      name="$scenario-$rate-r$round-$version"
      fresh
      rc=0
      start=$SECONDS
      LT_SCENARIO=$scenario LT_RATE=$rate LT_SECS=$SECS LT_SEED=$((1000 + round)) LT_KEYS=$KEYS \
        LT_DRAIN_SECS=$DRAIN_SECS LT_VERIFY=$VERIFY \
        LT_PG_URL="postgresql://vm2api:$PG_PASS@127.0.0.1:5432/vm2api?sslmode=disable" \
        LT_REDIS_URL="redis://:$PG_PASS@127.0.0.1:6379/0" \
        LT_STATE_URL="redis://:$PG_PASS@127.0.0.1:6380/0" \
        LT_PG_CGROUP=$(cgroup vm2api-postgres) LT_REDIS_CGROUP=$(cgroup vm2api-redis) \
        LT_STATE_CGROUP=$(cgroup vm2api-redis-state) LT_OUT="$OUT/$name" \
        timeout 900 "$BIN/$version" 2>&1 | tee "$OUT/$name.log" || rc=${PIPESTATUS[0]}
      echo "$name 退出码 $rc（0 通过，3 对账不平，其他没跑完），用时 $((SECONDS - start)) 秒"
      echo "$rc" >"$OUT/$name.rc"
      if ((rc != 0)); then
        bad=1
        docker logs --tail 40 vm2api-postgres 2>&1 | cut -c1-300 || true
      fi
    done
  done
done
compose down -v >/dev/null 2>&1 || true
exit $bad
