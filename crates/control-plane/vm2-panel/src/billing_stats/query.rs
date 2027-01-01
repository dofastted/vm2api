use super::*;

const PROMPT_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
const TOTAL_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
const VALID_ISO_TS_SQL: &str = "(created_at IS NOT NULL AND LENGTH(created_at) >= 19 AND created_at >= '0000-01-01T00:00:00' AND created_at < '9999-12-31T23:59:59Z' AND SUBSTR(created_at, 5, 1) = '-' AND SUBSTR(created_at, 8, 1) = '-' AND SUBSTR(created_at, 11, 1) = 'T')";
const VALID_ISO_TS_BUCKET: &str = "(LENGTH(bucket) = 16 AND bucket >= '0000-01-01T00:00' AND bucket < '9999-12-31T23:59' AND SUBSTR(bucket, 5, 1) = '-' AND SUBSTR(bucket, 8, 1) = '-' AND SUBSTR(bucket, 11, 1) = 'T')";
const FABLE_PRED_SQL: &str =
    "LOWER(COALESCE(NULLIF(TRIM(upstream_model), ''), TRIM(model), '')) LIKE '%fable%'";
const LIFETIME_ACCOUNT_SQL: &str = "COALESCE(NULLIF(usage_account_id, ''),
  NULLIF(NULLIF(COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, '')), COALESCE(vm_id, '')), '—'))";
const GEMINI_USAGE_VIA_LIST_SQL: &str = "('craggemini', 'gemini_api_key', 'gemini-images')";

fn unpriced_pred() -> String {
    format!("pricing_model = 'unpriced' AND ({TOTAL_TOKENS_SQL}) > 0")
}

fn canonical_vm_id_sql(vm: &str, via: &str) -> String {
    format!(
        "CASE WHEN LOWER(COALESCE({via}, '')) IN {GEMINI_USAGE_VIA_LIST_SQL} AND NULLIF({vm}, '') IS NOT NULL AND {vm} NOT LIKE 'gemini:%' THEN 'gemini:' || {vm} ELSE NULLIF({vm}, '') END"
    )
}

fn ignored() -> String {
    vm2_core::errors::class::ignored_error_sql_list()
}

fn error_pred() -> String {
    format!(
        "(status >= 400 OR (error_code IS NOT NULL AND error_code != '' AND error_code NOT IN ({})))",
        ignored()
    )
}

fn success_pred() -> String {
    format!(
        "(status < 400 AND (error_code IS NULL OR error_code = '' OR error_code IN ({})))",
        ignored()
    )
}

fn sla_ok_pred() -> String {
    format!(
        "(status = 429 OR (error_code IS NOT NULL AND error_code != '' AND error_code IN ({})))",
        vm2_core::errors::class::sla_ok_error_sql_list()
    )
}

pub fn sla_success_pred() -> String {
    format!("({} OR {})", success_pred(), sla_ok_pred())
}

pub fn sla_error_pred() -> String {
    format!("({} AND NOT ({}))", error_pred(), sla_ok_pred())
}

#[derive(Default, Debug, Clone)]
pub struct Params(pub Vec<Option<String>>);

impl Params {
    fn add(&mut self, v: impl Into<String>) -> String {
        self.0.push(Some(v.into()));
        format!("${}", self.0.len())
    }
    fn add_opt(&mut self, v: Option<String>) -> String {
        self.0.push(v);
        format!("${}", self.0.len())
    }
}

#[derive(Debug, Clone)]
pub struct Query {
    pub sql: String,
    pub params: Params,
    pub want_fable: bool,
}

struct WindowJoins {
    ctes: Vec<String>,
    joins: Vec<String>,
    w5_expr: String,
    w7_expr: String,
    wf_expr: Option<String>,
    want_fable: bool,
    boundary_instants_ms: Vec<i64>,
}

fn pg_opt_text_array(items: &[Option<String>]) -> String {
    let mut out = String::with_capacity(items.len() * 16 + 2);
    out.push('{');
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        match item {
            None => out.push_str("NULL"),
            Some(s) => {
                out.push('"');
                for ch in s.chars() {
                    if ch == '\\' || ch == '"' {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out.push('"');
            }
        }
    }
    out.push('}');
    out
}

fn values_cte(
    name: &str,
    cols: &[&str],
    rows: &[Vec<Option<String>>],
    p: &mut Params,
) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let col_phs: Vec<String> = (0..cols.len())
        .map(|col_idx| {
            let col_vals: Vec<Option<String>> = rows
                .iter()
                .map(|row| row.get(col_idx).cloned().flatten())
                .collect();
            let ph = p.add(pg_opt_text_array(&col_vals));
            format!("CAST({ph} AS TEXT[])")
        })
        .collect();
    Some(format!(
        "{name}({}) AS MATERIALIZED (SELECT * FROM unnest({}))",
        cols.join(", "),
        col_phs.join(", ")
    ))
}

fn aligned_window_joins(
    windows: &[Value],
    five_h_start: &str,
    seven_d_start: &str,
    now: i64,
    p: &mut Params,
) -> WindowJoins {
    let five_ms = parse_iso(five_h_start).unwrap_or(0);
    let seven_ms = parse_iso(seven_d_start).unwrap_or(0);
    let mut exact: Vec<Vec<Option<String>>> = Vec::new();
    let mut exact_seen = std::collections::HashSet::new();
    let mut acc_rules: Vec<Vec<Option<String>>> = Vec::new();
    let mut acc_seen = std::collections::HashSet::new();
    let mut vm_rules: Vec<Vec<Option<String>>> = Vec::new();
    let mut vm_seen = std::collections::HashSet::new();
    let mut boundary = Vec::new();
    let (mut c5, mut c7, mut cf) = (false, false, false);
    for w in windows {
        let w5_ms = extra_window_since(w.get("reset_5h"), WINDOW_5H_MS, now).unwrap_or(five_ms);
        let w7_ms = extra_window_since(w.get("reset_7d"), WINDOW_7D_MS, now).unwrap_or(seven_ms);
        let wf_ms = if w.get("reset_7d_oi").is_some_and(truthy) {
            Some(extra_window_since(w.get("reset_7d_oi"), WINDOW_7D_MS, now).unwrap_or(seven_ms))
        } else {
            None
        };
        let (w5, w7, wf) = (iso(w5_ms), iso(w7_ms), wf_ms.map(iso));
        boundary.push(w5_ms);
        boundary.push(w7_ms);
        if let Some(f) = wf_ms {
            boundary.push(f);
        }
        if w5 != five_h_start {
            c5 = true;
        }
        if w7 != seven_d_start {
            c7 = true;
        }
        if wf.is_some() {
            cf = true;
        }
        let acc = win_str(w, "account_id");
        let vm = win_str(w, "vm_id");
        if exact_seen.insert(format!("{acc}\0{vm}")) {
            exact.push(vec![
                Some(acc.clone()),
                Some(vm.clone()),
                Some(w5.clone()),
                Some(w7.clone()),
                wf.clone(),
            ]);
        }
        if !acc.is_empty() && acc_seen.insert(acc.clone()) {
            acc_rules.push(vec![
                Some(acc.clone()),
                Some(w5.clone()),
                Some(w7.clone()),
                wf.clone(),
            ]);
        }
        if !vm.is_empty() && vm_seen.insert(vm.clone()) {
            vm_rules.push(vec![Some(vm), Some(w5), Some(w7), wf]);
        }
    }
    if !c5 && !c7 && !cf {
        let w5 = format!("CAST({} AS TEXT)", p.add(five_h_start));
        let w7 = format!("CAST({} AS TEXT)", p.add(seven_d_start));
        return WindowJoins {
            ctes: vec![],
            joins: vec![],
            w5_expr: w5,
            w7_expr: w7,
            wf_expr: None,
            want_fable: false,
            boundary_instants_ms: boundary,
        };
    }
    let mut ctes = Vec::new();
    let mut joins = Vec::new();
    let exact_cte = values_cte("win_exact", &["acc", "vm", "w5", "w7", "wf"], &exact, p);
    if let Some(c) = &exact_cte {
        ctes.push(c.clone());
        joins.push(
            "LEFT JOIN win_exact we ON we.acc = base.account_id AND we.vm = COALESCE(base.vm_id, '')"
                .to_owned(),
        );
    }
    let acc_cte = values_cte("win_acc", &["acc", "w5", "w7", "wf"], &acc_rules, p);
    if let Some(c) = &acc_cte {
        ctes.push(c.clone());
        joins.push("LEFT JOIN win_acc wa ON wa.acc = base.account_id".to_owned());
    }
    let vm_cte = values_cte("win_vm", &["vm", "w5", "w7", "wf"], &vm_rules, p);
    if let Some(c) = &vm_cte {
        ctes.push(c.clone());
        joins.push("LEFT JOIN win_vm wv ON wv.vm = base.vm_id".to_owned());
    }
    let w5_fb = format!("CAST({} AS TEXT)", p.add(five_h_start));
    let w7_fb = format!("CAST({} AS TEXT)", p.add(seven_d_start));
    let pick = |e: &str, a: &str, v: &str, fb: &str| -> String {
        let mut parts = Vec::new();
        if exact_cte.is_some() {
            parts.push(e.to_owned());
        }
        if acc_cte.is_some() {
            parts.push(a.to_owned());
        }
        if vm_cte.is_some() {
            parts.push(v.to_owned());
        }
        parts.push(fb.to_owned());
        format!("COALESCE({})", parts.join(", "))
    };
    let w5_expr = pick("we.w5", "wa.w5", "wv.w5", &w5_fb);
    let w7_expr = pick("we.w7", "wa.w7", "wv.w7", &w7_fb);
    let mut branches = Vec::new();
    if exact_cte.is_some() {
        branches.push("WHEN we.w5 IS NOT NULL THEN we.wf");
    }
    if acc_cte.is_some() {
        branches.push("WHEN wa.w5 IS NOT NULL THEN wa.wf");
    }
    if vm_cte.is_some() {
        branches.push("WHEN wv.w5 IS NOT NULL THEN wv.wf");
    }
    WindowJoins {
        ctes,
        joins,
        w5_expr,
        w7_expr,
        wf_expr: cf.then(|| format!("CASE {} ELSE CAST(NULL AS TEXT) END", branches.join(" "))),
        want_fable: cf,
        boundary_instants_ms: boundary,
    }
}

fn bucket_columns(prefix: &str, f: &str, clamp: bool, sum_req: bool) -> String {
    let num = |c: &str| {
        if clamp {
            format!("GREATEST({c}, 0)")
        } else {
            c.to_owned()
        }
    };
    let req = if sum_req {
        format!("COALESCE(SUM(req_count) FILTER (WHERE {f}), 0)")
    } else {
        format!("COUNT(*) FILTER (WHERE {f})")
    };
    format!(
        "
      {req} AS {prefix}_requests,
      COALESCE(SUM(is_success) FILTER (WHERE {f}), 0) AS {prefix}_success,
      COALESCE(SUM(is_error) FILTER (WHERE {f}), 0) AS {prefix}_errors,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_input_tokens,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_output_tokens,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_cache_read_tokens,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_cache_creation_tokens,
      COALESCE(SUM(prompt_tokens) FILTER (WHERE {f}), 0) AS {prefix}_prompt_tokens,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_input_cost,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_output_cost,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_cache_read_cost,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_cache_creation_cost,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_total_cost,
      COALESCE(SUM(is_unpriced) FILTER (WHERE {f}), 0) AS {prefix}_unpriced",
        num("input_tokens"),
        num("output_tokens"),
        num("cache_read_tokens"),
        num("cache_creation_tokens"),
        num("input_cost"),
        num("output_cost"),
        num("cache_read_cost"),
        num("cache_creation_cost"),
        num("total_cost"),
    )
}

fn fable_cols(sum_req: bool) -> String {
    let req = if sum_req {
        "COALESCE(SUM(req_count) FILTER (WHERE in_wf), 0)"
    } else {
        "COUNT(*) FILTER (WHERE in_wf)"
    };
    format!(
        ",
      {req} AS wf_requests,
      COALESCE(SUM(GREATEST(input_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_input_tokens,
      COALESCE(SUM(GREATEST(output_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_output_tokens,
      COALESCE(SUM(GREATEST(cache_read_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_cache_read_tokens,
      COALESCE(SUM(GREATEST(cache_creation_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_cache_creation_tokens,
      COALESCE(SUM(GREATEST(total_cost, 0)) FILTER (WHERE in_wf), 0) AS wf_total_cost,
      COALESCE(SUM(is_unpriced) FILTER (WHERE in_wf), 0) AS wf_unpriced"
    )
}

pub struct Bounds<'a> {
    pub windows: &'a [Value],
    pub today_start: &'a str,
    pub five_h_start: &'a str,
    pub seven_d_start: &'a str,
    pub now: i64,
    pub slot_accounts: &'a [(String, String)],
    pub cut: bool,
}

impl Bounds<'_> {
    fn aligned(&self) -> bool {
        !self.windows.is_empty()
    }
}

/// Fold slot-keyed `usage_logs` onto current accounts for window attribution only, preserving lifetime identity.
struct Fold {
    cte: String,
    join: String,
    acc: String,
}

fn slot_fold(slots: &[(String, String)], p: &mut Params) -> Option<Fold> {
    let mut seen = std::collections::HashSet::new();
    let rows: Vec<Vec<Option<String>>> = slots
        .iter()
        .filter(|(vm, acc)| !vm.is_empty() && !acc.is_empty() && vm != acc)
        .filter(|(vm, _)| seen.insert(vm.clone()))
        .map(|(vm, acc)| vec![Some(vm.clone()), Some(acc.clone())])
        .collect();
    let cte = values_cte("slot_acct", &["vm", "acc"], &rows, p)?;
    let hit = "fa.acc IS NOT NULL AND base.account_id = base.vm_id";
    Some(Fold {
        cte,
        join: "\n        LEFT JOIN slot_acct fa ON fa.vm = base.vm_id".to_owned(),
        acc: format!("(CASE WHEN {hit} THEN fa.acc ELSE base.account_id END)"),
    })
}

fn scoped_head(fold: Option<&Fold>, win_join: &str) -> (String, String) {
    match fold {
        None => (
            "base.account_id,\n          base.vm_id,\n          base.lifetime_account_id,"
                .to_owned(),
            win_join.to_owned(),
        ),
        Some(f) => (
            format!(
                "{} AS account_id,\n          base.vm_id,\n          base.lifetime_account_id,",
                f.acc
            ),
            format!("{}{}", f.join, win_join.replace("base.account_id", &f.acc)),
        ),
    }
}

pub fn rollup_query(b: &Bounds<'_>) -> Query {
    let aligned = b.aligned();
    let mut p = Params::default();
    let win = if aligned {
        let mut cte_p = Params::default();
        let mut w = aligned_window_joins(
            b.windows,
            b.five_h_start,
            b.seven_d_start,
            b.now,
            &mut cte_p,
        );
        let n_cte = cte_p.0.len() - 2;
        let fb5 = cte_p.0[n_cte].clone();
        let fb7 = cte_p.0[n_cte + 1].clone();
        p.0.extend(cte_p.0[..n_cte].iter().cloned());
        let today_ph = p.add(b.today_start);
        let w5_ph = p.add_opt(fb5);
        let w7_ph = p.add_opt(fb7);
        w.w5_expr = renumber_tail(&w.w5_expr, n_cte + 1, &w5_ph);
        w.w7_expr = renumber_tail(&w.w7_expr, n_cte + 2, &w7_ph);
        (w, today_ph)
    } else {
        let today_ph = p.add(b.today_start);
        let w5 = format!("CAST({} AS TEXT)", p.add(b.five_h_start));
        let w7 = format!("CAST({} AS TEXT)", p.add(b.seven_d_start));
        (
            WindowJoins {
                ctes: vec![],
                joins: vec![],
                w5_expr: w5,
                w7_expr: w7,
                wf_expr: None,
                want_fable: false,
                boundary_instants_ms: vec![],
            },
            today_ph,
        )
    };
    let (win, today_ph) = win;
    let want_fable = aligned && win.want_fable;
    let fable = if want_fable {
        fable_cols(false)
    } else {
        String::new()
    };
    let fold = slot_fold(b.slot_accounts, &mut p);
    let mut all_ctes = win.ctes.clone();
    if let Some(f) = &fold {
        all_ctes.push(f.cte.clone());
    }
    let win_cte = if all_ctes.is_empty() {
        String::new()
    } else {
        format!("{},\n      ", all_ctes.join(",\n      "))
    };
    let win_join = if win.joins.is_empty() {
        String::new()
    } else {
        format!("\n        {}", win.joins.join("\n        "))
    };
    let (scoped_ids, win_join) = scoped_head(fold.as_ref(), &win_join);
    let fable_base = if want_fable {
        format!("CASE WHEN {FABLE_PRED_SQL} THEN 1 ELSE 0 END AS is_fable,")
    } else {
        String::new()
    };
    let in_wf = if want_fable {
        format!(
            ",\n          (base.valid_ts = 1 AND base.is_fable = 1 AND ({wf}) IS NOT NULL AND base.created_at >= ({wf})) AS in_wf",
            wf = win.wf_expr.clone().unwrap_or_default()
        )
    } else {
        String::new()
    };
    let sql = format!(
        "
      WITH {win_cte}base AS (
        SELECT
          COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, ''), vm_id, '—') AS account_id,
          {vm} AS vm_id,
          {LIFETIME_ACCOUNT_SQL} AS lifetime_account_id,
          created_at,
          CASE WHEN {VALID_ISO_TS_SQL} THEN 1 ELSE 0 END AS valid_ts,
          CASE WHEN {ok} THEN 1 ELSE 0 END AS is_success,
          CASE WHEN {err} THEN 1 ELSE 0 END AS is_error,
          CASE WHEN {unp} THEN 1 ELSE 0 END AS is_unpriced,
          {fable_base}
          COALESCE(input_tokens, 0) AS input_tokens,
          COALESCE(output_tokens, 0) AS output_tokens,
          COALESCE(cache_read_tokens, 0) AS cache_read_tokens,
          COALESCE(cache_creation_tokens, 0) AS cache_creation_tokens,
          ({PROMPT_TOKENS_SQL}) AS prompt_tokens,
          COALESCE(input_cost, 0) AS input_cost,
          COALESCE(output_cost, 0) AS output_cost,
          COALESCE(cache_read_cost, 0) AS cache_read_cost,
          COALESCE(cache_creation_cost, 0) AS cache_creation_cost,
          COALESCE(actual_cost, 0) AS total_cost
        FROM usage_logs
      ),
      scoped AS MATERIALIZED (
        SELECT
          {scoped_ids}
          base.is_success,
          base.is_error,
          base.is_unpriced,
          base.input_tokens,
          base.output_tokens,
          base.cache_read_tokens,
          base.cache_creation_tokens,
          base.prompt_tokens,
          base.input_cost,
          base.output_cost,
          base.cache_read_cost,
          base.cache_creation_cost,
          base.total_cost,
          (base.valid_ts = 1 AND base.created_at >= CAST({today_ph} AS TEXT)) AS in_today,
          (base.valid_ts = 1 AND base.created_at >= ({w5})) AS in_w5,
          (base.valid_ts = 1 AND base.created_at >= ({w7})) AS in_w7{in_wf}
        FROM base{win_join}
      )
      SELECT
        account_id,
        vm_id,
        lifetime_account_id,
        COUNT(*) AS all_requests,
        SUM(is_success) AS all_success,
        SUM(is_error) AS all_errors,
        COALESCE(SUM(input_tokens), 0) AS all_input_tokens,
        COALESCE(SUM(output_tokens), 0) AS all_output_tokens,
        COALESCE(SUM(cache_read_tokens), 0) AS all_cache_read_tokens,
        COALESCE(SUM(cache_creation_tokens), 0) AS all_cache_creation_tokens,
        COALESCE(SUM(prompt_tokens), 0) AS all_prompt_tokens,
        COALESCE(SUM(input_cost), 0) AS all_input_cost,
        COALESCE(SUM(output_cost), 0) AS all_output_cost,
        COALESCE(SUM(cache_read_cost), 0) AS all_cache_read_cost,
        COALESCE(SUM(cache_creation_cost), 0) AS all_cache_creation_cost,
        COALESCE(SUM(total_cost), 0) AS all_total_cost,
        COALESCE(SUM(is_unpriced), 0) AS all_unpriced,
        {cols_today},
        {cols_w5},
        {cols_w7}{fable}
      FROM scoped
      GROUP BY account_id, vm_id, lifetime_account_id
      ORDER BY all_total_cost DESC
    ",
        vm = canonical_vm_id_sql("vm_id", "via"),
        ok = sla_success_pred(),
        err = sla_error_pred(),
        unp = unpriced_pred(),
        w5 = win.w5_expr,
        w7 = win.w7_expr,
        cols_today = bucket_columns("today", "in_today", false, false),
        cols_w5 = bucket_columns("w5", "in_w5", aligned, false),
        cols_w7 = bucket_columns("w7", "in_w7", aligned, false),
    );
    Query {
        sql,
        params: p,
        want_fable,
    }
}

fn renumber_tail(expr: &str, old: usize, new_ph: &str) -> String {
    let old_ph = format!("CAST(${old} AS TEXT)");
    match expr.rfind(&old_ph) {
        Some(i) => format!(
            "{}CAST({new_ph} AS TEXT){}",
            &expr[..i],
            &expr[i + old_ph.len()..]
        ),
        None => expr.to_owned(),
    }
}

const SPLIT_KEY_ANTI_JOIN: &str = "NOT EXISTS (SELECT 1 FROM split_keys k WHERE k.k_bucket = r.bucket_start AND k.k_acc = r.account_id AND k.k_vm = r.vm_id AND k.k_life = r.lifetime_account_id AND k.k_fable = r.is_fable)";

/// Must match `aggregator.rs`'s `ins_hourly_accounts` key expressions 1:1.
fn split_key_match_sql() -> String {
    format!(
        "EXISTS (SELECT 1 FROM split_keys k WHERE k.k_bucket = sh.bucket_start \
         AND k.k_acc = COALESCE(NULLIF(u.final_account_id, ''), NULLIF(u.account_id, ''), u.vm_id, '—') \
         AND k.k_vm = COALESCE({}, '') \
         AND k.k_life = COALESCE({LIFETIME_ACCOUNT_SQL}, '') \
         AND k.k_fable = CASE WHEN {FABLE_PRED_SQL} THEN 1 ELSE 0 END)",
        canonical_vm_id_sql("u.vm_id", "u.via")
    )
}

struct SplitPlan<'a> {
    split_hours: Option<String>,
    negative: bool,
    sealed_ts: &'a str,
    unpruned_ts: Option<&'a str>,
    win_join: &'a str,
    bounds: [Option<&'a str>; 4],
}

fn split_ctes(s: &SplitPlan<'_>) -> Vec<String> {
    let hour_iso =
        |e: &str| format!("to_char({e} AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')");
    let mut scope = Vec::new();
    let mut keep = Vec::new();
    if let Some(h) = &s.split_hours {
        scope.push(format!("r.bucket_start = ANY({h}::timestamptz[])"));
        let inside = |e: &str| format!("(({e}) > base.lo_iso AND ({e}) < base.hi_iso)");
        let [today, w5, w7, wf] = s.bounds;
        let mut any: Vec<String> = [today, w5, w7].into_iter().flatten().map(&inside).collect();
        if let Some(wf) = wf {
            any.push(format!("(base.k_fable = 1 AND {})", inside(wf)));
        }
        keep.push(format!("({})", any.join(" OR ")));
    }
    if s.negative {
        let mut c = vec![
            "has_negative = 1".to_owned(),
            format!("bucket_start < {}", s.sealed_ts),
        ];
        if let Some(u) = s.unpruned_ts {
            c.push(format!("bucket_start >= {u}"));
        }
        scope.push(format!(
            "({})",
            c.iter()
                .map(|x| format!("r.{x}"))
                .collect::<Vec<_>>()
                .join(" AND ")
        ));
        keep.push(format!(
            "({})",
            c.iter()
                .map(|x| format!("base.{x}"))
                .collect::<Vec<_>>()
                .join(" AND ")
        ));
    }
    let keys = format!(
        "split_keys(k_bucket, k_acc, k_vm, k_life, k_fable) AS MATERIALIZED (
        SELECT DISTINCT base.bucket_start, base.k_acc, base.k_vm, base.k_life, base.k_fable
        FROM (
          SELECT
            r.bucket_start,
            r.has_negative,
            r.account_id,
            NULLIF(r.vm_id, '') AS vm_id,
            r.account_id AS k_acc,
            r.vm_id AS k_vm,
            r.lifetime_account_id AS k_life,
            r.is_fable AS k_fable,
            {} AS lo_iso,
            {} AS hi_iso
          FROM usage_dashboard_hourly_accounts r
          WHERE {}
        ) base{}
        WHERE {}
      )",
        hour_iso("r.bucket_start"),
        hour_iso("(r.bucket_start + INTERVAL '1 hour')"),
        scope.join(" OR "),
        s.win_join,
        keep.join(" OR ")
    );
    let hours = format!(
        "split_hours(bucket_start, lo_iso, hi_iso, vm_ids) AS MATERIALIZED (
        SELECT k.k_bucket, {}, {}, array_agg(DISTINCT v.vm)
        FROM split_keys k
        CROSS JOIN LATERAL (VALUES (k.k_vm), (CASE WHEN k.k_vm LIKE 'gemini:%' THEN substr(k.k_vm, 8) END)) v(vm)
        WHERE v.vm IS NOT NULL AND v.vm <> ''
        GROUP BY k.k_bucket
      )",
        hour_iso("k.k_bucket"),
        hour_iso("(k.k_bucket + INTERVAL '1 hour')"),
    );
    let novm = format!(
        "split_hours_novm(bucket_start, lo_iso, hi_iso) AS MATERIALIZED (
        SELECT DISTINCT k.k_bucket, {}, {}
        FROM split_keys k
        WHERE k.k_vm = ''
      )",
        hour_iso("k.k_bucket"),
        hour_iso("(k.k_bucket + INTERVAL '1 hour')"),
    );
    vec![keys, hours, novm]
}

/// Preserves pre-prune sealed hourly buckets in `accounts[]`/`total` while counting only unpruned
/// rows in `lifetime_accounts` so `account_lifetime_usage_archive` is never double-counted.
pub fn agg_rollup_query(
    b: &Bounds<'_>,
    sealed_hour_ms: i64,
    pruned_through_ms: Option<i64>,
) -> Option<Query> {
    let unpruned_hour = pruned_through_ms.map(ceil_hour);
    let aligned = b.aligned();
    let mut p = Params::default();
    let win = if aligned {
        aligned_window_joins(b.windows, b.five_h_start, b.seven_d_start, b.now, &mut p)
    } else {
        let w5 = format!("CAST({} AS TEXT)", p.add(b.five_h_start));
        let w7 = format!("CAST({} AS TEXT)", p.add(b.seven_d_start));
        WindowJoins {
            ctes: vec![],
            joins: vec![],
            w5_expr: w5,
            w7_expr: w7,
            wf_expr: None,
            want_fable: false,
            boundary_instants_ms: vec![],
        }
    };
    let want_fable = aligned && win.want_fable;
    let min_rollup = unpruned_hour.unwrap_or(i64::MIN);
    let mut split: Vec<i64> = Vec::new();
    let mut candidates: Vec<Option<i64>> = vec![
        parse_iso(b.today_start),
        parse_iso(b.five_h_start),
        parse_iso(b.seven_d_start),
    ];
    candidates.extend(win.boundary_instants_ms.iter().map(|m| Some(*m)));
    for ms in candidates.into_iter().flatten() {
        if ms.rem_euclid(ROLLUP_HOUR_MS) == 0 {
            continue;
        }
        let h = ms.div_euclid(ROLLUP_HOUR_MS) * ROLLUP_HOUR_MS;
        if h >= min_rollup && h < sealed_hour_ms && !split.contains(&h) {
            split.push(h);
        }
    }
    split.sort_unstable();
    let split_isos: Vec<String> = split.iter().map(|h| iso(*h)).collect();
    let sealed_iso = iso(sealed_hour_ms);
    let unpruned_iso = unpruned_hour.map(iso);
    let head_upper_iso = unpruned_hour.map(|u| iso(u.min(sealed_hour_ms)));
    let sealed_ts = format!("{}::timestamptz", p.add(sealed_iso.clone()));
    let sealed_text = format!("{}::text", p.add(sealed_iso));
    let unpruned_ts = unpruned_iso.map(|u| format!("{}::timestamptz", p.add(u)));
    let head_upper_text = head_upper_iso.map(|u| format!("{}::text", p.add(u)));
    let today_text = format!("CAST({} AS TEXT)", p.add(b.today_start));
    let need_split = aligned || !split_isos.is_empty();
    let mut ctes = win.ctes.clone();
    let fold = slot_fold(b.slot_accounts, &mut p);
    if let Some(f) = &fold {
        ctes.push(f.cte.clone());
    }
    let win_join = if win.joins.is_empty() {
        String::new()
    } else {
        format!("\n        {}", win.joins.join("\n        "))
    };
    let (scoped_ids, win_join) = scoped_head(fold.as_ref(), &win_join);
    if need_split {
        ctes.extend(split_ctes(&SplitPlan {
            split_hours: (!split_isos.is_empty()).then(|| p.add(pg_text_array(&split_isos))),
            negative: aligned,
            sealed_ts: &sealed_ts,
            unpruned_ts: unpruned_ts.as_deref(),
            win_join: &win_join,
            bounds: [
                Some(today_text.as_str()),
                Some(win.w5_expr.as_str()),
                Some(win.w7_expr.as_str()),
                win.wf_expr.as_deref(),
            ],
        }));
    }
    let mut rollup_conds = vec![format!("r.bucket_start < {sealed_ts}")];
    if need_split {
        rollup_conds.push(SPLIT_KEY_ANTI_JOIN.to_owned());
    }
    let fable_raw = if want_fable {
        format!("CASE WHEN {FABLE_PRED_SQL} THEN 1 ELSE 0 END AS is_fable,")
    } else {
        String::new()
    };
    let raw_select = |where_sql: &str, in_all: bool, in_lifetime: bool| -> String {
        format!(
            "
        SELECT
          COALESCE(NULLIF(u.final_account_id, ''), NULLIF(u.account_id, ''), u.vm_id, '—') AS account_id,
          {vm} AS vm_id,
          {LIFETIME_ACCOUNT_SQL} AS lifetime_account_id,
          u.created_at,
          CASE WHEN {VALID_ISO_TS_SQL} THEN 1 ELSE 0 END AS valid_ts,
          {in_all_sql} AS in_all,
          {in_life_sql} AS in_lifetime,
          1::bigint AS req_count,
          CASE WHEN {ok} THEN 1::bigint ELSE 0::bigint END AS is_success,
          CASE WHEN {err} THEN 1::bigint ELSE 0::bigint END AS is_error,
          CASE WHEN {unp} THEN 1::bigint ELSE 0::bigint END AS is_unpriced,
          {fable_raw}
          COALESCE(u.input_tokens, 0)::bigint AS input_tokens,
          COALESCE(u.output_tokens, 0)::bigint AS output_tokens,
          COALESCE(u.cache_read_tokens, 0)::bigint AS cache_read_tokens,
          COALESCE(u.cache_creation_tokens, 0)::bigint AS cache_creation_tokens,
          ({PROMPT_TOKENS_SQL})::bigint AS prompt_tokens,
          COALESCE(u.input_cost, 0)::double precision AS input_cost,
          COALESCE(u.output_cost, 0)::double precision AS output_cost,
          COALESCE(u.cache_read_cost, 0)::double precision AS cache_read_cost,
          COALESCE(u.cache_creation_cost, 0)::double precision AS cache_creation_cost,
          COALESCE(u.actual_cost, 0)::double precision AS total_cost
        FROM usage_logs u
        WHERE {where_sql}",
            vm = canonical_vm_id_sql("u.vm_id", "u.via"),
            in_all_sql = if in_all { "TRUE" } else { "FALSE" },
            in_life_sql = if in_lifetime { "TRUE" } else { "FALSE" },
            ok = sla_success_pred(),
            err = sla_error_pred(),
            unp = unpriced_pred(),
        )
    };
    let rollup_in_lifetime = match &unpruned_ts {
        Some(u) => format!("(r.bucket_start >= {u})"),
        None => "TRUE".to_owned(),
    };
    let mut branches = vec![format!(
        "
        SELECT
          r.account_id,
          NULLIF(r.vm_id, '') AS vm_id,
          NULLIF(r.lifetime_account_id, '') AS lifetime_account_id,
          to_char(r.bucket_start AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS created_at,
          1 AS valid_ts,
          TRUE AS in_all,
          {rollup_in_lifetime} AS in_lifetime,
          r.total_requests::bigint AS req_count,
          r.sla_success::bigint AS is_success,
          r.sla_errors::bigint AS is_error,
          r.unpriced::bigint AS is_unpriced,
          {}
          r.input_tokens::bigint AS input_tokens,
          r.output_tokens::bigint AS output_tokens,
          r.cache_read_tokens::bigint AS cache_read_tokens,
          r.cache_creation_tokens::bigint AS cache_creation_tokens,
          r.prompt_tokens::bigint AS prompt_tokens,
          r.input_cost::double precision AS input_cost,
          r.output_cost::double precision AS output_cost,
          r.cache_read_cost::double precision AS cache_read_cost,
          r.cache_creation_cost::double precision AS cache_creation_cost,
          r.total_cost::double precision AS total_cost
        FROM usage_dashboard_hourly_accounts r
        WHERE {}",
        if want_fable { "r.is_fable::int AS is_fable," } else { "" },
        rollup_conds.join(" AND ")
    )];
    if need_split {
        let key_match = split_key_match_sql();
        for (from, vm_pred) in [
            ("split_hours sh", "u.vm_id = ANY(sh.vm_ids)"),
            ("split_hours_novm sh", "(u.vm_id IS NULL OR u.vm_id = '')"),
        ] {
            branches.push(format!(
                "
        SELECT s.*
        FROM {from}
        CROSS JOIN LATERAL ({}
        ) s",
                raw_select(
                    &format!(
                        "u.created_at >= sh.lo_iso AND u.created_at < sh.hi_iso AND {vm_pred} AND {key_match}"
                    ),
                    true,
                    true,
                )
            ));
        }
    }
    branches.push(raw_select(
        &format!("u.created_at >= {sealed_text}"),
        true,
        true,
    ));
    if b.cut {
        let unpruned = unpruned_hour
            .map(|u| format!(" AND u.created_at >= {}::text", p.add(iso(u))))
            .unwrap_or_default();
        branches.push(raw_select(
            &format!("u.first_day AND u.created_at < {sealed_text}{unpruned}"),
            true,
            true,
        ));
    }
    if let Some(u) = &head_upper_text {
        branches.push(raw_select(&format!("u.created_at < {u}"), false, true));
    }
    let fable = if want_fable {
        fable_cols(true)
    } else {
        String::new()
    };
    let cte_prefix = if ctes.is_empty() {
        String::new()
    } else {
        format!("{},\n      ", ctes.join(",\n      "))
    };
    let in_wf = if want_fable {
        format!(
            ",\n          (base.in_all AND base.valid_ts = 1 AND base.is_fable = 1 AND ({wf}) IS NOT NULL AND base.created_at >= ({wf})) AS in_wf",
            wf = win.wf_expr.clone().unwrap_or_default()
        )
    } else {
        String::new()
    };
    let sql = format!(
        "
      WITH {cte_prefix}base AS ({}
      ),
      scoped AS MATERIALIZED (
        SELECT
          {scoped_ids}
          base.in_all,
          base.in_lifetime,
          base.req_count,
          base.is_success,
          base.is_error,
          base.is_unpriced,
          base.input_tokens,
          base.output_tokens,
          base.cache_read_tokens,
          base.cache_creation_tokens,
          base.prompt_tokens,
          base.input_cost,
          base.output_cost,
          base.cache_read_cost,
          base.cache_creation_cost,
          base.total_cost,
          (base.in_all AND base.valid_ts = 1 AND base.created_at >= {today_text}) AS in_today,
          (base.in_all AND base.valid_ts = 1 AND base.created_at >= ({w5})) AS in_w5,
          (base.in_all AND base.valid_ts = 1 AND base.created_at >= ({w7})) AS in_w7{in_wf}
        FROM base{win_join}
      )
      SELECT
        account_id,
        vm_id,
        lifetime_account_id,
        COALESCE(SUM(req_count) FILTER (WHERE in_all), 0) AS all_requests,
        COALESCE(SUM(is_success) FILTER (WHERE in_all), 0) AS all_success,
        COALESCE(SUM(is_error) FILTER (WHERE in_all), 0) AS all_errors,
        COALESCE(SUM(input_tokens) FILTER (WHERE in_all), 0) AS all_input_tokens,
        COALESCE(SUM(output_tokens) FILTER (WHERE in_all), 0) AS all_output_tokens,
        COALESCE(SUM(cache_read_tokens) FILTER (WHERE in_all), 0) AS all_cache_read_tokens,
        COALESCE(SUM(cache_creation_tokens) FILTER (WHERE in_all), 0) AS all_cache_creation_tokens,
        COALESCE(SUM(prompt_tokens) FILTER (WHERE in_all), 0) AS all_prompt_tokens,
        COALESCE(SUM(input_cost) FILTER (WHERE in_all), 0) AS all_input_cost,
        COALESCE(SUM(output_cost) FILTER (WHERE in_all), 0) AS all_output_cost,
        COALESCE(SUM(cache_read_cost) FILTER (WHERE in_all), 0) AS all_cache_read_cost,
        COALESCE(SUM(cache_creation_cost) FILTER (WHERE in_all), 0) AS all_cache_creation_cost,
        COALESCE(SUM(total_cost) FILTER (WHERE in_all), 0) AS all_total_cost,
        COALESCE(SUM(is_unpriced) FILTER (WHERE in_all), 0) AS all_unpriced,
        COALESCE(SUM(req_count) FILTER (WHERE in_lifetime), 0) AS lifetime_requests,
        COALESCE(SUM(total_cost) FILTER (WHERE in_lifetime), 0) AS lifetime_total_cost,
        COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens) FILTER (WHERE in_lifetime), 0) AS lifetime_total_tokens,
        {cols_today},
        {cols_w5},
        {cols_w7}{fable}
      FROM scoped
      GROUP BY account_id, vm_id, lifetime_account_id
      ORDER BY all_total_cost DESC
    ",
        branches.join("\n        UNION ALL"),
        w5 = win.w5_expr,
        w7 = win.w7_expr,
        cols_today = bucket_columns("today", "in_today", false, true),
        cols_w5 = bucket_columns("w5", "in_w5", aligned, true),
        cols_w7 = bucket_columns("w7", "in_w7", aligned, true),
    );
    Some(Query {
        sql,
        params: p,
        want_fable,
    })
}

pub fn select_query(b: &Bounds<'_>, state: Option<&crate::aggregator::RollupState>) -> Query {
    state
        .filter(|s| s.ready)
        .and_then(|s| {
            s.sealed_hour_ms
                .and_then(|h| agg_rollup_query(b, h, s.pruned_through_ms))
        })
        .unwrap_or_else(|| rollup_query(b))
}

fn ceil_hour(ms: i64) -> i64 {
    let q = ms.div_euclid(ROLLUP_HOUR_MS);
    if ms.rem_euclid(ROLLUP_HOUR_MS) == 0 {
        q * ROLLUP_HOUR_MS
    } else {
        (q + 1) * ROLLUP_HOUR_MS
    }
}

fn pg_text_array(items: &[String]) -> String {
    let inner: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("{{{}}}", inner.join(","))
}

/// Re-anchor truncated minute buckets with `:00Z` before `::timestamptz` so PG `TimeZone` never shifts slots.
pub fn health_query(now: i64, slots: i64, slot_min: i64) -> (Query, i64, i64) {
    let slot_ms = slot_min * 60_000;
    let start = now - slots * slot_ms;
    let mut p = Params::default();
    let a = p.add(slots.to_string());
    let b = p.add(start.to_string());
    let c = p.add(slot_ms.to_string());
    let d = p.add(iso(start));
    let e = p.add(iso(now));
    let ok = sla_success_pred();
    let err = sla_error_pred();
    let sql = format!(
        "
      WITH minute_buckets AS (
        SELECT
          SUBSTR(created_at, 1, 16) AS bucket,
          final_account_id,
          account_id,
          vm_id,
          via,
          SUM(CASE WHEN {ok} THEN 1 ELSE 0 END) AS success,
          SUM(CASE WHEN {err} THEN 1 ELSE 0 END) AS errors
        FROM usage_logs
        WHERE created_at >= {d} AND created_at <= {e}
          AND (({ok}) OR ({err}))
        GROUP BY 1, 2, 3, 4, 5
      )
      SELECT
        COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, ''), vm_id, '—') AS account_id,
        {vm} AS vm_id,
        LEAST(CAST({a} AS INTEGER) - 1, GREATEST(0, FLOOR(((EXTRACT(EPOCH FROM (bucket || ':00Z')::timestamptz) * 1000.0) - CAST({b} AS DOUBLE PRECISION)) / CAST({c} AS DOUBLE PRECISION))::int)) AS slot_idx,
        SUM(success) AS success,
        SUM(errors) AS errors
      FROM minute_buckets
      WHERE {VALID_ISO_TS_BUCKET}
      GROUP BY 1, 2, 3
    ",
        vm = canonical_vm_id_sql("vm_id", "via"),
    );
    (
        Query {
            sql,
            params: p,
            want_fable: false,
        },
        slot_ms,
        start,
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerCut {
    pub vm: String,
    pub since_ms: i64,
}

fn first_day_end_ms(since_ms: i64) -> i64 {
    ceil_hour(since_ms + 24 * ROLLUP_HOUR_MS)
}

fn started_since_sql(alias: &str, since: &str, day_end: &str) -> String {
    format!(
        "{alias}created_at >= {since} AND ({alias}created_at >= {day_end} \
         OR {alias}image_billing_snapshot IS NOT NULL \
         OR {alias}created_at::timestamptz - GREATEST(COALESCE({alias}duration_ms, 0), 0) * INTERVAL '1 millisecond' \
         >= ({since})::timestamptz)"
    )
}

pub(crate) fn started_since_cond(since_ms: i64, first: usize) -> (String, [String; 2]) {
    (
        started_since_sql("", &format!("${first}"), &format!("${}", first + 1)),
        [iso(since_ms), iso(first_day_end_ms(since_ms))],
    )
}

/// Hourly rollups cannot split by tenant: read the first day post-transfer from `usage_logs`, and where
/// pruned skip earlier hours rather than attributing them to the wrong tenant.
pub(super) fn cut_query(mut q: Query, cuts: &[OwnerCut], pruned_through_ms: Option<i64>) -> Query {
    let p = &mut q.params;
    let mut col = |f: &dyn Fn(&OwnerCut) -> String| {
        let items: Vec<String> = cuts.iter().map(f).collect();
        format!("CAST({} AS TEXT[])", p.add(pg_text_array(&items)))
    };
    let vms = col(&|c| c.vm.clone());
    let since = col(&|c| iso(c.since_ms));
    let day_end = col(&|c| iso(first_day_end_ms(c.since_ms)));
    let hour = col(&|c| iso(ceil_hour(c.since_ms)));
    let pruned_hours = pruned_through_ms
        .map(|m| {
            format!(
                " OR (r.bucket_start >= c.whole_hour AND r.bucket_start < {}::timestamptz)",
                p.add(iso(ceil_hour(m)))
            )
        })
        .unwrap_or_default();
    let ctes = format!(
        "WITH owner_cut AS MATERIALIZED (
        SELECT c.vm, c.since, c.day_end,
          CASE WHEN c.vm LIKE 'gemini:%' THEN substr(c.vm, 8) ELSE c.vm END AS raw_vm,
          GREATEST(c.hour::timestamptz,
            date_trunc('hour', l.last::timestamptz AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' + INTERVAL '1 hour') AS whole_hour
        FROM unnest({vms}, {since}, {day_end}, {hour}) c(vm, since, day_end, hour)
        CROSS JOIN LATERAL (SELECT NULLIF(MAX(last_used_at), '') AS last FROM credential_lifecycles
          WHERE slot_id = c.vm AND end_reason = 'owner_changed') l
      ),
      usage_logs AS NOT MATERIALIZED (
        SELECT u.*, u.created_at < c.day_end AS first_day
        FROM owner_cut c
        JOIN usage_logs u ON u.vm_id = ANY(ARRAY[c.vm, c.raw_vm]) AND {canonical} = c.vm AND {started}
      ),
      usage_dashboard_hourly_accounts AS MATERIALIZED (
        SELECT r.*
        FROM owner_cut c
        JOIN usage_dashboard_hourly_accounts r ON r.vm_id = c.vm
          AND (r.bucket_start >= c.day_end::timestamptz{pruned_hours})
      ),
      ",
        canonical = canonical_vm_id_sql("u.vm_id", "u.via"),
        started = started_since_sql("u.", "c.since", "c.day_end"),
    );
    q.sql = q.sql.replacen("WITH ", &ctes, 1);
    q
}

pub fn text_bound_sql(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + 64);
    let mut i = 0;
    let mut last = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let mut end = i + 2;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            out.push_str(&sql[last..end]);
            out.push_str("::text");
            last = end;
            i = end;
        } else {
            i += 1;
        }
    }
    out.push_str(&sql[last..]);
    out
}

#[cfg(test)]
mod tests;
