use crate::{Result, Store, StoreError};
use gateway_store::{InUse, RequestOwnerState, request_owner_state};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Release,
    Used,
}

impl Decision {
    fn label(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Used => "used",
        }
    }
}

const PAGE_SIZE: i64 = 30;
const UNCERTAIN_MIN_AGE: &str = "interval '30 minutes'";
const CANDIDATE: &str = "h.dispatch_intent_at IS NOT NULL AND h.prepare_until IS NULL
                        AND h.terminal_delta IS NULL AND h.recover_after IS NULL";

pub async fn list(store: &Store, key: Option<&str>, offset: i64, summary: bool) -> Result<Value> {
    let mut db = InUse::new(store.db().heavy().await?);
    let tx = db.transaction().await?;
    tx.batch_execute(
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY;
                      SET LOCAL statement_timeout='3s'",
    )
    .await?;
    let rows = tx
        .query(
            &format!(
                "SELECT h.owner_id, count(*),
                        count(*) FILTER (WHERE h.dispatch_intent_at + {UNCERTAIN_MIN_AGE} <= statement_timestamp())
                FROM request_quota_holds h
                JOIN api_keys k ON k.id=h.api_key_id AND k.deleted_at IS NULL
                WHERE {CANDIDATE} AND ($1::text IS NULL OR h.api_key_id=$1) GROUP BY h.owner_id"
            ),
            &[&key],
        )
        .await?;
    let mut exited = Vec::new();
    let mut unknown = Vec::new();
    let mut pending = 0_i64;
    let mut uncertain = 0_i64;
    let mut uncertain_ready = 0_i64;
    for row in rows {
        let owner: Option<String> = row.get(0);
        let count: i64 = row.get(1);
        match request_owner_state(owner.as_deref()) {
            RequestOwnerState::Running => continue,
            RequestOwnerState::Exited => {
                pending += count;
                exited.push(owner);
            }
            RequestOwnerState::Unknown => {
                uncertain += count;
                uncertain_ready += row.get::<_, i64>(2);
                unknown.push(owner.unwrap_or_default());
            }
        }
    }
    let mut items = Vec::new();
    if !summary && offset < pending + uncertain {
        let rows = tx.query(&format!("WITH page AS MATERIALIZED (
            SELECT h.op_id,h.api_key_id,k.name,h.request_id,h.dispatch_intent_at, COALESCE(h.owner_id=ANY($1::text[]),false) AS exited
            FROM request_quota_holds h JOIN api_keys k ON k.id=h.api_key_id AND k.deleted_at IS NULL
            WHERE {CANDIDATE}
              AND (h.owner_id=ANY($1::text[]) OR COALESCE(h.owner_id,'')=ANY($2::text[]))
              AND ($3::text IS NULL OR h.api_key_id=$3)
            ORDER BY exited DESC,h.dispatch_intent_at,h.op_id LIMIT $4 OFFSET $5)
            SELECT p.op_id,p.api_key_id,p.name,p.request_id,
                   to_char(p.dispatch_intent_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
                   p.exited,u.model,u.vm_id,
                   GREATEST(0,ceil(extract(epoch FROM p.dispatch_intent_at + {UNCERTAIN_MIN_AGE} - clock_timestamp())))::bigint
              FROM page p
              LEFT JOIN usage_logs u ON u.request_id=p.request_id AND u.api_key_id=p.api_key_id
             ORDER BY p.exited DESC,p.dispatch_intent_at,p.op_id"),
            &[&exited,&unknown,&key,&PAGE_SIZE,&offset]).await?;
        for row in rows {
            let exited = row.get::<_, bool>(5);
            let wait_seconds = row.get::<_, i64>(8);
            items.push(json!({
                "op_id":row.get::<_,&str>(0), "api_key_id":row.get::<_,&str>(1),
                "key_name":row.get::<_,Option<&str>>(2),"request_id":row.get::<_,&str>(3),
                "dispatched_at":row.get::<_,&str>(4),
                "state":if exited { "pending" } else { "uncertain" },
                "uncertain_resolvable":!exited && wait_seconds == 0,
                "wait_seconds":if exited { 0 } else { wait_seconds },
                "model":row.get::<_,Option<&str>>(6),"slot":row.get::<_,Option<&str>>(7)
            }));
        }
    }
    let budget = if let Some(id) = key {
        tx.query_opt("SELECT COALESCE(quota_requests,0), COALESCE(quota_requests_used,0),
               (SELECT count(*) FROM request_quota_holds WHERE api_key_id=k.id)
               FROM api_keys k WHERE k.id=$1 AND k.deleted_at IS NULL", &[&id]).await?.map(|r| {
            json!({"limit":r.get::<_,i64>(0),"used":r.get::<_,i64>(1),"held":r.get::<_,i64>(2)})
        })
    } else {
        None
    };
    tx.commit().await?;
    drop(db.release());
    Ok(
        json!({"ok":true,"pending":pending,"uncertain":uncertain,"uncertain_ready":uncertain_ready,
            "items":items,"page_size":PAGE_SIZE,"budget":budget}),
    )
}

#[derive(PartialEq, Eq)]
pub enum Resolution {
    Applied,
    Replayed,
    Conflict,
}

pub async fn resolve(
    store: &Store,
    op: &str,
    choice: Decision,
    allow_uncertain: bool,
    actor: &str,
    actor_id: Option<&str>,
) -> Result<Resolution> {
    let mut db = InUse::new(store.db().write().await?);
    let tx = db.transaction().await?;
    tx.batch_execute("SET LOCAL synchronous_commit=on; SET LOCAL lock_timeout='1s'; SET LOCAL statement_timeout='3s'").await?;
    let result = resolve_locked(
        &tx,
        op,
        choice,
        allow_uncertain,
        actor,
        actor_id,
        &store.now_iso(),
    )
    .await?;
    if result == Resolution::Applied {
        tx.commit().await?;
        store.cache().on_tables_mutated(&["api_keys"]);
    } else {
        tx.rollback().await?;
    }
    drop(db.release());
    Ok(result)
}

async fn resolve_locked(
    tx: &tokio_postgres::Transaction<'_>,
    op: &str,
    choice: Decision,
    allow_uncertain: bool,
    actor: &str,
    actor_id: Option<&str>,
    now: &str,
) -> Result<Resolution> {
    let decision = choice.label();
    let row = tx
        .query_opt(
            &format!(
                "SELECT api_key_id,owner_id,dispatch_intent_at + {UNCERTAIN_MIN_AGE} <= clock_timestamp() FROM request_quota_holds h
        WHERE h.op_id=$1 AND {CANDIDATE} FOR UPDATE"
            ),
            &[&op],
        )
        .await?;
    let Some(row) = row else {
        let replay = tx
            .query_opt(
                "SELECT 1 FROM request_quota_reconciliation WHERE op_id=$1 AND decision=$2",
                &[&op, &decision],
            )
            .await?;
        return Ok(if replay.is_some() {
            Resolution::Replayed
        } else {
            Resolution::Conflict
        });
    };
    match request_owner_state(row.get(1)) {
        RequestOwnerState::Exited => {}
        RequestOwnerState::Unknown if allow_uncertain && row.get::<_, bool>(2) => {}
        _ => return Ok(Resolution::Conflict),
    }
    let key: &str = row.get(0);
    if tx
        .query_opt("SELECT 1 FROM billing_applied_ops WHERE op_id=$1", &[&op])
        .await?
        .is_some()
    {
        return Ok(Resolution::Conflict);
    }
    if choice == Decision::Used {
        tx.execute(
            "INSERT INTO billing_applied_ops(op_id,api_key_id,applied_at) VALUES($1,$2,$3)",
            &[&op, &key, &now],
        )
        .await?;
        let updated = tx.query_opt("UPDATE api_keys SET requests=COALESCE(requests,0)+1,
            quota_requests_used=COALESCE(quota_requests_used,0)+1,
            status=CASE WHEN status='active' AND quota_requests>0 AND COALESCE(quota_requests_used,0)+1>=quota_requests
                THEN 'quota_exhausted' ELSE status END, updated_at=$2
            WHERE id=$1 AND deleted_at IS NULL RETURNING id", &[&key,&now]).await?;
        if updated.is_none() {
            return Ok(Resolution::Conflict);
        }
    } else if tx
        .query_opt(
            "SELECT 1 FROM api_keys WHERE id=$1 AND deleted_at IS NULL FOR SHARE",
            &[&key],
        )
        .await?
        .is_none()
    {
        return Ok(Resolution::Conflict);
    }
    let written = tx.execute("WITH removed AS (
        DELETE FROM request_quota_holds WHERE op_id=$1
        RETURNING op_id,api_key_id,request_id,dispatch_intent_at)
        INSERT INTO request_quota_reconciliation(op_id,api_key_id,request_id,dispatched_at,decision,actor,actor_id)
        SELECT op_id,api_key_id,request_id,dispatch_intent_at,$2,$3,$4 FROM removed", &[&op,&decision,&actor,&actor_id]).await?;
    if written != 1 {
        return Err(StoreError::Invalid("missing reconciliation receipt".into()));
    }
    Ok(Resolution::Applied)
}
