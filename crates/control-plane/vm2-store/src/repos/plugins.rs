//! Built-in plugin persistence (`plugins`, `plugin_slot_states`, `plugin_runs` — PG migration `039`).

use super::{Committed, committed};
use crate::Store;
use crate::error::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;

pub const MAX_PLUGIN_RUNS_PER_PLUGIN: i64 = 168;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PluginRecord {
    pub id: String,
    pub enabled: bool,
    pub config: Value,
    pub last_run_at: Option<String>,
    pub last_run_summary: Option<Value>,
    pub updated_at: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PluginSlotStateRecord {
    pub plugin_id: String,
    pub vm_id: String,
    /// `'unknown' | 'normal' | 'degraded'`
    pub status: String,
    pub consecutive_degraded: i32,
    pub last_probe_at: Option<String>,
    /// `'normal' | 'degraded' | 'error'`
    pub last_probe_result: Option<String>,
    pub last_probe_detail: Option<String>,
    pub last_error: Option<String>,
    pub last_error_at: Option<String>,
    pub last_model: Option<String>,
    pub last_action: Option<String>,
    pub tried_proxies: Vec<String>,
    pub switches: Vec<Value>,
    /// `'passive' | 'audio_probe' | 'manual_recover'`
    pub detection_source: Option<String>,
    /// Structured last-observed signal payload (e.g. `safety_buffering_enabled`, `top_p`, `transport`).
    pub last_signals: Option<Value>,
    /// Whether the plugin has placed this slot into scheduling restriction (`openai_degraded`).
    pub restricted: bool,
    pub restricted_at: Option<String>,
    pub restricted_reason: Option<String>,
    pub updated_at: String,
}

impl PluginSlotStateRecord {
    pub fn decision_id(&self) -> Option<&str> {
        self.last_signals.as_ref()?.get("decision_id")?.as_str()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PluginRunRecord {
    pub id: String,
    pub plugin_id: String,
    pub trigger_kind: String,
    pub vm_id: Option<String>,
    pub started_at: String,
    pub finished_at: String,
    pub total: i32,
    pub normal_count: i32,
    pub degraded_count: i32,
    pub error_count: i32,
    pub switched_count: i32,
    pub summary: Value,
}

fn clean_status(raw: &str) -> String {
    match raw.trim() {
        "normal" => "normal".to_owned(),
        "degraded" => "degraded".to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn clean_opt_str(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn decode_plugin_row(row: &tokio_postgres::Row) -> PluginRecord {
    let config_raw: String = row.get(2);
    let summary_raw: Option<String> = row.get(4);
    PluginRecord {
        id: row.get(0),
        enabled: row.get(1),
        config: serde_json::from_str(&config_raw).unwrap_or_else(|_| Value::Object(Map::new())),
        last_run_at: row.get(3),
        last_run_summary: summary_raw.and_then(|s| serde_json::from_str(&s).ok()),
        updated_at: row.get(5),
    }
}

fn decode_slot_state_row(row: &tokio_postgres::Row) -> PluginSlotStateRecord {
    let tried_raw: String = row.get(11);
    let switches_raw: String = row.get(12);
    let last_signals_raw: Option<String> = row.get(15);
    PluginSlotStateRecord {
        plugin_id: row.get(0),
        vm_id: row.get(1),
        status: clean_status(row.get::<_, String>(2).as_str()),
        consecutive_degraded: row.get(3),
        last_probe_at: row.get(4),
        last_probe_result: row.get(5),
        last_probe_detail: row.get(6),
        last_error: row.get(7),
        last_error_at: row.get(8),
        last_model: row.get(9),
        last_action: row.get(10),
        tried_proxies: serde_json::from_str(&tried_raw).unwrap_or_default(),
        switches: serde_json::from_str(&switches_raw).unwrap_or_default(),
        updated_at: row.get(13),
        detection_source: row.get(14),
        last_signals: last_signals_raw.and_then(|s| serde_json::from_str(&s).ok()),
        restricted: row.get(16),
        restricted_at: row.get(17),
        restricted_reason: row.get(18),
    }
}

fn decode_run_row(row: &tokio_postgres::Row) -> PluginRunRecord {
    let summary_raw: String = row.get(11);
    PluginRunRecord {
        id: row.get(0),
        plugin_id: row.get(1),
        trigger_kind: row.get(2),
        vm_id: row.get(3),
        started_at: row.get(4),
        finished_at: row.get(5),
        total: row.get(6),
        normal_count: row.get(7),
        degraded_count: row.get(8),
        error_count: row.get(9),
        switched_count: row.get(10),
        summary: serde_json::from_str(&summary_raw).unwrap_or_else(|_| Value::Object(Map::new())),
    }
}

pub struct PluginsRepo {
    store: Store,
}

impl PluginsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    pub async fn get_plugin(&self, id: &str) -> Result<Option<PluginRecord>> {
        let id = id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT id, enabled, config_json, last_run_at, last_run_summary_json, updated_at \
                 FROM plugins WHERE id = $1",
                &[&id],
            )
            .await?;
        Ok(row.as_ref().map(decode_plugin_row))
    }

    pub async fn list_plugins(&self) -> Result<Vec<PluginRecord>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT id, enabled, config_json, last_run_at, last_run_summary_json, updated_at \
                 FROM plugins ORDER BY id ASC",
                &[],
            )
            .await?;
        Ok(rows.iter().map(decode_plugin_row).collect())
    }

    pub async fn upsert_plugin(&self, rec: &PluginRecord) -> Result<Committed<PluginRecord>> {
        let id = rec.id.trim().to_owned();
        let updated_at = if rec.updated_at.trim().is_empty() {
            self.store.now_iso()
        } else {
            rec.updated_at.trim().to_owned()
        };
        let config_val = if rec.config.is_object() {
            rec.config.clone()
        } else {
            Value::Object(Map::new())
        };
        let config_json = config_val.to_string();
        let last_run_at = clean_opt_str(rec.last_run_at.as_deref());
        let last_run_summary_json = rec.last_run_summary.as_ref().map(|v| v.to_string());

        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO plugins (id, enabled, config_json, last_run_at, last_run_summary_json, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (id) DO UPDATE SET \
               enabled = EXCLUDED.enabled, \
               config_json = EXCLUDED.config_json, \
               last_run_at = COALESCE(EXCLUDED.last_run_at, plugins.last_run_at), \
               last_run_summary_json = COALESCE(EXCLUDED.last_run_summary_json, plugins.last_run_summary_json), \
               updated_at = EXCLUDED.updated_at",
            &[
                &id,
                &rec.enabled,
                &config_json,
                &last_run_at,
                &last_run_summary_json,
                &updated_at,
            ],
        )
        .await?;

        let saved = PluginRecord {
            id,
            enabled: rec.enabled,
            config: config_val,
            last_run_at,
            last_run_summary: rec.last_run_summary.clone(),
            updated_at,
        };
        Ok(committed(saved, &["plugins"]))
    }

    pub async fn update_plugin_last_run(
        &self,
        id: &str,
        default_enabled: bool,
        default_config: &Value,
        last_run_at: &str,
        summary: &Value,
    ) -> Result<Committed<()>> {
        let id = id.trim();
        let updated_at = self.store.now_iso();
        let config_json = if default_config.is_object() {
            default_config.to_string()
        } else {
            "{}".to_owned()
        };
        let summary_json = summary.to_string();
        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO plugins (id, enabled, config_json, last_run_at, last_run_summary_json, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (id) DO UPDATE SET \
               last_run_at = EXCLUDED.last_run_at, \
               last_run_summary_json = EXCLUDED.last_run_summary_json, \
               updated_at = EXCLUDED.updated_at",
            &[
                &id,
                &default_enabled,
                &config_json,
                &last_run_at,
                &summary_json,
                &updated_at,
            ],
        )
        .await?;
        Ok(committed((), &["plugins"]))
    }

    pub async fn list_slot_states(&self, plugin_id: &str) -> Result<Vec<PluginSlotStateRecord>> {
        let plugin_id = plugin_id.trim();
        if plugin_id.is_empty() {
            return Ok(Vec::new());
        }
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT plugin_id, vm_id, status, consecutive_degraded, last_probe_at, \
                 last_probe_result, last_probe_detail, last_error, last_error_at, last_model, \
                 last_action, tried_proxies_json, switches_json, updated_at, \
                 detection_source, last_signals_json, restricted, restricted_at, restricted_reason \
                 FROM plugin_slot_states WHERE plugin_id = $1 ORDER BY vm_id ASC",
                &[&plugin_id],
            )
            .await?;
        Ok(rows.iter().map(decode_slot_state_row).collect())
    }

    pub async fn slot_state_map(
        &self,
        plugin_id: &str,
    ) -> Result<HashMap<String, PluginSlotStateRecord>> {
        let list = self.list_slot_states(plugin_id).await?;
        Ok(list.into_iter().map(|r| (r.vm_id.clone(), r)).collect())
    }

    pub async fn get_slot_state(
        &self,
        plugin_id: &str,
        vm_id: &str,
    ) -> Result<Option<PluginSlotStateRecord>> {
        let plugin_id = plugin_id.trim();
        let vm_id = vm_id.trim();
        if plugin_id.is_empty() || vm_id.is_empty() {
            return Ok(None);
        }
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT plugin_id, vm_id, status, consecutive_degraded, last_probe_at, \
                 last_probe_result, last_probe_detail, last_error, last_error_at, last_model, \
                 last_action, tried_proxies_json, switches_json, updated_at, \
                 detection_source, last_signals_json, restricted, restricted_at, restricted_reason \
                 FROM plugin_slot_states WHERE plugin_id = $1 AND vm_id = $2",
                &[&plugin_id, &vm_id],
            )
            .await?;
        Ok(row.as_ref().map(decode_slot_state_row))
    }

    pub async fn upsert_slot_state(
        &self,
        rec: &PluginSlotStateRecord,
    ) -> Result<Committed<PluginSlotStateRecord>> {
        self.write_slot_state(rec, false, None).await
    }

    /// A probe may overlap a manual recovery or an observation on another gateway.
    /// `None` expects the slot to still have no row.
    pub async fn save_probe_state(
        &self,
        rec: &PluginSlotStateRecord,
        expected: Option<&PluginSlotStateRecord>,
    ) -> Result<Committed<PluginSlotStateRecord>> {
        self.write_slot_state(rec, true, expected).await
    }

    async fn write_slot_state(
        &self,
        rec: &PluginSlotStateRecord,
        check_previous: bool,
        expected: Option<&PluginSlotStateRecord>,
    ) -> Result<Committed<PluginSlotStateRecord>> {
        let plugin_id = rec.plugin_id.trim().to_owned();
        let vm_id = rec.vm_id.trim().to_owned();
        let status = clean_status(&rec.status);
        let consecutive_degraded = rec.consecutive_degraded.max(0);
        let updated_at = if rec.updated_at.trim().is_empty() {
            self.store.now_iso()
        } else {
            rec.updated_at.trim().to_owned()
        };
        let last_probe_at = clean_opt_str(rec.last_probe_at.as_deref());
        let last_probe_result = clean_opt_str(rec.last_probe_result.as_deref());
        let last_probe_detail = clean_opt_str(rec.last_probe_detail.as_deref());
        let last_error = clean_opt_str(rec.last_error.as_deref());
        let last_error_at = clean_opt_str(rec.last_error_at.as_deref());
        let last_model = clean_opt_str(rec.last_model.as_deref());
        let last_action = clean_opt_str(rec.last_action.as_deref());
        let detection_source = clean_opt_str(rec.detection_source.as_deref());
        let last_signals_json = rec.last_signals.as_ref().map(|v| v.to_string());
        // An OK observed on a different gateway must not put back an older decision. The
        // revision also disambiguates probe conflicts with equal millisecond timestamps.
        let passive_ok = detection_source.as_deref() == Some("passive")
            && last_probe_result.as_deref() == Some("normal");
        let expected_decision = if passive_ok { Some(rec) } else { expected }
            .and_then(PluginSlotStateRecord::decision_id);
        let restricted = rec.restricted;
        let restricted_at = clean_opt_str(rec.restricted_at.as_deref());
        let restricted_reason = clean_opt_str(rec.restricted_reason.as_deref());
        let tried_proxies_json =
            serde_json::to_string(&rec.tried_proxies).unwrap_or_else(|_| "[]".to_owned());
        let switches_json =
            serde_json::to_string(&rec.switches).unwrap_or_else(|_| "[]".to_owned());

        let c = self.store.db().write().await?;
        let written = c.execute(
            "INSERT INTO plugin_slot_states ( \
               plugin_id, vm_id, status, consecutive_degraded, last_probe_at, last_probe_result, \
               last_probe_detail, last_error, last_error_at, last_model, last_action, \
               tried_proxies_json, switches_json, updated_at, \
               detection_source, last_signals_json, restricted, restricted_at, restricted_reason \
             ) SELECT \
               $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19 \
             WHERE NOT $20 OR $21::text IS NULL OR EXISTS ( \
               SELECT 1 FROM plugin_slot_states WHERE plugin_id = $1 AND vm_id = $2 \
             ) \
             ON CONFLICT (plugin_id, vm_id) DO UPDATE SET \
               status = EXCLUDED.status, \
               consecutive_degraded = EXCLUDED.consecutive_degraded, \
               last_probe_at = EXCLUDED.last_probe_at, \
               last_probe_result = EXCLUDED.last_probe_result, \
               last_probe_detail = EXCLUDED.last_probe_detail, \
               last_error = EXCLUDED.last_error, \
               last_error_at = EXCLUDED.last_error_at, \
               last_model = EXCLUDED.last_model, \
               last_action = EXCLUDED.last_action, \
               tried_proxies_json = EXCLUDED.tried_proxies_json, \
               switches_json = EXCLUDED.switches_json, \
               updated_at = EXCLUDED.updated_at, \
               detection_source = EXCLUDED.detection_source, \
               last_signals_json = EXCLUDED.last_signals_json, \
               restricted = EXCLUDED.restricted, \
               restricted_at = EXCLUDED.restricted_at, \
               restricted_reason = EXCLUDED.restricted_reason \
             WHERE (NOT $20 OR (plugin_slot_states.updated_at = $21 \
               AND plugin_slot_states.status = $22 AND plugin_slot_states.restricted = $23 \
               AND plugin_slot_states.consecutive_degraded = $24)) \
               AND (NOT $25 OR (CASE WHEN plugin_slot_states.last_signals_json IS JSON OBJECT \
                    THEN plugin_slot_states.last_signals_json::json ->> 'decision_id' END) \
                    IS NOT DISTINCT FROM $26::text)",
            &[
                &plugin_id,
                &vm_id,
                &status,
                &consecutive_degraded,
                &last_probe_at,
                &last_probe_result,
                &last_probe_detail,
                &last_error,
                &last_error_at,
                &last_model,
                &last_action,
                &tried_proxies_json,
                &switches_json,
                &updated_at,
                &detection_source,
                &last_signals_json,
                &restricted,
                &restricted_at,
                &restricted_reason,
                &check_previous,
                &expected.map(|r| r.updated_at.as_str()),
                &expected.map(|r| r.status.as_str()),
                &expected.map(|r| r.restricted),
                &expected.map(|r| r.consecutive_degraded),
                &(check_previous || passive_ok),
                &expected_decision,
            ],
        )
        .await?;

        if written == 0 {
            return Err(crate::error::StoreError::rejected(
                "stale_plugin_probe",
                "槽位状态已变化，已丢弃旧探测结果",
            ));
        }
        let saved = PluginSlotStateRecord {
            plugin_id,
            vm_id,
            status,
            consecutive_degraded,
            last_probe_at,
            last_probe_result,
            last_probe_detail,
            last_error,
            last_error_at,
            last_model,
            last_action,
            tried_proxies: rec.tried_proxies.clone(),
            switches: rec.switches.clone(),
            detection_source,
            last_signals: rec.last_signals.clone(),
            restricted,
            restricted_at,
            restricted_reason,
            updated_at,
        };
        Ok(committed(saved, &["plugin_slot_states"]))
    }

    pub async fn insert_run(&self, rec: &PluginRunRecord) -> Result<Committed<PluginRunRecord>> {
        let id = if rec.id.trim().is_empty() {
            format!("prun_{}", super::random_hex(12))
        } else {
            rec.id.trim().to_owned()
        };
        let plugin_id = rec.plugin_id.trim().to_owned();
        let trigger_kind = if rec.trigger_kind.trim().is_empty() {
            "scheduled".to_owned()
        } else {
            rec.trigger_kind.trim().to_owned()
        };
        let vm_id = clean_opt_str(rec.vm_id.as_deref());
        let summary_json = rec.summary.to_string();

        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO plugin_runs ( \
               id, plugin_id, trigger_kind, vm_id, started_at, finished_at, \
               total, normal_count, degraded_count, error_count, switched_count, summary_json \
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
            &[
                &id,
                &plugin_id,
                &trigger_kind,
                &vm_id,
                &rec.started_at,
                &rec.finished_at,
                &rec.total,
                &rec.normal_count,
                &rec.degraded_count,
                &rec.error_count,
                &rec.switched_count,
                &summary_json,
            ],
        )
        .await?;

        // Retain at most MAX_PLUGIN_RUNS_PER_PLUGIN recent runs per plugin.
        let _ = c
            .execute(
                "DELETE FROM plugin_runs \
                 WHERE plugin_id = $1 \
                   AND id NOT IN ( \
                     SELECT id FROM plugin_runs \
                     WHERE plugin_id = $1 \
                     ORDER BY started_at DESC, id DESC \
                     LIMIT $2 \
                   )",
                &[&plugin_id, &MAX_PLUGIN_RUNS_PER_PLUGIN],
            )
            .await;

        let saved = PluginRunRecord {
            id,
            plugin_id,
            trigger_kind,
            vm_id,
            started_at: rec.started_at.clone(),
            finished_at: rec.finished_at.clone(),
            total: rec.total,
            normal_count: rec.normal_count,
            degraded_count: rec.degraded_count,
            error_count: rec.error_count,
            switched_count: rec.switched_count,
            summary: rec.summary.clone(),
        };
        Ok(committed(saved, &["plugin_runs"]))
    }

    pub async fn list_runs(&self, plugin_id: &str, limit: i64) -> Result<Vec<PluginRunRecord>> {
        let plugin_id = plugin_id.trim();
        if plugin_id.is_empty() {
            return Ok(Vec::new());
        }
        let lim = super::clamp_limit(Some(limit), 50, MAX_PLUGIN_RUNS_PER_PLUGIN);
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT id, plugin_id, trigger_kind, vm_id, started_at, finished_at, \
                 total, normal_count, degraded_count, error_count, switched_count, summary_json \
                 FROM plugin_runs WHERE plugin_id = $1 \
                 ORDER BY started_at DESC, id DESC LIMIT $2",
                &[&plugin_id, &lim],
            )
            .await?;
        Ok(rows.iter().map(decode_run_row).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_status_normalizes_unknown_values() {
        assert_eq!(clean_status("normal"), "normal");
        assert_eq!(clean_status(" degraded "), "degraded");
        assert_eq!(clean_status("error"), "unknown");
        assert_eq!(clean_status(""), "unknown");
    }
}
