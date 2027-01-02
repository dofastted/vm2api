use super::*;

impl BackupService {
    async fn check_pool_archive(&self, runner: &PgRunner, db_file: &Path) -> Result<()> {
        let mut cmd = match runner {
            PgRunner::Docker { container, .. } => command(
                &self.tools,
                "docker",
                &[
                    "exec".into(),
                    "-i".into(),
                    container.clone(),
                    "pg_restore".into(),
                ],
            ),
            PgRunner::Binary { bin, .. } => command(&self.tools, bin, &[]),
        };
        cmd.args(["--data-only", "--table=scheduler_pools", "--file=-"]);
        if let Some(schema) = self.current_schema().await {
            cmd.arg(format!("--schema={schema}"));
        }
        let mut child = cmd
            .stdin(Stdio::from(std::fs::File::open(db_file)?))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let out = child.stdout.take().ok_or_else(incompatible_pool_policy)?;
        check_pool_copy(tokio::io::BufReader::new(out)).await?;
        if !child.wait().await?.success() {
            return Err(coded("backup_incompatible", "无法检查备份中的分组池"));
        }
        Ok(())
    }

    async fn exec_pg_restore(
        &self,
        runner: &PgRunner,
        restore_args: &[String],
        db_file: &Path,
    ) -> Result<ChildOut> {
        match runner {
            PgRunner::Docker { container, .. } => {
                let (uri, pw) = build_docker_pg_uri(&self.dsn);
                let mut args: Vec<String> = vec!["exec".into(), "-i".into()];
                if pw.is_some() {
                    args.extend(["-e".into(), "PGPASSWORD".into()]);
                }
                args.push(container.clone());
                args.push("pg_restore".into());
                args.extend(restore_args.iter().cloned());
                args.push(format!("--dbname={uri}"));
                let mut c = command(&self.tools, "docker", &args);
                if let Some(p) = pw {
                    c.env("PGPASSWORD", p);
                }
                let input = std::fs::File::open(db_file)?;
                c.stdin(Stdio::from(input))
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped());
                wait_child(c).await
            }
            PgRunner::Binary { bin, .. } => {
                let (uri, pw) = build_pg_tool_invocation(&self.dsn);
                let mut args: Vec<String> = restore_args.to_vec();
                args.push(format!("--dbname={uri}"));
                args.push(db_file.to_string_lossy().into_owned());
                let mut c = command(&self.tools, bin, &args);
                if let Some(p) = pw {
                    c.env("PGPASSWORD", p);
                }
                run_child(c).await
            }
        }
    }

    async fn pg_restore_available(&self) -> bool {
        let major = self.server_major().await;
        resolve_pg_tool(&self.tools, "pg_restore", major, &self.dsn)
            .await
            .is_some()
    }

    async fn prepare_restore_archive(
        &self,
        rec: &Map<String, Value>,
    ) -> Result<(Option<PathBuf>, PathBuf)> {
        let file_path = PathBuf::from(rec_str(rec, "file_path").unwrap_or(""));
        let file_name = rec_str(rec, "file_name")
            .map(str::to_owned)
            .unwrap_or_else(|| {
                file_path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        if let Some(engine) = rec
            .get("includes")
            .and_then(|i| i.get("engine"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if engine != "postgres" {
                return Err(coded(
                    "backup_incompatible",
                    format!(
                        "backup engine ({engine}) is incompatible with current database (postgres)"
                    ),
                ));
            }
        }
        let rate = self.tools.read_bytes_per_sec;
        if file_name.ends_with(".tar.gz") {
            let tmp = self.mkdtemp("kin-restore-").await?;
            let r: Result<PathBuf> = async {
                let args: Vec<String> = vec![
                    "-xzf".into(),
                    file_path.to_string_lossy().into_owned(),
                    "-C".into(),
                    tmp.to_string_lossy().into_owned(),
                ];
                let out = match run_child(command(&self.tools, "tar", &args)).await {
                    Ok(o) => o,
                    Err(e) => {
                        return Err(BackupError::plain(format!(
                            "tar extract failed: {}",
                            truncate300(&e.message)
                        )));
                    }
                };
                if !out.ok {
                    return Err(coded(
                        "backup_corrupt",
                        format!("tar extract failed: {}", truncate300(&out.stderr)),
                    ));
                }
                let manifest: Option<Value> = tokio::fs::read_to_string(tmp.join("manifest.json"))
                    .await
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok());
                if let Some(engine) = manifest
                    .as_ref()
                    .and_then(|m| m.get("engine"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if engine != "postgres" {
                        return Err(coded(
                            "backup_incompatible",
                            format!("backup engine ({engine}) is incompatible with current database (postgres)"),
                        ));
                    }
                }
                let want = |k: &str| {
                    manifest
                        .as_ref()
                        .and_then(|m| m.get("sha256s"))
                        .and_then(|s| s.get(k))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };
                let dump = tmp.join("db").join("kin.pgdump");
                let ndjson = tmp.join("db").join("kin.pg.ndjson.gz");
                if dump.exists() {
                    if let Some(w) = want("db/kin.pgdump") {
                        if sha256_file(&dump, rate).await? != w {
                            return Err(coded("backup_corrupt", "pg dump sha256 mismatch inside archive"));
                        }
                    }
                    if !self.pg_restore_available().await {
                        return Err(coded(
                            "pg_restore_missing",
                            "pg_restore binary is required to restore custom PostgreSQL dumps",
                        ));
                    }
                    return Ok(dump);
                }
                if ndjson.exists() {
                    if let Some(w) = want("db/kin.pg.ndjson.gz") {
                        if sha256_file(&ndjson, rate).await? != w {
                            return Err(coded("backup_corrupt", "pg snapshot sha256 mismatch inside archive"));
                        }
                    }
                    return Ok(ndjson);
                }
                Err(coded("backup_incompatible", "no PostgreSQL snapshot inside backup archive"))
            }
            .await;
            return match r {
                Ok(db) => Ok((Some(tmp), db)),
                Err(e) => {
                    let _ = tokio::fs::remove_dir_all(&tmp).await;
                    Err(e)
                }
            };
        }
        if file_name.ends_with(".pgdump") {
            if !self.pg_restore_available().await {
                return Err(coded(
                    "pg_restore_missing",
                    "pg_restore binary is required to restore custom PostgreSQL dumps",
                ));
            }
            return Ok((None, file_path));
        }
        if file_name.ends_with(".pg.ndjson.gz") {
            return Ok((None, file_path));
        }
        Err(coded(
            "backup_incompatible",
            format!("unsupported backup format for PostgreSQL: {file_name}"),
        ))
    }

    /// Restores a backup while holding `restoring = true` (429 `restore_in_progress` on inference).
    pub async fn restore_backup(&self, id: &str) -> Result<Value> {
        let Some(rec) = self.get(id).await? else {
            return Err(coded("backup_not_found", "backup not found"));
        };
        if rec_str(&rec, "status") != Some("ok") {
            return Err(coded("backup_not_ok", "backup record is not restorable"));
        }
        let file_path = rec_str(&rec, "file_path").map(PathBuf::from);
        let Some(file_path) = file_path.filter(|p| p.exists()) else {
            return Err(coded("backup_file_missing", "backup file missing on disk"));
        };
        if self.is_restoring() {
            return Err(coded("restore_in_progress", "restore already in progress"));
        }
        if self.is_running() {
            return Err(coded("backup_in_progress", "backup already in progress"));
        }
        let actual = sha256_file(&file_path, self.tools.read_bytes_per_sec).await?;
        if rec_str(&rec, "sha256").is_some_and(|s| s != actual) {
            return Err(coded("backup_corrupt", "backup archive sha256 mismatch"));
        }
        if self
            .restoring
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(coded("restore_in_progress", "restore already in progress"));
        }
        let mut tmp: Option<PathBuf> = None;
        let out: Result<Value> = async {
            let (t, db_file) = self.prepare_restore_archive(&rec).await?;
            tmp = t.clone();
            let pre = self
                .create_backup("pre_restore", Some(format!("before restore of {id}")))
                .await?;
            self.restore_postgres_snapshot(&db_file).await?;
            self.store.cache().clear_all_local("backup_restore");
            if let (Some(root), Some(t)) = (&self.project_root, &t) {
                let src = t.join("vms");
                if src.is_dir() {
                    let dst = root.join("vms");
                    let _ = tokio::fs::create_dir_all(&dst).await;
                    for f in sorted_names(&dst) {
                        if is_vm_record_file(&f) || f == "active.json" {
                            let _ = tokio::fs::remove_file(dst.join(&f)).await;
                        }
                    }
                    for f in sorted_names(&src) {
                        tokio::fs::copy(src.join(&f), dst.join(&f)).await?;
                        use std::os::unix::fs::PermissionsExt as _;
                        let _ = tokio::fs::set_permissions(
                            dst.join(&f),
                            std::fs::Permissions::from_mode(0o600),
                        )
                        .await;
                    }
                }
            }
            if let (Some(cfg), Some(t)) = (&self.config_dir, &t) {
                let src = t.join("config");
                if src.is_dir() {
                    let _ = tokio::fs::create_dir_all(cfg).await;
                    for f in sorted_names(&src) {
                        tokio::fs::copy(src.join(&f), cfg.join(&f)).await?;
                    }
                }
            }
            let _ = self
                .register_orphan_archives(&[pre.clone(), rec.clone()])
                .await;
            let hook = self.on_restored.read().clone();
            if let Some(h) = hook {
                h.restored().await.map_err(BackupError::plain)?;
            }
            Ok(json!({
                "ok": true,
                "restored": id,
                "pre_restore": pre.get("id").cloned().unwrap_or(Value::Null),
            }))
        }
        .await;
        self.restoring.store(false, Ordering::Release);
        if let Some(t) = tmp {
            let _ = tokio::fs::remove_dir_all(&t).await;
        }
        out
    }

    async fn restore_postgres_snapshot(&self, db_file: &Path) -> Result<()> {
        let name = db_file.to_string_lossy();
        if name.ends_with(".pgdump") {
            let major = self.server_major().await;
            let Some(runner) = resolve_pg_tool(&self.tools, "pg_restore", major, &self.dsn).await
            else {
                let hint = major.map(|m| format!(" (>= {m})")).unwrap_or_default();
                return Err(coded(
                    "pg_restore_missing",
                    format!(
                        "compatible pg_restore binary{hint} is required to restore custom PostgreSQL dumps"
                    ),
                ));
            };
            self.check_pool_archive(&runner, db_file).await?;
            let mut args: Vec<String> = [
                "--clean",
                "--if-exists",
                "--no-owner",
                "--no-privileges",
                "--single-transaction",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            if let Some(sc) = self.current_schema().await {
                args.push(format!("--schema={sc}"));
            }
            let r = self.exec_pg_restore(&runner, &args, db_file).await?;
            if !r.ok {
                return Err(BackupError::plain(format!(
                    "pg_restore failed: {}",
                    truncate300(&r.stderr)
                )));
            }
            return Ok(());
        }
        if !name.ends_with(".pg.ndjson.gz") {
            return Err(coded(
                "backup_incompatible",
                format!(
                    "unsupported PostgreSQL backup file: {}",
                    db_file
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
            ));
        }
        restore_pg_logical_ndjson_gz(&self.store, db_file).await
    }
}

fn restore_param(v: &Value, data_type: &str) -> Option<String> {
    match v {
        Value::Null => None,
        _ if data_type == "json" || data_type == "jsonb" => Some(v.to_string()),
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(crate::jscompat_local::js_number_string(n)),
        Value::Array(a) => Some(pg_array_literal(a)),
        Value::Object(o) => {
            if data_type == "bytea" && o.get("type").and_then(Value::as_str) == Some("Buffer") {
                let bytes: Vec<u8> = o
                    .get("data")
                    .and_then(Value::as_array)
                    .map(|d| {
                        d.iter()
                            .filter_map(|x| x.as_u64())
                            .map(|x| x as u8)
                            .collect()
                    })
                    .unwrap_or_default();
                return Some(format!("\\x{}", hex::encode(bytes)));
            }
            Some(v.to_string())
        }
    }
}

fn pg_array_literal(a: &[Value]) -> String {
    let mut out = String::from("{");
    for (i, v) in a.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match v {
            Value::Null => out.push_str("NULL"),
            Value::Array(inner) => out.push_str(&pg_array_literal(inner)),
            other => {
                let s = match other {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => crate::jscompat_local::js_number_string(n),
                    Value::Bool(b) => b.to_string(),
                    o => o.to_string(),
                };
                out.push('"');
                out.push_str(&s.replace('\\', "\\\\").replace('"', "\\\""));
                out.push('"');
            }
        }
    }
    out.push('}');
    out
}

fn incompatible_pool_policy() -> BackupError {
    coded("backup_incompatible", "备份中的分组池推理速度策略无效")
}

// pg_restore commits its own transaction. Check the COPY stream before --clean.
async fn check_pool_copy(reader: impl tokio::io::AsyncBufRead + Unpin) -> Result<()> {
    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await? {
        if line.starts_with("INSERT INTO ") {
            return Err(coded("backup_incompatible", "分组池备份必须使用 COPY 格式"));
        }
        if !line.starts_with("COPY ") {
            continue;
        }
        let columns = line
            .strip_suffix(") FROM stdin;")
            .and_then(|s| s.rsplit_once(" ("))
            .ok_or_else(incompatible_pool_policy)?
            .1;
        let index = |name| {
            columns
                .split(',')
                .position(|c| c.trim().trim_matches('"') == name)
        };
        let tier = index("service_tier_policy");
        let scope = index("provider_scope");
        loop {
            let row = lines
                .next_line()
                .await?
                .ok_or_else(incompatible_pool_policy)?;
            if row == r"\." {
                break;
            }
            if let Some(tier) = tier {
                let field = |i| row.split('\t').nth(i).unwrap_or_default();
                if !valid_stored_service_tier_policy(
                    scope.map(field).unwrap_or_default(),
                    field(tier),
                ) {
                    return Err(incompatible_pool_policy());
                }
            }
        }
    }
    Ok(())
}

async fn insert_restore_rows(
    tx: &tokio_postgres::Transaction<'_>,
    table: &str,
    cols: &[String],
    rows: &[Value],
    deferred_jump: &mut Vec<(Value, Value)>,
    live: &std::collections::HashMap<String, Vec<(String, String)>>,
) -> Result<()> {
    let Some(live_cols) = live.get(table) else {
        return Ok(());
    };
    let type_of = |c: &str| {
        live_cols
            .iter()
            .find(|(n, _)| n == c)
            .map(|(_, t)| t.as_str())
    };
    let active: Vec<&String> = cols.iter().filter(|c| type_of(c).is_some()).collect();
    if rows.is_empty() || active.is_empty() {
        return Ok(());
    }
    if table == "scheduler_pools" && active.iter().any(|c| c.as_str() == "service_tier_policy") {
        let has_scope = active.iter().any(|c| c.as_str() == "provider_scope");
        for row in rows {
            let scope = row
                .get("provider_scope")
                .and_then(Value::as_str)
                .filter(|_| has_scope);
            let policy = row.get("service_tier_policy").and_then(Value::as_str);
            if !valid_stored_service_tier_policy(
                scope.unwrap_or_default(),
                policy.unwrap_or_default(),
            ) {
                return Err(incompatible_pool_policy());
            }
        }
    }
    let batch = (30_000 / active.len().max(1)).clamp(1, 200);
    let is_cluster = table == "cluster_nodes"
        && active.iter().any(|c| *c == "jump_node_id")
        && active.iter().any(|c| *c == "id");
    let col_list = active
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    for chunk in rows.chunks(batch) {
        let mut params: Vec<Option<String>> = Vec::new();
        let mut tuples: Vec<String> = Vec::new();
        let mut idx = 1;
        for row in chunk {
            if is_cluster {
                if let Some(j) = row.get("jump_node_id").filter(|v| !v.is_null()) {
                    deferred_jump.push((j.clone(), row.get("id").cloned().unwrap_or(Value::Null)));
                }
            }
            let mut ph = Vec::new();
            for c in &active {
                let ty = type_of(c).unwrap_or("text");
                ph.push(format!("${idx}::text::{}", cast_name(ty)));
                idx += 1;
                let raw = if is_cluster && c.as_str() == "jump_node_id" {
                    Value::Null
                } else {
                    row.get(c.as_str()).cloned().unwrap_or(Value::Null)
                };
                params.push(restore_param(&raw, ty));
            }
            tuples.push(format!("({})", ph.join(", ")));
        }
        let sql = format!(
            "INSERT INTO \"{table}\" ({col_list}) VALUES {} ON CONFLICT DO NOTHING",
            tuples.join(", ")
        );
        let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        tx.execute(sql.as_str(), &refs).await?;
    }
    Ok(())
}

/// Cast text-bound restore params to the column's exact `format_type` in PG.
fn cast_name(data_type: &str) -> &str {
    data_type
}

pub async fn restore_pg_logical_ndjson_gz(store: &Store, db_file: &Path) -> Result<()> {
    use std::collections::HashMap;
    let mut c = store.db().heavy().await?;
    let tx = c.transaction().await?;
    tx.batch_execute("SET LOCAL lock_timeout = '30s'; SET LOCAL synchronous_commit = off; SET LOCAL statement_timeout = 0")
        .await?;
    // Unresolved request holds are restored as they were, not admitted again (migration 067).
    tx.batch_execute("SET LOCAL vm2api.restore = 'on'").await?;
    let live_tables: Vec<String> = tx
        .query(TABLES_SQL, &[])
        .await?
        .iter()
        .map(|r| r.get::<_, String>(0))
        .filter(|t| ident_ok(t))
        .collect();
    let live_set: std::collections::HashSet<&str> =
        live_tables.iter().map(String::as_str).collect();
    let mut live_cols: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for r in tx
        .query(
            "SELECT c.table_name::text, c.column_name::text, c.data_type::text,
             format_type(a.atttypid, a.atttypmod)
      FROM information_schema.columns c
      JOIN pg_catalog.pg_attribute a
        ON a.attrelid = format('%I.%I', c.table_schema, c.table_name)::regclass
       AND a.attname = c.column_name
      WHERE c.table_schema = current_schema()
        AND c.table_name <> 'schema_migrations'
      ORDER BY c.table_name, c.ordinal_position",
            &[],
        )
        .await?
    {
        let (t, col, dt, ft): (String, String, String, String) =
            (r.get(0), r.get(1), r.get(2), r.get(3));
        let dt = match dt.as_str() {
            "json" | "jsonb" | "bytea" => dt,
            _ => ft,
        };
        if !live_set.contains(t.as_str()) || !ident_ok(&col) {
            continue;
        }
        live_cols.entry(t).or_default().push((col, dt));
    }
    if !live_tables.is_empty() {
        tx.batch_execute(&format!(
            "TRUNCATE TABLE {} RESTART IDENTITY CASCADE",
            live_tables
                .iter()
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .await?;
    }
    let file = tokio::fs::File::open(db_file).await?;
    let dec = async_gunzip(file);
    let mut lines = tokio::io::BufReader::new(dec).lines();
    let mut table_cols: HashMap<String, Vec<String>> = HashMap::new();
    let mut table_rows: Vec<(String, Vec<Value>)> = Vec::new();
    let mut deferred: Vec<(Value, Value)> = Vec::new();
    let mut streaming = false;
    while let Some(line) = lines.next_line().await? {
        if line.is_empty() {
            continue;
        }
        let rec: Value = serde_json::from_str(&line)
            .map_err(|e| BackupError::plain(format!("invalid snapshot line: {e}")))?;
        match rec.get("type").and_then(Value::as_str) {
            Some("meta")
                if rec.get("fk_ordered") == Some(&Value::Bool(true))
                    && rec.get("tables").is_some_and(Value::is_array) =>
            {
                streaming = true;
            }
            Some("table") => {
                let Some(name) = rec
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| ident_ok(n))
                else {
                    continue;
                };
                let cols: Vec<String> = rec
                    .get("columns")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|c| c.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                table_cols.insert(name.to_owned(), cols);
                if !streaming && !table_rows.iter().any(|(t, _)| t == name) {
                    table_rows.push((name.to_owned(), Vec::new()));
                }
            }
            Some("rows") => {
                let Some(rows) = rec
                    .get("rows")
                    .and_then(Value::as_array)
                    .filter(|r| !r.is_empty())
                else {
                    continue;
                };
                let table = rec.get("table").and_then(Value::as_str).unwrap_or("");
                if table == "schema_migrations" || !live_set.contains(table) {
                    continue;
                }
                if streaming {
                    let cols = table_cols.get(table).cloned().unwrap_or_default();
                    insert_restore_rows(&tx, table, &cols, rows, &mut deferred, &live_cols).await?;
                } else {
                    match table_rows.iter_mut().find(|(t, _)| t == table) {
                        Some((_, list)) => list.extend(rows.iter().cloned()),
                        None => table_rows.push((table.to_owned(), rows.clone())),
                    }
                }
            }
            _ => {}
        }
    }
    if !streaming {
        let tables: Vec<String> = table_cols
            .keys()
            .filter(|t| t.as_str() != "schema_migrations" && live_set.contains(t.as_str()))
            .cloned()
            .collect();
        let mut tables = tables;
        tables.sort();
        let ordered = order_tables_by_fk(tx.client(), &tables).await?;
        for t in ordered {
            let rows = table_rows
                .iter()
                .find(|(n, _)| *n == t)
                .map(|(_, r)| r.clone())
                .unwrap_or_default();
            let cols = table_cols.get(&t).cloned().unwrap_or_default();
            insert_restore_rows(&tx, &t, &cols, &rows, &mut deferred, &live_cols).await?;
        }
    }
    if live_set.contains("cluster_nodes") {
        for (jump, id) in &deferred {
            let j = restore_param(jump, "text");
            let i = restore_param(id, "text");
            tx.execute(
                "UPDATE \"cluster_nodes\" SET \"jump_node_id\" = $1::text WHERE \"id\"::text = $2::text",
                &[&j, &i],
            )
            .await?;
        }
    }
    let seqs = tx
        .query(
            "SELECT
        table_name::text,
        column_name::text,
        pg_get_serial_sequence(format('%I.%I', table_schema, table_name), column_name) AS seq_name
      FROM information_schema.columns
      WHERE table_schema = current_schema()
        AND column_default LIKE 'nextval(%'",
            &[],
        )
        .await?;
    for r in seqs {
        let (t, col, seq): (String, String, Option<String>) = (r.get(0), r.get(1), r.get(2));
        let Some(seq) = seq else { continue };
        if !ident_ok(&t) || !ident_ok(&col) {
            continue;
        }
        let row = tx
            .query_one(
                &format!(
                    "SELECT MAX(\"{col}\")::text AS max_id, COUNT(*)::bigint AS cnt FROM \"{t}\""
                ),
                &[],
            )
            .await?;
        let max: Option<String> = row.get(0);
        let cnt: i64 = row.get(1);
        if cnt > 0 {
            let n = max
                .and_then(|m| m.parse::<f64>().ok())
                .unwrap_or(1.0)
                .max(1.0) as i64;
            tx.execute(
                "SELECT setval($1::text::regclass, $2::bigint, true)",
                &[&seq, &n],
            )
            .await?;
        } else {
            tx.execute("SELECT setval($1::text::regclass, 1, false)", &[&seq])
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

fn async_gunzip(file: tokio::fs::File) -> impl tokio::io::AsyncRead + Unpin {
    let (mut w, r) = tokio::io::duplex(1 << 20);
    let std_file = file.try_into_std();
    tokio::task::spawn_blocking(move || {
        let Ok(f) = std_file else { return };
        let mut dec = flate2::read::MultiGzDecoder::new(std::io::BufReader::new(f));
        let rt = tokio::runtime::Handle::current();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = match std::io::Read::read(&mut dec, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            if rt.block_on(w.write_all(&buf[..n])).is_err() {
                break;
            }
        }
        let _ = rt.block_on(w.shutdown());
    });
    r
}

#[cfg(test)]
mod tests;
