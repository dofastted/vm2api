import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import { spawnSync } from 'node:child_process'
import os from 'node:os'
import path from 'node:path'

const ROOT = path.resolve(new URL('../..', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1'))

test('docker-compose.yml pins PGDATA for postgres:18-alpine, defaults driver to postgres, enforces required secrets, and binds PG/Redis strictly to 127.0.0.1', () => {
  const compose = fs.readFileSync(path.join(ROOT, 'docker-compose.yml'), 'utf8')
  assert.match(compose, /PGDATA:\s*\/var\/lib\/postgresql\/data/)
  assert.match(compose, /127\.0\.0\.1:\$\{VM2API_PG_PORT:-5432\}:5432/)
  assert.match(compose, /127\.0\.0\.1:\$\{VM2API_REDIS_PORT:-6379\}:6379/)
  assert.match(compose, /network_mode:\s*host/)
  assert.match(compose, /VM2API_DB_DRIVER:\s*\$\{VM2API_DB_DRIVER:-postgres\}/)
  assert.match(compose, /\$\{POSTGRES_PASSWORD:\?/)
  assert.match(compose, /\$\{REDIS_PASSWORD:\?/)
  assert.doesNotMatch(compose, /vm2api_change_me|vm2api_redis_change_me/)
})

test('docker-compose.yml sets PG18 shm_size, safe parameterized tuning flags, pg_stat_statements, volatile-lru, and --no-auth-warning', () => {
  const compose = fs.readFileSync(path.join(ROOT, 'docker-compose.yml'), 'utf8')
  assert.match(compose, /shm_size:\s*\$\{PG_SHM_SIZE:-256mb\}/)
  assert.match(compose, /io_method=\$\{PG_IO_METHOD:-worker\}/)
  assert.doesNotMatch(compose, /io_method=\$\{PG_IO_METHOD:-io_uring\}/)
  assert.doesNotMatch(compose, /io_method=io_uring/)
  assert.match(compose, /io_workers=\$\{PG_IO_WORKERS:-4\}/)
  assert.match(compose, /wal_compression=\$\{PG_WAL_COMPRESSION:-lz4\}/)
  assert.match(compose, /wal_buffers=\$\{PG_WAL_BUFFERS:-16MB\}/)
  assert.match(compose, /random_page_cost=\$\{PG_RANDOM_PAGE_COST:-1\.1\}/)
  assert.match(compose, /log_min_duration_statement=\$\{PG_LOG_MIN_DURATION_MS:-200\}/)
  assert.match(compose, /autovacuum_vacuum_insert_scale_factor=\$\{PG_AUTOVACUUM_INSERT_SCALE_FACTOR:-0\.05\}/)
  assert.match(compose, /shared_preload_libraries=pg_stat_statements/)
  assert.match(compose, /pg_stat_statements\.max=5000/)
  assert.match(compose, /pg_stat_statements\.track=top/)
  assert.match(compose, /--maxmemory-policy[\s\S]*\$\{REDIS_MAXMEMORY_POLICY:-volatile-lru\}/)
  assert.match(compose, /redis-cli (?:--no-auth-warning -a |-a .*--no-auth-warning).*ping \| grep -q PONG/)
})

test('docker-compose.local.yml mounts local PG and Redis directories cleanly', () => {
  const local = fs.readFileSync(path.join(ROOT, 'docker-compose.local.yml'), 'utf8')
  assert.match(local, /\/var\/lib\/postgresql\/data/)
  assert.match(local, /:\/data/)
})

test('both amd64 and arm64 control-plane Dockerfiles install postgresql-client for pg_dump/pg_restore/pg_isready', () => {
  const amd64 = fs.readFileSync(path.join(ROOT, 'Dockerfile'), 'utf8')
  const arm64 = fs.readFileSync(path.join(ROOT, 'deploy/Dockerfile.arm64-control'), 'utf8')
  assert.match(amd64, /postgresql-client/)
  assert.match(arm64, /postgresql-client/)
})

test('scripts/docker-entrypoint.sh fails closed with exit 78 for SQLite or unmigrated kin.db and waits for DATABASE_URL via pg_isready -d', (t) => {
  const entry = fs.readFileSync(path.join(ROOT, 'scripts/docker-entrypoint.sh'), 'utf8')
  assert.match(entry, /data\/kin\.db/)
  assert.match(entry, /exit 78/)
  assert.match(entry, /upgrade --migrate-pg --version v2\.0\.251/)
  assert.match(entry, /upgrade --keep-sqlite/)
  assert.match(entry, /pg_isready -d "\$pg_url"/)

  if (process.platform === 'win32') return

  const envGetStart = entry.indexOf('env_get_file() {')
  const envGetEnd = entry.indexOf('env_upsert_if_empty()', envGetStart)
  const guardStart = entry.indexOf('# Fail-closed SQLite retirement guard')
  const guardEnd = entry.indexOf('# Wait briefly for PostgreSQL readiness', guardStart)
  assert.ok(envGetStart >= 0 && envGetEnd > envGetStart && guardStart > 0 && guardEnd > guardStart)

  const snippet = `set -eu\n${entry.slice(envGetStart, envGetEnd)}\nENVF="$ROOT/.env"\n${entry.slice(guardStart, guardEnd)}\necho GUARD_OK\n`

  const runGuard = (setup, extraEnv = {}) => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-entry-guard-'))
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
    setup(dir)
    const baseEnv = { PATH: process.env.PATH, ROOT: dir, ...extraEnv }
    return spawnSync('sh', ['-c', snippet], { env: baseEnv, encoding: 'utf8', timeout: 5000 })
  }

  // 1. Explicit VM2API_DB_DRIVER=sqlite in env -> exit 78
  const rExplicitEnv = runGuard(() => {}, { VM2API_DB_DRIVER: 'sqlite' })
  assert.equal(rExplicitEnv.status, 78, rExplicitEnv.stdout + rExplicitEnv.stderr)
  assert.match(rExplicitEnv.stderr, /upgrade --migrate-pg/)
  assert.match(rExplicitEnv.stderr, /upgrade --keep-sqlite/)

  // 2. Explicit VM2API_DB_DRIVER=sqlite in .env -> exit 78
  const rExplicitFile = runGuard((d) => {
    fs.writeFileSync(path.join(d, '.env'), 'VM2API_DB_DRIVER=sqlite\n')
  })
  assert.equal(rExplicitFile.status, 78, rExplicitFile.stdout + rExplicitFile.stderr)

  // 3. Unmigrated data/kin.db + compose default VM2API_DB_DRIVER=postgres with empty .env -> exit 78
  const rUnmigrated = runGuard(
    (d) => {
      fs.mkdirSync(path.join(d, 'data'), { recursive: true })
      fs.writeFileSync(path.join(d, 'data/kin.db'), 'sqlite')
      fs.writeFileSync(path.join(d, '.env'), 'PORT=8787\n')
    },
    { VM2API_DB_DRIVER: 'postgres', DATABASE_HOST: '127.0.0.1' },
  )
  assert.equal(rUnmigrated.status, 78, rUnmigrated.stdout + rUnmigrated.stderr)
  assert.match(rUnmigrated.stderr, /unmigrated SQLite database detected/)

  // 4. Unmigrated ARM64 .local/arm64/data/kin.db with empty .env -> exit 78
  const rArm64 = runGuard((d) => {
    fs.mkdirSync(path.join(d, '.local/arm64/data'), { recursive: true })
    fs.writeFileSync(path.join(d, '.local/arm64/data/kin.db'), 'sqlite')
  })
  assert.equal(rArm64.status, 78, rArm64.stdout + rArm64.stderr)

  // 5. Migrated .env with VM2API_DB_DRIVER=postgres passes even if archived data/kin.db exists -> exit 0
  const rMigrated = runGuard(
    (d) => {
      fs.mkdirSync(path.join(d, 'data'), { recursive: true })
      fs.writeFileSync(path.join(d, 'data/kin.db'), 'sqlite')
      fs.writeFileSync(path.join(d, '.env'), 'VM2API_DB_DRIVER=postgres\n')
    },
    { VM2API_DB_DRIVER: 'postgres' },
  )
  assert.equal(rMigrated.status, 0, rMigrated.stdout + rMigrated.stderr)
  assert.match(rMigrated.stdout, /GUARD_OK/)

  // 6. Cloud PG DATABASE_URL in .env passes even if old data/kin.db exists -> exit 0
  const rCloud = runGuard((d) => {
    fs.mkdirSync(path.join(d, 'data'), { recursive: true })
    fs.writeFileSync(path.join(d, 'data/kin.db'), 'sqlite')
    fs.writeFileSync(path.join(d, '.env'), 'DATABASE_URL=postgresql://u:p@db.example.com:5432/vm2api\n')
  })
  assert.equal(rCloud.status, 0, rCloud.stdout + rCloud.stderr)
  assert.match(rCloud.stdout, /GUARD_OK/)
})

test('deploy/install.sh auto-installs PG dependencies, guards SQLite upgrades, and exposes PG flags + db-migrate', () => {
  const script = fs.readFileSync(path.join(ROOT, 'deploy/install.sh'), 'utf8')
  assert.match(script, /ensure_host_dependencies/)
  assert.match(script, /postgresql-client/)
  assert.match(script, /prepare-deps/)
  assert.match(script, /--database-url/)
  assert.match(script, /--redis-url/)
  assert.match(script, /--no-redis/)
  assert.match(script, /--pg-port/)
  assert.match(script, /--local-data/)
  assert.match(script, /--auto-migrate/)
  assert.match(script, /--no-install-deps/)
  assert.match(script, /need_local_pg/)
  assert.match(script, /need_local_redis/)
  assert.match(script, /resolve_local_db_ports/)
  assert.match(script, /ensure_migrate_script/)
  assert.match(script, /db-migrate/)
  assert.match(script, /db-status/)
  assert.match(script, /db-rollback/)
  assert.match(script, /replace-db-to-pg\.sh/)
  assert.match(script, /POSTGRES_PASSWORD/)
  assert.match(script, /REDIS_PASSWORD/)
})

test('deploy/replace-db-to-pg.sh only reports and rolls back: every migration call prints the two steps', (t) => {
  if (process.platform === 'win32') return t.skip('bash script')
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-replace-db-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  fs.writeFileSync(path.join(dir, '.env'), 'VM2API_DB_DRIVER=sqlite\n')
  const script = path.join(ROOT, 'deploy/replace-db-to-pg.sh')
  for (const args of [
    [],
    ['--yes', '--auto-catchup', '--sqlite-last-tag', 'v1.5.160', '--target-image-tag', 'v2.0.254'],
    ['--dry-run', '--database-url', 'postgresql://u:p@127.0.0.1:5432/vm2api', '--no-redis'],
  ]) {
    const r = spawnSync('bash', [script, '--dir', dir, '--mode', 'docker', ...args], { encoding: 'utf8' })
    assert.equal(r.status, 1, r.stdout + r.stderr)
    assert.match(r.stdout, /upgrade --migrate-pg --version v2\.0\.251/)
    assert.equal(fs.readFileSync(path.join(dir, '.env'), 'utf8'), 'VM2API_DB_DRIVER=sqlite\n')
    assert.deepEqual(fs.readdirSync(dir), ['.env'])
  }
})

test('deploy/bluegreen/bg-deploy.sh guards PG migrations, uses --no-deps, and preserves local PG/Redis during --bootstrap', () => {
  const script = fs.readFileSync(path.join(ROOT, 'deploy/bluegreen/bg-deploy.sh'), 'utf8')
  assert.match(script, /\/opt\/vm2api\/migrations/)
  assert.match(script, /--no-deps/)
  // Must stop only the single vm2api container during bootstrap, never `docker compose down` (which stops postgres/redis)
  assert.doesNotMatch(script, /docker compose down --timeout 100/)
  assert.match(script, /docker stop -t 100 "\$BG_NAME"/)
})
