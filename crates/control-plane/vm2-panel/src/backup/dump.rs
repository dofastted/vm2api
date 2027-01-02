use super::*;

impl BackupService {
    pub(super) async fn exec_pg_dump(
        &self,
        runner: &PgRunner,
        dump_args: &[String],
        out_file: &Path,
    ) -> Result<ChildOut> {
        match runner {
            PgRunner::Docker { container, .. } => {
                let (uri, pw) = build_docker_pg_uri(&self.dsn);
                let mut args: Vec<String> = vec!["exec".into()];
                if pw.is_some() {
                    args.extend(["-e".into(), "PGPASSWORD".into()]);
                }
                args.push(container.clone());
                args.push("pg_dump".into());
                args.extend(dump_args.iter().cloned());
                args.push(uri);
                let mut c = command(&self.tools, "docker", &args);
                if let Some(p) = pw {
                    c.env("PGPASSWORD", p);
                }
                let out = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode_0600()
                    .open(out_file)?;
                c.stdin(Stdio::null())
                    .stdout(Stdio::from(out))
                    .stderr(Stdio::piped());
                wait_child(c).await
            }
            PgRunner::Binary { bin, .. } => {
                let (uri, pw) = build_pg_tool_invocation(&self.dsn);
                let mut args: Vec<String> = dump_args.to_vec();
                args.push(format!("--file={}", out_file.to_string_lossy()));
                args.push(uri);
                let mut c = command(&self.tools, bin, &args);
                if let Some(p) = pw {
                    c.env("PGPASSWORD", p);
                }
                run_child(c).await
            }
        }
    }

    pub(super) async fn stage_vms_and_config(
        &self,
        tmp: &Path,
        includes: &mut Value,
        sha256s: &mut Map<String, Value>,
    ) {
        use std::os::unix::fs::PermissionsExt as _;
        let rate = self.tools.read_bytes_per_sec;
        let bump = |includes: &mut Value, key: &str| {
            if let Some(n) = includes.get(key).and_then(Value::as_i64) {
                includes[key] = json!(n + 1);
            }
        };
        if let Some(root) = &self.project_root {
            let vms = root.join("vms");
            if vms.is_dir() {
                let out = tmp.join("vms");
                let _ = tokio::fs::create_dir_all(&out).await;
                for f in sorted_names(&vms) {
                    if !f.ends_with(".json") {
                        continue;
                    }
                    let src = vms.join(&f);
                    if !src.is_file() {
                        continue;
                    }
                    if tokio::fs::copy(&src, out.join(&f)).await.is_err() {
                        continue;
                    }
                    let _ = tokio::fs::set_permissions(
                        out.join(&f),
                        std::fs::Permissions::from_mode(0o600),
                    )
                    .await;
                    if let Ok(h) = sha256_file(&src, rate).await {
                        sha256s.insert(format!("vms/{f}"), Value::String(h));
                        bump(includes, "vms");
                    }
                }
            }
        }
        if let Some(cfg) = &self.config_dir {
            if cfg.is_dir() {
                let out = tmp.join("config");
                let _ = tokio::fs::create_dir_all(&out).await;
                for f in sorted_names(cfg) {
                    if !f.ends_with(".json") {
                        continue;
                    }
                    let src = cfg.join(&f);
                    if !src.is_file() {
                        continue;
                    }
                    if tokio::fs::copy(&src, out.join(&f)).await.is_err() {
                        continue;
                    }
                    if let Ok(h) = sha256_file(&src, rate).await {
                        sha256s.insert(format!("config/{f}"), Value::String(h));
                        bump(includes, "config");
                    }
                }
            }
        }
    }
}

pub async fn dump_pg_logical_ndjson_gz(store: &Store, out_file: &Path, now_ms: i64) -> Result<()> {
    use std::io::Write as _;
    if let Some(dir) = out_file.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(out_file)?
    };
    let mut gz =
        flate2::write::GzEncoder::new(std::io::BufWriter::new(file), flate2::Compression::new(6));
    let mut c = store.db().heavy().await?;
    let tx = c
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    let tables: Vec<String> = tx
        .query(TABLES_SQL, &[])
        .await?
        .iter()
        .map(|r| r.get::<_, String>(0))
        .filter(|t| ident_ok(t))
        .collect();
    let ordered = order_tables_by_fk(tx.client(), &tables).await?;
    let meta = json!({
        "type": "meta",
        "engine": "postgres",
        "format": "pg_logical_ndjson_gz",
        "fk_ordered": true,
        "tables": ordered,
        "created_at": iso_from_ms(now_ms),
    });
    writeln!(gz, "{}", meta)?;
    for table in &ordered {
        let cols: Vec<String> = tx
            .query(
                "SELECT column_name::text FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = $1 ORDER BY ordinal_position",
                &[table],
            )
            .await?
            .iter()
            .map(|r| r.get::<_, String>(0))
            .collect();
        writeln!(
            gz,
            "{}",
            json!({ "type": "table", "name": table, "columns": cols })
        )?;
        tx.batch_execute(&format!(
            "DECLARE \"vm2api_dump_cur\" NO SCROLL CURSOR FOR SELECT * FROM \"{table}\""
        ))
        .await?;
        loop {
            let rows = tx.query("FETCH 1000 FROM \"vm2api_dump_cur\"", &[]).await?;
            if rows.is_empty() {
                break;
            }
            let out: Vec<Value> = rows.iter().map(crate::pgrow::row_json).collect();
            writeln!(
                gz,
                "{}",
                json!({ "type": "rows", "table": table, "rows": out })
            )?;
            if rows.len() < 1000 {
                break;
            }
            tokio::task::yield_now().await;
        }
        tx.batch_execute("CLOSE \"vm2api_dump_cur\"").await?;
    }
    tx.commit().await?;
    let mut inner = gz.finish()?;
    inner.flush()?;
    Ok(())
}
