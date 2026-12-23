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

test('deploy/replace-db-to-pg.sh enforces pre-stop dependency/connectivity checks, exact container matching, and safe rollback', () => {
  const script = fs.readFileSync(path.join(ROOT, 'deploy/replace-db-to-pg.sh'), 'utf8')
  assert.match(script, /--database-url/)
  assert.match(script, /--redis-url/)
  assert.match(script, /--pg-runtime/)
  assert.match(script, /--local-data/)
  assert.match(script, /--check-deps/)
  assert.match(script, /--preflight/)
  assert.match(script, /--no-install-deps/)
  assert.match(script, /--auto-pull/)
  assert.match(script, /--dry-run/)
  assert.match(script, /--rollback/)
  assert.match(script, /--status/)
  assert.match(script, /systemd_env_get/)
  assert.match(script, /ensure_host_migrator_script/)
  assert.match(script, /run_sqlite_preflight/)
  assert.match(script, /EnvironmentFile=/)
  assert.match(script, /\.env\.postgres/)
  assert.match(script, /--pgdg-pg18/)
  assert.match(script, /VM2API_PGDG_PG18/)
  assert.match(script, /setup_pgdg_pg18_apt_repo/)
  assert.match(script, /apt\.postgresql\.org\/pub\/repos\/apt/)
  assert.match(script, /postgresql-18 postgresql-client-18/)
  assert.match(script, /--shm-size "\$\{PG_SHM_SIZE:-256mb\}"/)
  assert.match(script, /io_method="\$\{PG_IO_METHOD:-worker\}"/)
  assert.doesNotMatch(script, /io_method="?\$\{PG_IO_METHOD:-io_uring\}/)
  assert.match(
    script,
    /--maxmemory "\$\{REDIS_MAXMEMORY:-256mb\}" --maxmemory-policy "\$\{REDIS_MAXMEMORY_POLICY:-volatile-lru\}"/,
  )
  assert.doesNotMatch(script, /--maxmemory-policy allkeys-lru/)
  assert.match(script, /apply_native_pg_conf/)
  assert.match(script, /apply_native_redis_conf/)
  assert.match(script, /99-vm2api\.conf/)
  assert.match(script, /GRANT ALL ON SCHEMA public/)
  assert.match(script, /ensure_base_host_deps/)
  assert.match(script, /ensure_docker_runtime/)
  assert.match(script, /ensure_native_pg_redis_deps/)
  assert.match(script, /ensure_host_node_pg_deps/)
  assert.match(script, /verify_docker_migrator_image/)
  assert.match(script, /probe_pg_connectivity/)
  assert.match(script, /probe_redis_connectivity/)
  assert.match(script, /resolve_safe_local_port/)
  assert.match(script, /wal_checkpoint\(TRUNCATE\)/)
  assert.match(script, /--force-recreate/)
  assert.match(script, /migrate-sqlite-to-pg\.mjs/)
  assert.match(script, /--verify/)
  assert.match(script, /--rollup/)
  // Must NEVER use loose substring container matching that could hit another Postgres container on host
  assert.doesNotMatch(script, /--filter "name=postgres"/)
  assert.match(script, /name=\^\/\$\{fallback_name\}\$/)
  // Systemd mode must resolve unit KIN_API_KEY before falling back to stale .env VM2API_API_KEY
  assert.match(script, /systemd_env_get KIN_API_KEY/)
  // Rollback trap must stop an already-started control plane before restarting onto SQLite
  assert.match(
    script,
    /cleanup_on_failure\(\)[\s\S]*stop_control_plane "\$MODE" "\$BG_ACTIVE"[\s\S]*start_control_plane "\$MODE" "\$BG_ACTIVE" 1/,
  )
})

test('deploy/replace-db-to-pg.sh native PG/Redis tuning helpers detect lz4/pglz fallback, gate PG18 io_method, enforce memory tiers, and emit Redis 7/8-safe redis.conf', (t) => {
  if (process.platform === 'win32') return

  const script = fs.readFileSync(path.join(ROOT, 'deploy/replace-db-to-pg.sh'), 'utf8')
  const beginMarker = '# --- Native PG/Redis tuning helpers (begin) ---'
  const endMarker = '# --- Native PG/Redis tuning helpers (end) ---'
  const beginIdx = script.indexOf(beginMarker)
  const endIdx = script.indexOf(endMarker, beginIdx)
  assert.ok(beginIdx >= 0 && endIdx > beginIdx, 'tuning helper markers must exist')
  const helpers = script.slice(beginIdx, endIdx)

  const runBash = (body, extraEnv = {}) => {
    const cleanEnv = { PATH: process.env.PATH, ...extraEnv }
    return spawnSync('bash', ['-c', `set -euo pipefail\n${helpers}\n${body}\n`], {
      env: cleanEnv,
      encoding: 'utf8',
      timeout: 5000,
    })
  }

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-pg-tune-'))
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))

  // 1. WAL compression auto-detection via pg_config --configure (--with-lz4 vs fallback pglz)
  const pgCfgLz4 = path.join(tmpDir, 'pg_config_lz4')
  const pgCfgNoLz4 = path.join(tmpDir, 'pg_config_nolz4')
  fs.writeFileSync(pgCfgLz4, "#!/usr/bin/env bash\necho '--prefix=/usr --with-lz4 --with-openssl'\n", {
    mode: 0o755,
  })
  fs.writeFileSync(pgCfgNoLz4, "#!/usr/bin/env bash\necho '--prefix=/usr --with-openssl'\n", {
    mode: 0o755,
  })

  const rLz4 = runBash(`detect_pg_wal_compression 18 "${pgCfgLz4}"`)
  assert.equal(rLz4.status, 0, rLz4.stderr)
  assert.equal(rLz4.stdout.trim(), 'lz4')

  const rPglz = runBash(`detect_pg_wal_compression 18 "${pgCfgNoLz4}"`)
  assert.equal(rPglz.status, 0, rPglz.stderr)
  assert.equal(rPglz.stdout.trim(), 'pglz')

  const rMissing = runBash(`detect_pg_wal_compression 18 "${path.join(tmpDir, 'missing')}"`)
  assert.equal(rMissing.status, 0, rMissing.stderr)
  assert.equal(rMissing.stdout.trim(), 'pglz')

  const rOverride = runBash(`detect_pg_wal_compression 18 "${pgCfgNoLz4}"`, {
    PG_WAL_COMPRESSION: 'zstd',
  })
  assert.equal(rOverride.status, 0, rOverride.stderr)
  assert.equal(rOverride.stdout.trim(), 'zstd')

  // 2. PG18 drop-in emits io_method='worker', io_workers, pg_stat_statements, and tiered RAM defaults
  const rPg18Small = runBash('render_native_pg_conf 18 5432 lz4 4 1')
  assert.equal(rPg18Small.status, 0, rPg18Small.stderr)
  assert.match(rPg18Small.stdout, /^listen_addresses = '127\.0\.0\.1'$/m)
  assert.match(rPg18Small.stdout, /^port = 5432$/m)
  assert.match(rPg18Small.stdout, /^shared_buffers = '256MB'$/m)
  assert.match(rPg18Small.stdout, /^effective_cache_size = '768MB'$/m)
  assert.match(rPg18Small.stdout, /^work_mem = '8MB'$/m)
  assert.match(rPg18Small.stdout, /^wal_compression = 'lz4'$/m)
  assert.match(rPg18Small.stdout, /^log_min_duration_statement = 200$/m)
  assert.match(rPg18Small.stdout, /^autovacuum_vacuum_insert_scale_factor = 0\.05$/m)
  assert.match(rPg18Small.stdout, /^shared_preload_libraries = 'pg_stat_statements'$/m)
  assert.match(rPg18Small.stdout, /^pg_stat_statements\.max = 5000$/m)
  assert.match(rPg18Small.stdout, /^pg_stat_statements\.track = 'top'$/m)
  assert.match(rPg18Small.stdout, /^io_method = 'worker'$/m)
  assert.match(rPg18Small.stdout, /^io_workers = 2$/m)

  const rPg18Large = runBash('render_native_pg_conf 18 5433 pglz 32 1')
  assert.equal(rPg18Large.status, 0, rPg18Large.stderr)
  assert.match(rPg18Large.stdout, /^shared_buffers = '2GB'$/m)
  assert.match(rPg18Large.stdout, /^effective_cache_size = '8GB'$/m)
  assert.match(rPg18Large.stdout, /^maintenance_work_mem = '512MB'$/m)
  assert.match(rPg18Large.stdout, /^max_wal_size = '4GB'$/m)
  assert.match(rPg18Large.stdout, /^io_workers = 6$/m)
  assert.match(rPg18Large.stdout, /^wal_compression = 'pglz'$/m)

  // 3. Pre-PG18 (e.g. Debian 12 PG15 / Ubuntu 24.04 PG16 / Debian 13 PG17) omits PG18-only io_method/io_workers
  const rPg16 = runBash('render_native_pg_conf 16 5432 pglz 16 0')
  assert.equal(rPg16.status, 0, rPg16.stderr)
  assert.match(rPg16.stdout, /^shared_buffers = '1GB'$/m)
  assert.match(rPg16.stdout, /^effective_cache_size = '4GB'$/m)
  assert.doesNotMatch(rPg16.stdout, /^io_method\b/m)
  assert.doesNotMatch(rPg16.stdout, /^io_workers\b/m)
  assert.doesNotMatch(rPg16.stdout, /^shared_preload_libraries\b/m)

  // 4. Native redis.conf drop-in: strict loopback bind, protected-mode, escaped requirepass, AOF, volatile-lru, Redis 7.0+ safe
  const rRedis = runBash("render_native_redis_conf 6380 's3cr\"et\\pw' 16")
  assert.equal(rRedis.status, 0, rRedis.stderr)
  assert.match(rRedis.stdout, /^bind 127\.0\.0\.1 ::1$/m)
  assert.match(rRedis.stdout, /^protected-mode yes$/m)
  assert.match(rRedis.stdout, /^port 6380$/m)
  assert.match(rRedis.stdout, /^requirepass "s3cr\\"et\\\\pw"$/m)
  assert.match(rRedis.stdout, /^appendonly yes$/m)
  assert.match(rRedis.stdout, /^appendfsync everysec$/m)
  assert.match(rRedis.stdout, /^auto-aof-rewrite-percentage 100$/m)
  assert.match(rRedis.stdout, /^maxmemory 512mb$/m)
  assert.match(rRedis.stdout, /^maxmemory-policy volatile-lru$/m)
  assert.doesNotMatch(rRedis.stdout, /\b(HEXPIRE|HPEXPIRE|HGETEX|HSETEX)\b/i)

  // 5. PGDG codename resolution for Debian 12/13 & Ubuntu 24.04 (rejects non-Debian/Ubuntu)
  const deb13 = path.join(tmpDir, 'os-deb13')
  const ubu24 = path.join(tmpDir, 'os-ubu24')
  const alpine = path.join(tmpDir, 'os-alpine')
  fs.writeFileSync(deb13, 'ID=debian\nVERSION_CODENAME=trixie\n')
  fs.writeFileSync(ubu24, 'ID=ubuntu\nVERSION_CODENAME="noble"\n')
  fs.writeFileSync(alpine, 'ID=alpine\nVERSION_ID=3.21\n')
  assert.equal(runBash(`resolve_pgdg_apt_codename "${deb13}"`).stdout.trim(), 'trixie')
  assert.equal(runBash(`resolve_pgdg_apt_codename "${ubu24}"`).stdout.trim(), 'noble')
  assert.notEqual(runBash(`resolve_pgdg_apt_codename "${alpine}"`).status, 0)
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

test('deploy/install-pg.sh provides a unified one-click PG installer and seamless SQLite migration entrypoint', () => {
  const script = fs.readFileSync(path.join(ROOT, 'deploy/install-pg.sh'), 'utf8')
  assert.match(script, /--auto-migrate/)
  assert.match(script, /install --db postgres/)
  assert.match(script, /db-migrate/)
  assert.match(script, /db-rollback/)
  assert.match(script, /db-status/)
  assert.match(script, /--check-deps/)
  assert.match(script, /--preflight/)
  assert.match(script, /--dry-run/)
  assert.match(script, /is_systemd_host/)
})

test('deploy/bluegreen/bg-deploy.sh guards PG migrations, uses --no-deps, and preserves local PG/Redis during --bootstrap', () => {
  const script = fs.readFileSync(path.join(ROOT, 'deploy/bluegreen/bg-deploy.sh'), 'utf8')
  assert.match(script, /\/opt\/vm2api\/migrations/)
  assert.match(script, /--no-deps/)
  // Must stop only the single vm2api container during bootstrap, never `docker compose down` (which stops postgres/redis)
  assert.doesNotMatch(script, /docker compose down --timeout 100/)
  assert.match(script, /docker stop -t 100 "\$BG_NAME"/)
})

test('deploy/replace-db-to-pg.sh provisions a least-privilege CRAGGemini PG role, revokes public schema, and fails closed without leaking main PG_USER', () => {
  const script = fs.readFileSync(path.join(ROOT, 'deploy/replace-db-to-pg.sh'), 'utf8')
  assert.match(script, /GEMINI_PG_USER="\$\{VM2API_GEMINI_PG_USER:-craggemini_runtime\}"/)
  assert.match(script, /NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION LOGIN PASSWORD/)
  assert.match(script, /REVOKE ALL ON SCHEMA public FROM PUBLIC;/)
  assert.match(script, /REVOKE ALL ON SCHEMA public FROM "\$\{GEMINI_PG_USER\}";/)
  assert.match(script, /REVOKE ALL ON ALL TABLES IN SCHEMA public FROM "\$\{GEMINI_PG_USER\}";/)
  assert.match(script, /ALTER SCHEMA "\$\{GEMINI_PG_SCHEMA\}" OWNER TO "\$\{GEMINI_PG_USER\}";/)
  assert.match(
    script,
    /ALTER ROLE "\$\{GEMINI_PG_USER\}" IN DATABASE "\$\{target_db\}" SET search_path = "\$\{GEMINI_PG_SCHEMA\}";/,
  )
  assert.match(script, /has_schema_privilege\(current_user, 'public', 'USAGE'\)/)
  assert.match(script, /"\$\{GEMINI_PG_USER\}\|f\|f\|t"/)
  // Must refuse reusing the main vm2api DB user
  assert.match(script, /"\$GEMINI_PG_USER" = "\$main_pg_user"/)
})
